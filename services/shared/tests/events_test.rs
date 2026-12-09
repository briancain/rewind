//! Publisher and consumer against a real RabbitMQ (docker-compose's, or CI's container), with the
//! connection in AMQP_HOST, AMQP_USERNAME, AMQP_PASSWORD and AMQP_VHOST. Each test declares its own
//! queues with the same settings the cluster's policies give the real ones (delivery limit 5,
//! at-least-once dead-lettering to a dead-letter queue), bound to a routing key only it uses.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use lapin::{
    options::{
        BasicGetOptions, BasicPublishOptions, ExchangeDeclareOptions, QueueBindOptions,
        QueueDeclareOptions, QueueDeleteOptions,
    },
    types::{AMQPValue, FieldTable},
    BasicProperties, Channel, ExchangeKind,
};
use shared::events::{spawn_consumer, EventsConfig, HandleError, Publisher, EXCHANGE};
use tokio::sync::watch;

fn config() -> EventsConfig {
    EventsConfig::from_env()
        .expect("set AMQP_HOST, AMQP_USERNAME and AMQP_PASSWORD (docker-compose rabbitmq)")
}

/// A queue bound to `routing_key` and its dead-letter queue, declared for this test.
struct TestQueue {
    channel: Channel,
    name: String,
    dlq: String,
    routing_key: String,
}

impl TestQueue {
    async fn new(config: &EventsConfig) -> Self {
        let connection = config.connect("events-test-setup").await.expect("connect");
        let channel = connection.create_channel().await.expect("channel");
        let durable = ExchangeDeclareOptions {
            durable: true,
            ..Default::default()
        };
        channel
            .exchange_declare(
                EXCHANGE.into(),
                ExchangeKind::Topic,
                durable,
                FieldTable::default(),
            )
            .await
            .expect("declare events exchange");
        channel
            .exchange_declare(
                "test.dlx".into(),
                ExchangeKind::Direct,
                durable,
                FieldTable::default(),
            )
            .await
            .expect("declare dead-letter exchange");

        let id = uuid::Uuid::new_v4().simple().to_string();
        let name = format!("test.{id}");
        let dlq = format!("{name}.dlq");
        let routing_key = format!("test.{id}");
        let quorum = |extra: &[(&str, AMQPValue)]| {
            let mut args = FieldTable::default();
            args.insert(
                "x-queue-type".into(),
                AMQPValue::LongString("quorum".into()),
            );
            for (k, v) in extra {
                args.insert((*k).into(), v.clone());
            }
            args
        };
        let declare = QueueDeclareOptions {
            durable: true,
            ..Default::default()
        };
        channel
            .queue_declare(dlq.as_str().into(), declare, quorum(&[]))
            .await
            .expect("declare dead-letter queue");
        channel
            .queue_bind(
                dlq.as_str().into(),
                "test.dlx".into(),
                name.as_str().into(),
                QueueBindOptions::default(),
                FieldTable::default(),
            )
            .await
            .expect("bind dead-letter queue");
        channel
            .queue_declare(
                name.as_str().into(),
                declare,
                quorum(&[
                    ("x-delivery-limit", AMQPValue::LongInt(5)),
                    (
                        "x-dead-letter-exchange",
                        AMQPValue::LongString("test.dlx".into()),
                    ),
                    (
                        "x-dead-letter-routing-key",
                        AMQPValue::LongString(name.as_str().into()),
                    ),
                    (
                        "x-dead-letter-strategy",
                        AMQPValue::LongString("at-least-once".into()),
                    ),
                    ("x-overflow", AMQPValue::LongString("reject-publish".into())),
                ]),
            )
            .await
            .expect("declare queue");
        channel
            .queue_bind(
                name.as_str().into(),
                EXCHANGE.into(),
                routing_key.as_str().into(),
                QueueBindOptions::default(),
                FieldTable::default(),
            )
            .await
            .expect("bind queue");
        Self {
            channel,
            name,
            dlq,
            routing_key,
        }
    }

    /// The first dead letter's `x-death` reason, waiting up to `within`.
    async fn dead_letter_reason(&self, within: Duration) -> Option<String> {
        let deadline = tokio::time::Instant::now() + within;
        loop {
            if let Some(msg) = self
                .channel
                .basic_get(self.dlq.as_str().into(), BasicGetOptions { no_ack: true })
                .await
                .expect("get from dead-letter queue")
            {
                let headers = msg
                    .delivery
                    .properties
                    .headers()
                    .clone()
                    .unwrap_or_default();
                let reason = match headers.inner().get("x-first-death-reason") {
                    Some(AMQPValue::LongString(s)) => s.to_string(),
                    other => format!("{other:?}"),
                };
                return Some(reason);
            }
            if tokio::time::Instant::now() >= deadline {
                return None;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }

    async fn publish_raw(&self, body: &[u8]) {
        self.channel
            .basic_publish(
                EXCHANGE.into(),
                self.routing_key.as_str().into(),
                BasicPublishOptions::default(),
                body,
                BasicProperties::default(),
            )
            .await
            .expect("publish");
    }

    async fn delete(self) {
        for q in [&self.name, &self.dlq] {
            let _ = self
                .channel
                .queue_delete(q.as_str().into(), QueueDeleteOptions::default())
                .await;
        }
    }
}

fn leak(s: &str) -> &'static str {
    Box::leak(s.to_string().into_boxed_str())
}

#[tokio::test]
async fn published_event_reaches_the_consumer_once() {
    let config = config();
    let q = TestQueue::new(&config).await;
    let (stop_tx, stop) = watch::channel(false);
    let seen = Arc::new(AtomicUsize::new(0));
    let counter = seen.clone();
    let consumer = spawn_consumer(
        config.clone(),
        "test-consumer".into(),
        leak(&q.name),
        20,
        stop,
        move |event| {
            let counter = counter.clone();
            async move {
                assert_eq!(event.video_id(), Some("v1"));
                counter.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
        },
    );

    let publisher = Publisher::start(config, "events-test");
    publisher.emit(
        &q.routing_key,
        "id-1".into(),
        serde_json::json!({ "video_id": "v1" }),
    );
    publisher.shutdown().await;

    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while seen.load(Ordering::SeqCst) == 0 && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(
        seen.load(Ordering::SeqCst),
        1,
        "the event is processed exactly once"
    );
    assert!(
        shared::metrics::render().contains(&format!(
            "events_published_total{{event_type=\"{}\",outcome=\"confirmed\"}} 1",
            q.routing_key
        )),
        "the publish is counted as confirmed"
    );

    let _ = stop_tx.send(true);
    let _ = tokio::time::timeout(Duration::from_secs(5), consumer).await;
    q.delete().await;
}

#[tokio::test]
async fn malformed_event_is_dead_lettered_at_once() {
    let config = config();
    let q = TestQueue::new(&config).await;
    let (stop_tx, stop) = watch::channel(false);
    let calls = Arc::new(AtomicUsize::new(0));
    let counter = calls.clone();
    let consumer = spawn_consumer(
        config,
        "test-consumer".into(),
        leak(&q.name),
        20,
        stop,
        move |_| {
            counter.fetch_add(1, Ordering::SeqCst);
            async { Ok(()) }
        },
    );

    q.publish_raw(b"not json").await;
    let reason = q.dead_letter_reason(Duration::from_secs(10)).await;
    assert_eq!(reason.as_deref(), Some("rejected"));
    assert_eq!(calls.load(Ordering::SeqCst), 0, "the handler never sees it");

    let _ = stop_tx.send(true);
    let _ = tokio::time::timeout(Duration::from_secs(5), consumer).await;
    q.delete().await;
}

#[tokio::test]
async fn failing_event_is_dead_lettered_after_the_delivery_limit() {
    let config = config();
    let q = TestQueue::new(&config).await;
    let (stop_tx, stop) = watch::channel(false);
    let calls = Arc::new(AtomicUsize::new(0));
    let counter = calls.clone();
    let consumer = spawn_consumer(
        config.clone(),
        "test-consumer".into(),
        leak(&q.name),
        20,
        stop,
        move |_| {
            counter.fetch_add(1, Ordering::SeqCst);
            async { Err(HandleError::Transient("always fails".into())) }
        },
    );

    let publisher = Publisher::start(config, "events-test");
    publisher.emit(
        &q.routing_key,
        "id-2".into(),
        serde_json::json!({ "video_id": "v2" }),
    );
    publisher.shutdown().await;

    let reason = q.dead_letter_reason(Duration::from_secs(30)).await;
    assert_eq!(reason.as_deref(), Some("delivery_limit"));
    // The first delivery plus 5 redeliveries; reject with requeue counts each one.
    assert_eq!(calls.load(Ordering::SeqCst), 6);

    let _ = stop_tx.send(true);
    let _ = tokio::time::timeout(Duration::from_secs(5), consumer).await;
    q.delete().await;
}

#[tokio::test]
async fn publisher_without_a_broker_counts_events_as_lost_and_never_blocks() {
    // Nothing listens on port 1.
    let config_env = config().with_port(1);
    let publisher = Publisher::start(config_env, "events-test-down");
    let start = std::time::Instant::now();
    for i in 0..50 {
        publisher.emit("test.down", format!("id-{i}"), serde_json::json!({}));
    }
    assert!(
        start.elapsed() < Duration::from_millis(100),
        "emit never waits for the broker"
    );
    publisher.shutdown().await;
    let metrics = shared::metrics::render();
    assert!(
        metrics
            .contains("events_published_total{event_type=\"test.down\",outcome=\"unavailable\"}"),
        "lost events are counted: {}",
        metrics
            .lines()
            .filter(|l| l.contains("test.down"))
            .collect::<Vec<_>>()
            .join("\n")
    );
}
