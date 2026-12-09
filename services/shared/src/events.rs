//! Events between Rewind's own services, over RabbitMQ (AMQP 0-9-1). See docs/DESIGN.md §10.19.
//!
//! Every event is a CloudEvents 1.0 JSON document published to the `rewind.events` topic exchange
//! with its type as the routing key. Events carry ids only, never user ids or text.
//!
//! Publishing is best effort: a handler hands the event to [`Publisher::emit`], which never waits
//! for the broker and never fails the request. A background task publishes each event with publisher
//! confirms. An event is lost (and counted in `events_published_total` by why) when the broker is
//! down or blocked, refuses it, doesn't confirm it in time, or the in-process buffer is full, or
//! the pod stops before it is sent. Its DynamoDB write stands either way, so nothing that must see
//! every change consumes these events; those consumers read the DynamoDB stream instead.
//!
//! Consumers ([`spawn_consumer`]) ack by hand. A malformed event is rejected without requeue and goes
//! straight to the queue's dead-letter queue. A transient failure is rejected with requeue, which
//! counts toward the queue's delivery limit (5, then dead-lettered). These consumers never use
//! `basic.nack` with requeue: since RabbitMQ 4.3 it doesn't count toward the limit, so a poison
//! message would loop. analytics-ingest's batching consumer does use it, for exactly that reason,
//! to hand back good events while Firehose is down; it rejects poison messages without requeue.
//!
//! Without `AMQP_HOST` (local runs, tests) the publisher drops events silently and no consumer runs.

use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use lapin::{
    options::{
        BasicAckOptions, BasicCancelOptions, BasicConsumeOptions, BasicPublishOptions,
        BasicQosOptions, BasicRejectOptions, ConfirmSelectOptions,
    },
    types::FieldTable,
    BasicProperties, Channel, Confirmation, Connection, ConnectionProperties, Event as AmqpEvent,
};
use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, watch, Mutex};
use tokio::task::JoinHandle;

use crate::metrics::{record_event_consumed, record_event_published};

pub const EXCHANGE: &str = "rewind.events";

pub const VIDEO_PUBLISHED: &str = "video.published";
pub const VIDEO_DELETED: &str = "video.deleted";
pub const VIDEO_VIEWED: &str = "video.viewed";
pub const COMMENT_CREATED: &str = "comment.created";

/// Events waiting to be published; beyond this, new ones are dropped (and counted).
const BUFFER: usize = 1000;
/// No lower than the heartbeat timeout (RabbitMQ: Publishers, "Exception Handling").
const CONFIRM_TIMEOUT: Duration = Duration::from_secs(15);
/// How long a stopping pod keeps publishing what is still buffered.
const DRAIN_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_BACKOFF: Duration = Duration::from_secs(30);

/// Where and as whom to connect. Read from `AMQP_HOST`, `AMQP_PORT` (5672), `AMQP_USERNAME`,
/// `AMQP_PASSWORD` and `AMQP_VHOST` (`rewind`).
#[derive(Clone)]
pub struct EventsConfig {
    host: String,
    port: u16,
    username: String,
    password: String,
    vhost: String,
}

/// Never prints the password.
impl std::fmt::Debug for EventsConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EventsConfig")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("username", &self.username)
            .field("vhost", &self.vhost)
            .finish_non_exhaustive()
    }
}

impl EventsConfig {
    /// `None` when `AMQP_HOST` is unset or empty.
    pub fn from_env() -> Option<Self> {
        let host = std::env::var("AMQP_HOST").ok().filter(|h| !h.is_empty())?;
        Some(Self {
            host,
            port: std::env::var("AMQP_PORT")
                .ok()
                .and_then(|p| p.parse().ok())
                .unwrap_or(5672),
            username: std::env::var("AMQP_USERNAME")
                .expect("AMQP_USERNAME must be set with AMQP_HOST"),
            password: std::env::var("AMQP_PASSWORD")
                .expect("AMQP_PASSWORD must be set with AMQP_HOST"),
            vhost: std::env::var("AMQP_VHOST").unwrap_or_else(|_| "rewind".to_string()),
        })
    }

    /// The same broker on another port (tests use one nothing listens on).
    pub fn with_port(mut self, port: u16) -> Self {
        self.port = port;
        self
    }

    /// The connection URI. It holds the password: never log it.
    fn uri(&self) -> String {
        format!(
            "amqp://{}:{}@{}:{}/{}?heartbeat=10&connection_timeout=5000",
            urlencode(&self.username),
            urlencode(&self.password),
            self.host,
            self.port,
            urlencode(&self.vhost),
        )
    }

    pub async fn connect(&self, name: &str) -> Result<Connection, lapin::Error> {
        let props = ConnectionProperties::default().with_connection_name(name.into());
        Connection::connect(&self.uri(), props).await
    }
}

fn urlencode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// A CloudEvents 1.0 event in structured JSON mode. `event_type` is also the routing key.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Event {
    pub specversion: String,
    pub id: String,
    pub source: String,
    #[serde(rename = "type")]
    pub event_type: String,
    pub time: String,
    pub datacontenttype: String,
    /// `urn:rewind:events:<type>:<version>`; bumped only on a breaking change to `data`.
    pub dataschema: String,
    pub region: String,
    pub data: serde_json::Value,
}

impl Event {
    pub fn new(
        source: &str,
        region: &str,
        event_type: &str,
        id: String,
        data: serde_json::Value,
    ) -> Self {
        Self {
            specversion: "1.0".to_string(),
            id,
            source: source.to_string(),
            event_type: event_type.to_string(),
            time: chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
            datacontenttype: "application/json".to_string(),
            dataschema: format!("urn:rewind:events:{event_type}:1"),
            region: region.to_string(),
            data,
        }
    }

    /// How long ago the event was created; zero if its time doesn't parse.
    pub fn age(&self) -> Duration {
        chrono::DateTime::parse_from_rfc3339(&self.time)
            .ok()
            .and_then(|t| {
                (chrono::Utc::now() - t.with_timezone(&chrono::Utc))
                    .to_std()
                    .ok()
            })
            .unwrap_or_default()
    }

    /// A `video_id` string in `data`, if there is one.
    pub fn video_id(&self) -> Option<&str> {
        self.data.get("video_id").and_then(|v| v.as_str())
    }
}

fn region() -> String {
    std::env::var("AWS_REGION")
        .or_else(|_| std::env::var("AWS_DEFAULT_REGION"))
        .unwrap_or_else(|_| "local".to_string())
}

/// Hands events to a background task that publishes them. Cheap to clone.
#[derive(Clone)]
pub struct Publisher {
    inner: Option<Arc<PublisherInner>>,
}

struct PublisherInner {
    tx: mpsc::Sender<Event>,
    source: String,
    region: String,
    stop: watch::Sender<bool>,
    task: Mutex<Option<JoinHandle<()>>>,
}

impl Publisher {
    /// A publisher that drops every event (no broker configured).
    pub fn disabled() -> Self {
        Self { inner: None }
    }

    /// Starts the background task when `AMQP_HOST` is set; otherwise [`Publisher::disabled`].
    pub fn from_env(service: &str) -> Self {
        match EventsConfig::from_env() {
            Some(config) => Self::start(config, service),
            None => Self::disabled(),
        }
    }

    pub fn start(config: EventsConfig, service: &str) -> Self {
        let (tx, rx) = mpsc::channel(BUFFER);
        let (stop, stop_rx) = watch::channel(false);
        let region = region();
        let name = format!("{service}-publisher");
        let task = tokio::spawn(run_publisher(config, name, rx, stop_rx));
        Self {
            inner: Some(Arc::new(PublisherInner {
                tx,
                source: format!("/rewind/{region}/{service}"),
                region,
                stop,
                task: Mutex::new(Some(task)),
            })),
        }
    }

    /// Queue one event for publishing. Never waits and never fails: a full buffer drops the event.
    pub fn emit(&self, event_type: &str, id: String, data: serde_json::Value) {
        let Some(inner) = &self.inner else { return };
        let event = Event::new(&inner.source, &inner.region, event_type, id, data);
        if inner.tx.try_send(event).is_err() {
            record_event_published(event_type, "dropped_full");
        }
    }

    /// Publish what is still buffered (for at most 10 s), then close the connection.
    pub async fn shutdown(&self) {
        let Some(inner) = &self.inner else { return };
        let _ = inner.stop.send(true);
        if let Some(task) = inner.task.lock().await.take() {
            let _ = tokio::time::timeout(DRAIN_TIMEOUT + Duration::from_secs(2), task).await;
        }
    }
}

/// One connection and its confirm-mode channel, plus whether the broker has blocked it and whether
/// the connection has failed.
struct Session {
    connection: Connection,
    channel: Channel,
    blocked: Arc<AtomicBool>,
    broken: Arc<AtomicBool>,
}

impl Session {
    async fn open(config: &EventsConfig, name: &str) -> Result<Self, lapin::Error> {
        let connection = config.connect(name).await?;
        let channel = connection.create_channel().await?;
        channel
            .confirm_select(ConfirmSelectOptions::default())
            .await?;
        let blocked = Arc::new(AtomicBool::new(false));
        let broken = Arc::new(AtomicBool::new(false));
        let flag = blocked.clone();
        let failed = broken.clone();
        let mut events = Box::pin(connection.events_listener());
        tokio::spawn(async move {
            use futures_util::StreamExt;
            while let Some(event) = events.next().await {
                match event {
                    AmqpEvent::ConnectionBlocked(reason) => {
                        tracing::warn!(reason, "broker blocked publishing (resource alarm)");
                        flag.store(true, Ordering::Relaxed);
                    }
                    AmqpEvent::ConnectionUnblocked => flag.store(false, Ordering::Relaxed),
                    AmqpEvent::Error(e) => {
                        tracing::warn!(error = %e, "broker connection failed");
                        failed.store(true, Ordering::Relaxed);
                    }
                    _ => {}
                }
            }
        });
        Ok(Self {
            connection,
            channel,
            blocked,
            broken,
        })
    }

    /// False once the connection or channel has failed or closed, so the next event goes out on a
    /// new connection instead of being lost on the dead one. Events are rare, so a connection
    /// dropped by a proxy or a broker restart is often noticed only when the next one is due.
    fn usable(&self) -> bool {
        !self.broken.load(Ordering::Relaxed)
            && self.connection.status().connected()
            && self.channel.status().connected()
    }

    async fn close(self) {
        let _ = self.channel.close(200, "bye".into()).await;
        let _ = self.connection.close(200, "bye".into()).await;
    }
}

async fn run_publisher(
    config: EventsConfig,
    name: String,
    mut rx: mpsc::Receiver<Event>,
    mut stop: watch::Receiver<bool>,
) {
    let mut session: Option<Session> = None;
    let mut backoff = Backoff::default();
    let mut next_connect = Instant::now();

    loop {
        let event = tokio::select! {
            biased;
            _ = stop.wait_for(|s| *s) => break,
            e = rx.recv() => match e { Some(e) => e, None => break },
        };
        publish_one(
            &config,
            &name,
            &mut session,
            &mut backoff,
            &mut next_connect,
            event,
            CONFIRM_TIMEOUT,
        )
        .await;
    }

    // Stopping: publish what is buffered until the drain deadline, then count the rest as lost.
    let deadline = Instant::now() + DRAIN_TIMEOUT;
    while let Ok(event) = rx.try_recv() {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            record_event_published(&event.event_type, "dropped_shutdown");
            continue;
        }
        publish_one(
            &config,
            &name,
            &mut session,
            &mut backoff,
            &mut next_connect,
            event,
            left.min(CONFIRM_TIMEOUT),
        )
        .await;
    }
    if let Some(s) = session {
        s.close().await;
    }
}

/// Publish one event and record its outcome. An event whose publish call fails was never sent, so
/// it is tried once more on a new connection; a missing confirm is never retried (the broker may
/// have stored it). While the broker is unreachable, reconnects are spaced by a jittered backoff
/// and the events in between are counted as `unavailable`.
async fn publish_one(
    config: &EventsConfig,
    name: &str,
    session: &mut Option<Session>,
    backoff: &mut Backoff,
    next_connect: &mut Instant,
    event: Event,
    confirm_timeout: Duration,
) {
    let event_type = event.event_type.clone();
    for attempt in 0..2 {
        match try_publish(
            config,
            name,
            session,
            backoff,
            next_connect,
            &event,
            confirm_timeout,
        )
        .await
        {
            Attempt::NotSent if attempt == 0 => {
                *next_connect = Instant::now();
                continue;
            }
            Attempt::NotSent => record_event_published(&event_type, "error"),
            Attempt::Done(outcome) => record_event_published(&event_type, outcome),
        }
        return;
    }
}

enum Attempt {
    /// The publish call itself failed: the broker never got the event.
    NotSent,
    Done(&'static str),
}

async fn try_publish(
    config: &EventsConfig,
    name: &str,
    session: &mut Option<Session>,
    backoff: &mut Backoff,
    next_connect: &mut Instant,
    event: &Event,
    confirm_timeout: Duration,
) -> Attempt {
    let event_type = event.event_type.clone();
    if session.as_ref().is_some_and(|s| !s.usable()) {
        if let Some(s) = session.take() {
            s.close().await;
        }
        // A dead connection is not the broker refusing us: reconnect now, not after a backoff.
        *next_connect = Instant::now();
    }
    if session.is_none() {
        if Instant::now() < *next_connect {
            return Attempt::Done("unavailable");
        }
        match Session::open(config, name).await {
            Ok(s) => {
                backoff.reset();
                *session = Some(s);
            }
            Err(e) => {
                let wait = backoff.next();
                tracing::warn!(error = %e, retry_in_ms = wait.as_millis() as u64, "can't connect to the broker");
                *next_connect = Instant::now() + wait;
                return Attempt::Done("unavailable");
            }
        }
    }
    let s = session.as_ref().expect("session was just opened");
    if s.blocked.load(Ordering::Relaxed) {
        return Attempt::Done("blocked");
    }

    let payload = serde_json::to_vec(event).expect("an event always serializes");
    let properties = BasicProperties::default()
        .with_delivery_mode(2)
        .with_content_type("application/cloudevents+json".into())
        .with_message_id(event.id.as_str().into())
        .with_type(event_type.as_str().into())
        .with_app_id(name.into())
        .with_timestamp(chrono::Utc::now().timestamp() as u64);
    let options = BasicPublishOptions {
        mandatory: true,
        ..Default::default()
    };

    let outcome = match s
        .channel
        .basic_publish(
            EXCHANGE.into(),
            event_type.as_str().into(),
            options,
            &payload,
            properties,
        )
        .await
    {
        Err(e) => {
            tracing::warn!(error = %e, event_type, "publish failed; reconnecting");
            if let Some(s) = session.take() {
                s.close().await;
            }
            return Attempt::NotSent;
        }
        Ok(confirm) => match tokio::time::timeout(confirm_timeout, confirm).await {
            Err(_) => "timeout",
            Ok(Err(e)) => {
                tracing::warn!(error = %e, event_type, "confirm failed; reconnecting");
                "error"
            }
            // With the event log bound to `#`, a return means the topology is broken.
            Ok(Ok(Confirmation::Ack(Some(_)))) => "returned",
            Ok(Ok(Confirmation::Ack(None))) => "confirmed",
            // Never retried: one full queue nacks a message the other queues already took.
            Ok(Ok(Confirmation::Nack(_))) => "nacked",
            Ok(Ok(Confirmation::NotRequested)) => "error",
        },
    };
    if outcome == "error" || outcome == "timeout" {
        if let Some(s) = session.take() {
            s.close().await;
        }
    }
    Attempt::Done(outcome)
}

/// Capped exponential backoff with full jitter.
#[derive(Default)]
struct Backoff {
    attempt: u32,
}

impl Backoff {
    fn next(&mut self) -> Duration {
        let cap = Duration::from_millis(500)
            .saturating_mul(1u32 << self.attempt.min(6))
            .min(MAX_BACKOFF);
        self.attempt += 1;
        cap.mul_f64(rand_fraction())
    }

    fn reset(&mut self) {
        self.attempt = 0;
    }
}

fn rand_fraction() -> f64 {
    // Jitter only; uuid's v4 randomness avoids another dependency.
    let n = uuid::Uuid::new_v4().as_u128() as u64;
    (n as f64 / u64::MAX as f64).max(0.05)
}

/// Why a handler couldn't process an event.
#[derive(Debug)]
pub enum HandleError {
    /// The event can never be processed: dead-lettered at once.
    Malformed(String),
    /// Try again later: requeued, counting toward the queue's delivery limit.
    Transient(String),
}

/// Consume `queue` until `stop` turns true, calling `handler` for one event at a time and acking
/// each by hand. Reconnects with a jittered backoff. Returns once the consumer is cancelled and the
/// connection closed, so a stopping pod finishes the event it is on and requeues nothing else.
pub fn spawn_consumer<F, Fut>(
    config: EventsConfig,
    name: String,
    queue: &'static str,
    prefetch: u16,
    mut stop: watch::Receiver<bool>,
    handler: F,
) -> JoinHandle<()>
where
    F: Fn(Event) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<(), HandleError>> + Send,
{
    tokio::spawn(async move {
        use futures_util::StreamExt;
        let mut backoff = Backoff::default();
        while !*stop.borrow() {
            let session = async {
                let connection = config.connect(&name).await?;
                let channel = connection.create_channel().await?;
                channel
                    .basic_qos(prefetch, BasicQosOptions { global: false })
                    .await?;
                let consumer = channel
                    .basic_consume(
                        queue.into(),
                        name.as_str().into(),
                        BasicConsumeOptions::default(),
                        FieldTable::default(),
                    )
                    .await?;
                Ok::<_, lapin::Error>((connection, channel, consumer))
            }
            .await;
            let (connection, channel, mut consumer) = match session {
                Ok(s) => {
                    backoff.reset();
                    tracing::info!(queue, "consuming");
                    s
                }
                Err(e) => {
                    let wait = backoff.next();
                    tracing::warn!(error = %e, queue, retry_in_ms = wait.as_millis() as u64, "can't consume; retrying");
                    tokio::select! {
                        _ = tokio::time::sleep(wait) => {}
                        _ = stop.wait_for(|s| *s) => {}
                    }
                    continue;
                }
            };

            loop {
                let delivery = tokio::select! {
                    biased;
                    _ = stop.wait_for(|s| *s) => break,
                    d = consumer.next() => d,
                };
                let delivery = match delivery {
                    Some(Ok(d)) => d,
                    Some(Err(e)) => {
                        tracing::warn!(error = %e, queue, "consumer failed; reconnecting");
                        break;
                    }
                    None => {
                        tracing::warn!(queue, "consumer was cancelled by the broker; reconnecting");
                        break;
                    }
                };
                let result = match serde_json::from_slice::<Event>(&delivery.data) {
                    Err(e) => Err(HandleError::Malformed(e.to_string())),
                    Ok(event) => handler(event).await,
                };
                let (outcome, acked) = match result {
                    Ok(()) => (
                        "processed",
                        delivery.acker.ack(BasicAckOptions::default()).await,
                    ),
                    Err(HandleError::Malformed(why)) => {
                        tracing::warn!(queue, why, "malformed event; dead-lettering it");
                        (
                            "malformed",
                            delivery
                                .acker
                                .reject(BasicRejectOptions { requeue: false })
                                .await,
                        )
                    }
                    Err(HandleError::Transient(why)) => {
                        tracing::warn!(queue, why, "event failed; requeueing it");
                        (
                            "retried",
                            delivery
                                .acker
                                .reject(BasicRejectOptions { requeue: true })
                                .await,
                        )
                    }
                };
                record_event_consumed(queue, outcome);
                if let Err(e) = acked {
                    tracing::warn!(error = %e, queue, "ack failed; reconnecting");
                    break;
                }
            }

            let _ = channel
                .basic_cancel(name.as_str().into(), BasicCancelOptions::default())
                .await;
            let _ = channel.close(200, "bye".into()).await;
            let _ = connection.close(200, "bye".into()).await;
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn event_json_follows_cloudevents() {
        let e = Event::new(
            "/rewind/us-west-2/social",
            "us-west-2",
            VIDEO_VIEWED,
            "id-1".to_string(),
            serde_json::json!({ "video_id": "v1" }),
        );
        let v: serde_json::Value = serde_json::to_value(&e).unwrap();
        assert_eq!(v["specversion"], "1.0");
        assert_eq!(v["type"], "video.viewed");
        assert_eq!(v["dataschema"], "urn:rewind:events:video.viewed:1");
        assert_eq!(v["region"], "us-west-2");
        assert_eq!(e.video_id(), Some("v1"));
        assert!(e.age() < Duration::from_secs(5));
        let back: Event = serde_json::from_value(v).unwrap();
        assert_eq!(back, e);
    }

    #[test]
    fn uri_escapes_credentials() {
        let c = EventsConfig {
            host: "h".into(),
            port: 5672,
            username: "a b".into(),
            password: "p@ss/".into(),
            vhost: "rewind".into(),
        };
        assert_eq!(
            c.uri(),
            "amqp://a%20b:p%40ss%2F@h:5672/rewind?heartbeat=10&connection_timeout=5000"
        );
    }

    #[test]
    fn backoff_is_capped() {
        let mut b = Backoff::default();
        for _ in 0..20 {
            assert!(b.next() <= MAX_BACKOFF);
        }
    }

    #[tokio::test]
    async fn disabled_publisher_drops_quietly() {
        let p = Publisher::disabled();
        p.emit(VIDEO_VIEWED, "x".into(), serde_json::json!({}));
        p.shutdown().await;
    }
}
