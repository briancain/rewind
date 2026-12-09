//! RabbitMQ drills, run by hand as the `drill` broker user (scripts/rabbitmq-drill.sh, docs/DESIGN.md
//! §10.19). Each prints one `RESULT {json}` line and exits non-zero when the drill fails.
//!
//! * `node-loss`: publishes 10,000 numbered messages with confirms to `drill.node-loss`, spread over
//!   about 100 seconds so a node can be killed meanwhile, then reads the queue empty. Passes when
//!   every message has an outcome and every confirmed message was read back.
//! * `poison-send`: publishes one malformed message with a drill id to `drill.poison`, which reaches
//!   video-catalog's real feed-invalidation queue, and waits until it is in that queue's
//!   dead-letter queue. Refuses to start if the dead-letter queue already holds anything.
//! * `poison-clear`: removes exactly that drill message from the dead-letter queue (run once the
//!   dead-letter alert has fired); anything else is put back for triage.
//! * `wrong-key`: publishes a routing key the drill user doesn't own; passes when RabbitMQ refuses.
//! * `refused`: connects once; passes when the connection fails (run as a service account the mesh
//!   doesn't admit to the broker).
//! * `lake <count> <per-second>`: publishes `count` `drill.lake` events with confirms, ids
//!   `drill-<run>-<n>`, at a steady rate so analytics-ingest pods can be killed meanwhile
//!   (docs/DESIGN.md §10.20). Reports the run id and which publishes weren't confirmed;
//!   scripts/rabbitmq-drill.sh then checks the lake holds every confirmed one.

use std::collections::{BTreeMap, HashSet};
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use lapin::{
    options::{
        BasicAckOptions, BasicConsumeOptions, BasicGetOptions, BasicPublishOptions,
        BasicQosOptions, BasicRejectOptions, ConfirmSelectOptions,
    },
    types::FieldTable,
    BasicProperties, Channel, Confirmation, Connection,
};
use shared::events::{EventsConfig, EXCHANGE};

const NODE_LOSS_QUEUE: &str = "drill.node-loss";
const POISON_DLQ: &str = "video-catalog.feed-invalidation.dlq";
const MESSAGES: u32 = 10_000;
const RATE_PER_SECOND: u32 = 100;
const CONFIRM_TIMEOUT: Duration = Duration::from_secs(15);

fn result(ok: bool, details: serde_json::Value) -> i32 {
    let mut out = details;
    out["ok"] = serde_json::Value::Bool(ok);
    println!("RESULT {out}");
    if ok {
        0
    } else {
        1
    }
}

async fn open(config: &EventsConfig, confirms: bool) -> Result<(Connection, Channel), String> {
    let connection = config
        .connect("drill")
        .await
        .map_err(|e| format!("connect: {e}"))?;
    let channel = connection
        .create_channel()
        .await
        .map_err(|e| format!("channel: {e}"))?;
    if confirms {
        channel
            .confirm_select(ConfirmSelectOptions::default())
            .await
            .map_err(|e| format!("confirms: {e}"))?;
    }
    Ok((connection, channel))
}

/// Runs the named drill; returns the process exit code.
pub async fn run(name: &str) -> i32 {
    let Some(config) = EventsConfig::from_env() else {
        return result(
            false,
            serde_json::json!({ "error": "AMQP_HOST is not set" }),
        );
    };
    match name {
        "node-loss" => node_loss(&config).await,
        "poison-send" => poison_send(&config).await,
        "poison-clear" => poison_clear(&config).await,
        "wrong-key" => wrong_key(&config).await,
        "lake" => {
            let arg = |i: usize, default: u32| {
                std::env::args()
                    .nth(i)
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(default)
            };
            lake(&config, arg(3, 5000), arg(4, 25).max(1)).await
        }
        "refused" => match open(&config, false).await {
            Err(e) => result(true, serde_json::json!({ "drill": "refused", "error": e })),
            Ok(_) => result(
                false,
                serde_json::json!({ "drill": "refused", "error": "connected" }),
            ),
        },
        other => result(
            false,
            serde_json::json!({ "error": format!("unknown drill {other}") }),
        ),
    }
}

async fn lake(config: &EventsConfig, count: u32, per_second: u32) -> i32 {
    let run = uuid::Uuid::new_v4().simple().to_string();
    let region = std::env::var("AWS_DEFAULT_REGION").unwrap_or_else(|_| "local".to_string());
    let source = format!("/rewind/{region}/drill");
    let mut outcomes: BTreeMap<&'static str, u32> = BTreeMap::new();
    let mut unconfirmed: Vec<u32> = Vec::new();
    let mut session: Option<(Connection, Channel)> = None;
    let interval = Duration::from_secs(1) / per_second;
    let start = Instant::now();

    for n in 0..count {
        tokio::time::sleep_until((start + interval * n).into()).await;
        if session.is_none() {
            match open(config, true).await {
                Ok(s) => session = Some(s),
                Err(_) => {
                    *outcomes.entry("unavailable").or_default() += 1;
                    unconfirmed.push(n);
                    continue;
                }
            }
        }
        let (_, channel) = session.as_ref().expect("opened above");
        let event = shared::events::Event::new(
            &source,
            &region,
            "drill.lake",
            format!("drill-{run}-{n}"),
            serde_json::json!({}),
        );
        let body = serde_json::to_vec(&event).expect("serializing an event");
        let outcome = match channel
            .basic_publish(
                EXCHANGE.into(),
                "drill.lake".into(),
                BasicPublishOptions {
                    mandatory: true,
                    ..Default::default()
                },
                &body,
                BasicProperties::default()
                    .with_delivery_mode(2)
                    .with_content_type("application/json".into()),
            )
            .await
        {
            Err(_) => "error",
            Ok(confirm) => match tokio::time::timeout(CONFIRM_TIMEOUT, confirm).await {
                Err(_) => "timeout",
                Ok(Err(_)) => "error",
                Ok(Ok(Confirmation::Ack(None))) => "confirmed",
                Ok(Ok(Confirmation::Ack(Some(_)))) => "returned",
                Ok(Ok(_)) => "nacked",
            },
        };
        *outcomes.entry(outcome).or_default() += 1;
        if outcome != "confirmed" {
            unconfirmed.push(n);
        }
        if outcome == "error" || outcome == "timeout" {
            session = None;
        }
    }
    result(
        true,
        serde_json::json!({
            "drill": "lake",
            "run": run,
            "published": count,
            "published_seconds": start.elapsed().as_secs(),
            "outcomes": outcomes,
            "unconfirmed": unconfirmed,
        }),
    )
}

async fn node_loss(config: &EventsConfig) -> i32 {
    let run = uuid::Uuid::new_v4().simple().to_string();
    let mut outcomes: BTreeMap<&'static str, u32> = BTreeMap::new();
    let mut confirmed: HashSet<u32> = HashSet::new();
    let mut session: Option<(Connection, Channel)> = None;
    let interval = Duration::from_secs(1) / RATE_PER_SECOND;
    let start = Instant::now();

    for n in 0..MESSAGES {
        let due = start + interval * n;
        tokio::time::sleep_until(due.into()).await;
        if session.is_none() {
            match open(config, true).await {
                Ok(s) => session = Some(s),
                Err(_) => {
                    *outcomes.entry("unavailable").or_default() += 1;
                    continue;
                }
            }
        }
        let (_, channel) = session.as_ref().expect("opened above");
        let body = format!("{run}:{n}");
        let outcome = match channel
            .basic_publish(
                EXCHANGE.into(),
                NODE_LOSS_QUEUE.into(),
                BasicPublishOptions {
                    mandatory: true,
                    ..Default::default()
                },
                body.as_bytes(),
                BasicProperties::default().with_delivery_mode(2),
            )
            .await
        {
            Err(_) => "error",
            Ok(confirm) => match tokio::time::timeout(CONFIRM_TIMEOUT, confirm).await {
                Err(_) => "timeout",
                Ok(Err(_)) => "error",
                Ok(Ok(Confirmation::Ack(None))) => {
                    confirmed.insert(n);
                    "confirmed"
                }
                Ok(Ok(Confirmation::Ack(Some(_)))) => "returned",
                Ok(Ok(_)) => "nacked",
            },
        };
        *outcomes.entry(outcome).or_default() += 1;
        if outcome == "error" || outcome == "timeout" {
            session = None;
        }
    }
    let published_in = start.elapsed();

    // Read the queue empty. Every confirmed message must be there; duplicates are allowed.
    let mut read: HashSet<u32> = HashSet::new();
    let mut deliveries = 0u32;
    let read_result: Result<(), String> = async {
        let (connection, channel) = open(config, false).await?;
        channel
            .basic_qos(500, BasicQosOptions { global: false })
            .await
            .map_err(|e| format!("qos: {e}"))?;
        let mut consumer = channel
            .basic_consume(
                NODE_LOSS_QUEUE.into(),
                "drill".into(),
                BasicConsumeOptions::default(),
                FieldTable::default(),
            )
            .await
            .map_err(|e| format!("consume: {e}"))?;
        loop {
            match tokio::time::timeout(Duration::from_secs(10), consumer.next()).await {
                Err(_) | Ok(None) => break,
                Ok(Some(Err(e))) => return Err(format!("read: {e}")),
                Ok(Some(Ok(d))) => {
                    deliveries += 1;
                    if let Some(n) = std::str::from_utf8(&d.data)
                        .ok()
                        .and_then(|s| s.strip_prefix(&format!("{run}:")))
                        .and_then(|s| s.parse().ok())
                    {
                        read.insert(n);
                    }
                    let _ = d.acker.ack(BasicAckOptions::default()).await;
                }
            }
        }
        let _ = channel.close(200, "bye".into()).await;
        let _ = connection.close(200, "bye".into()).await;
        Ok(())
    }
    .await;

    let lost: Vec<u32> = confirmed.difference(&read).copied().collect();
    let total: u32 = outcomes.values().sum();
    let ok = read_result.is_ok() && lost.is_empty() && total == MESSAGES;
    result(
        ok,
        serde_json::json!({
            "drill": "node-loss",
            "messages": MESSAGES,
            "outcomes": outcomes,
            "published_seconds": published_in.as_secs(),
            "read_back": read.len(),
            "deliveries": deliveries,
            "confirmed_lost": lost.len(),
            "read_error": read_result.err(),
        }),
    )
}

fn drill_id() -> String {
    format!("drill-poison-{}", uuid::Uuid::new_v4().simple())
}

/// The first message in the dead-letter queue, left in place (rejected with requeue).
async fn peek_dlq(channel: &Channel) -> Result<Option<String>, String> {
    let got = channel
        .basic_get(POISON_DLQ.into(), BasicGetOptions { no_ack: false })
        .await
        .map_err(|e| format!("get from {POISON_DLQ}: {e}"))?;
    let Some(msg) = got else { return Ok(None) };
    let id = msg
        .delivery
        .properties
        .message_id()
        .as_ref()
        .map(|s| s.to_string())
        .unwrap_or_default();
    msg.delivery
        .acker
        .reject(BasicRejectOptions { requeue: true })
        .await
        .map_err(|e| format!("requeue: {e}"))?;
    Ok(Some(id))
}

async fn poison_send(config: &EventsConfig) -> i32 {
    let outcome: Result<serde_json::Value, String> = async {
        let (connection, channel) = open(config, true).await?;
        if let Some(id) = peek_dlq(&channel).await? {
            return Err(format!(
                "{POISON_DLQ} already holds a message ({id}); triage it before the drill"
            ));
        }
        let id = drill_id();
        let confirm = channel
            .basic_publish(
                EXCHANGE.into(),
                "drill.poison".into(),
                BasicPublishOptions {
                    mandatory: true,
                    ..Default::default()
                },
                b"this is not a CloudEvent",
                BasicProperties::default()
                    .with_delivery_mode(2)
                    .with_message_id(id.as_str().into()),
            )
            .await
            .map_err(|e| format!("publish: {e}"))?;
        match confirm.await.map_err(|e| format!("confirm: {e}"))? {
            Confirmation::Ack(None) => {}
            other => return Err(format!("not confirmed: {other:?}")),
        }
        let start = Instant::now();
        loop {
            if peek_dlq(&channel).await?.as_deref() == Some(id.as_str()) {
                break;
            }
            if start.elapsed() > Duration::from_secs(60) {
                return Err("the drill message didn't reach the dead-letter queue in 60 s".into());
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        let _ = channel.close(200, "bye".into()).await;
        let _ = connection.close(200, "bye".into()).await;
        Ok(serde_json::json!({ "message_id": id, "dead_lettered_ms": start.elapsed().as_millis() as u64 }))
    }
    .await;
    match outcome {
        Ok(details) => result(
            true,
            serde_json::json!({ "drill": "poison-send", "details": details }),
        ),
        Err(e) => result(
            false,
            serde_json::json!({ "drill": "poison-send", "error": e }),
        ),
    }
}

async fn poison_clear(config: &EventsConfig) -> i32 {
    let outcome: Result<serde_json::Value, String> = async {
        let (connection, channel) = open(config, false).await?;
        let got = channel
            .basic_get(POISON_DLQ.into(), BasicGetOptions { no_ack: false })
            .await
            .map_err(|e| format!("get: {e}"))?;
        let Some(msg) = got else {
            return Err(format!("{POISON_DLQ} is empty"));
        };
        let id = msg
            .delivery
            .properties
            .message_id()
            .as_ref()
            .map(|s| s.to_string())
            .unwrap_or_default();
        let reason = msg
            .delivery
            .properties
            .headers()
            .as_ref()
            .and_then(|h| h.inner().get("x-first-death-reason").cloned())
            .map(|v| format!("{v:?}"));
        if !id.starts_with("drill-poison-") {
            let _ = msg
                .delivery
                .acker
                .reject(BasicRejectOptions { requeue: true })
                .await;
            return Err(format!(
                "the first dead letter ({id}) isn't the drill's; left in place"
            ));
        }
        msg.delivery
            .acker
            .ack(BasicAckOptions::default())
            .await
            .map_err(|e| format!("ack: {e}"))?;
        let _ = channel.close(200, "bye".into()).await;
        let _ = connection.close(200, "bye".into()).await;
        Ok(serde_json::json!({ "removed": id, "reason": reason }))
    }
    .await;
    match outcome {
        Ok(details) => result(
            true,
            serde_json::json!({ "drill": "poison-clear", "details": details }),
        ),
        Err(e) => result(
            false,
            serde_json::json!({ "drill": "poison-clear", "error": e }),
        ),
    }
}

async fn wrong_key(config: &EventsConfig) -> i32 {
    let outcome: Result<String, String> = async {
        let (_connection, channel) = open(config, true).await?;
        let sent = channel
            .basic_publish(
                EXCHANGE.into(),
                "video.deleted".into(),
                BasicPublishOptions::default(),
                b"{}",
                BasicProperties::default(),
            )
            .await;
        let refused = match sent {
            Err(e) => Some(e.to_string()),
            Ok(confirm) => match tokio::time::timeout(Duration::from_secs(5), confirm).await {
                Ok(Err(e)) => Some(e.to_string()),
                Ok(Ok(c)) => {
                    // The refusal closes the channel; a later call shows it.
                    tokio::time::sleep(Duration::from_millis(500)).await;
                    match channel
                        .basic_qos(1, BasicQosOptions { global: false })
                        .await
                    {
                        Err(e) => Some(e.to_string()),
                        Ok(()) => return Err(format!("publish accepted: {c:?}")),
                    }
                }
                Err(_) => None,
            },
        };
        refused.ok_or_else(|| "no answer".to_string())
    }
    .await;
    match outcome {
        Ok(e) if e.contains("ACCESS_REFUSED") || e.contains("access to topic") => result(
            true,
            serde_json::json!({ "drill": "wrong-key", "refused": e }),
        ),
        Ok(e) => result(
            false,
            serde_json::json!({ "drill": "wrong-key", "error": e }),
        ),
        Err(e) => result(
            false,
            serde_json::json!({ "drill": "wrong-key", "error": e }),
        ),
    }
}
