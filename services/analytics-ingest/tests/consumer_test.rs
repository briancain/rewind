//! The batching consumer against a real RabbitMQ (docker-compose's, or CI's container), with the
//! connection in AMQP_HOST, AMQP_USERNAME, AMQP_PASSWORD and AMQP_VHOST, and a fake Firehose. Each
//! test declares its own quorum queue with the cluster policy's settings (delivery limit 5,
//! at-least-once dead-lettering) and checks that nothing is lost or dead-lettered by mistake.

use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use analytics_ingest::consumer::{run, Settings};
use analytics_ingest::flush::{PutResult, Sink};
use lapin::{
    options::{
        BasicPublishOptions, ExchangeDeclareOptions, QueueBindOptions, QueueDeclareOptions,
        QueueDeleteOptions,
    },
    types::{AMQPValue, FieldTable},
    BasicProperties, Channel, ExchangeKind,
};
use shared::events::{Event, EventsConfig, EXCHANGE, VIDEO_VIEWED};
use tokio::sync::watch;

fn config() -> EventsConfig {
    EventsConfig::from_env()
        .expect("set AMQP_HOST, AMQP_USERNAME and AMQP_PASSWORD (docker-compose rabbitmq)")
}

struct TestQueue {
    channel: Channel,
    name: &'static str,
    dlq: String,
    routing_key: String,
}

impl TestQueue {
    async fn new(config: &EventsConfig) -> Self {
        let connection = config
            .connect("analytics-test-setup")
            .await
            .expect("connect");
        let channel = connection.create_channel().await.expect("channel");
        let durable = ExchangeDeclareOptions {
            durable: true,
            ..Default::default()
        };
        for (name, kind) in [
            (EXCHANGE, ExchangeKind::Topic),
            ("test.dlx", ExchangeKind::Direct),
        ] {
            channel
                .exchange_declare(name.into(), kind, durable, FieldTable::default())
                .await
                .expect("declare exchange");
        }
        let id = uuid::Uuid::new_v4().simple().to_string();
        let name: &'static str = Box::leak(format!("test.analytics.{id}").into_boxed_str());
        let dlq = format!("{name}.dlq");
        let routing_key = format!("test.analytics.{id}");
        let quorum = |extra: Vec<(&str, AMQPValue)>| {
            let mut args = FieldTable::default();
            args.insert(
                "x-queue-type".into(),
                AMQPValue::LongString("quorum".into()),
            );
            for (k, v) in extra {
                args.insert(k.into(), v);
            }
            args
        };
        let declare = QueueDeclareOptions {
            durable: true,
            ..Default::default()
        };
        channel
            .queue_declare(dlq.as_str().into(), declare, quorum(vec![]))
            .await
            .expect("declare dead-letter queue");
        channel
            .queue_bind(
                dlq.as_str().into(),
                "test.dlx".into(),
                name.into(),
                QueueBindOptions::default(),
                FieldTable::default(),
            )
            .await
            .expect("bind dead-letter queue");
        channel
            .queue_declare(
                name.into(),
                declare,
                quorum(vec![
                    ("x-delivery-limit", AMQPValue::LongInt(5)),
                    (
                        "x-dead-letter-exchange",
                        AMQPValue::LongString("test.dlx".into()),
                    ),
                    (
                        "x-dead-letter-routing-key",
                        AMQPValue::LongString(name.into()),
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
                name.into(),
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

    /// Publish `n` views; returns their ids.
    async fn publish_views(&self, n: usize) -> HashSet<String> {
        let mut ids = HashSet::new();
        for _ in 0..n {
            let id = uuid::Uuid::new_v4().to_string();
            let e = Event::new(
                "/test",
                "us-west-2",
                VIDEO_VIEWED,
                id.clone(),
                serde_json::json!({ "video_id": uuid::Uuid::new_v4().to_string() }),
            );
            self.publish_raw(&serde_json::to_vec(&e).unwrap()).await;
            ids.insert(id);
        }
        ids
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

    /// Messages ready in `queue` (not counting any delivered and unacked).
    async fn ready(&self, queue: &str) -> u32 {
        self.channel
            .queue_declare(
                queue.into(),
                QueueDeclareOptions {
                    passive: true,
                    ..Default::default()
                },
                FieldTable::default(),
            )
            .await
            .expect("passive declare")
            .message_count()
    }

    async fn wait_ready(&self, queue: &str, want: u32, within: Duration) -> u32 {
        let deadline = tokio::time::Instant::now() + within;
        loop {
            let n = self.ready(queue).await;
            if n == want || tokio::time::Instant::now() >= deadline {
                return n;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }

    async fn delete(self) {
        for q in [self.name.to_string(), self.dlq.clone()] {
            let _ = self
                .channel
                .queue_delete(q.as_str().into(), QueueDeleteOptions::default())
                .await;
        }
    }
}

/// Accepts everything (or nothing, or never answers) and keeps the ids it accepted.
#[derive(Clone)]
struct FakeFirehose {
    mode: Arc<Mutex<Mode>>,
    accepted: Arc<Mutex<Vec<String>>>,
    calls: Arc<Mutex<usize>>,
}

#[derive(Clone, Copy)]
enum Mode {
    Accept,
    Fail,
    Hang,
}

impl FakeFirehose {
    fn new(mode: Mode) -> Self {
        Self {
            mode: Arc::new(Mutex::new(mode)),
            accepted: Arc::new(Mutex::new(Vec::new())),
            calls: Arc::new(Mutex::new(0)),
        }
    }

    fn ids(&self) -> HashSet<String> {
        self.accepted.lock().unwrap().iter().cloned().collect()
    }
}

impl Sink for FakeFirehose {
    async fn put(&self, records: Vec<Vec<u8>>) -> PutResult {
        *self.calls.lock().unwrap() += 1;
        let mode = *self.mode.lock().unwrap();
        match mode {
            Mode::Accept => {
                let mut acc = self.accepted.lock().unwrap();
                for r in &records {
                    let v: serde_json::Value = serde_json::from_slice(r).unwrap();
                    acc.push(v["id"].as_str().unwrap().to_string());
                }
                Ok(vec![true; records.len()])
            }
            Mode::Fail => Err("throttled".into()),
            Mode::Hang => {
                tokio::time::sleep(Duration::from_secs(3600)).await;
                Ok(vec![true; records.len()])
            }
        }
    }
}

fn settings(q: &TestQueue) -> Settings {
    Settings {
        queue: q.name,
        hold_limit: Duration::from_secs(2),
        pause: Duration::from_secs(2),
    }
}

async fn wait_for(within: Duration, mut done: impl FnMut() -> bool) -> bool {
    let deadline = tokio::time::Instant::now() + within;
    while tokio::time::Instant::now() < deadline {
        if done() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    done()
}

#[tokio::test]
async fn accepted_records_are_acked_and_nothing_is_left() {
    let config = config();
    let q = TestQueue::new(&config).await;
    let ids = q.publish_views(30).await;
    let sink = FakeFirehose::new(Mode::Accept);
    let (stop_tx, stop) = watch::channel(false);
    let task = tokio::spawn(run(
        config,
        "test-a".into(),
        sink.clone(),
        stop,
        settings(&q),
    ));

    assert!(wait_for(Duration::from_secs(15), || sink.ids().len() == 30).await);
    assert_eq!(sink.ids(), ids);
    stop_tx.send(true).unwrap();
    task.await.unwrap();
    assert_eq!(q.ready(q.name).await, 0);
    assert_eq!(q.ready(&q.dlq).await, 0);
    q.delete().await;
}

#[tokio::test]
async fn a_firehose_outage_hands_events_back_without_dead_lettering() {
    let config = config();
    let q = TestQueue::new(&config).await;
    let ids = q.publish_views(10).await;
    let sink = FakeFirehose::new(Mode::Fail);
    let (stop_tx, stop) = watch::channel(false);
    let task = tokio::spawn(run(
        config.clone(),
        "test-b".into(),
        sink.clone(),
        stop,
        settings(&q),
    ));

    // Several hold limits and pauses: each hands the events back with a nack, which doesn't count
    // toward the delivery limit, so after more than 5 rounds none are dead-lettered.
    tokio::time::sleep(Duration::from_secs(30)).await;
    assert!(*sink.calls.lock().unwrap() > 5);
    assert_eq!(q.ready(&q.dlq).await, 0);

    // Firehose recovers: every event gets through.
    *sink.mode.lock().unwrap() = Mode::Accept;
    assert!(wait_for(Duration::from_secs(20), || sink.ids().len() == 10).await);
    assert_eq!(sink.ids(), ids);
    stop_tx.send(true).unwrap();
    task.await.unwrap();
    assert_eq!(q.ready(q.name).await, 0);
    assert_eq!(q.ready(&q.dlq).await, 0);
    q.delete().await;
}

#[tokio::test]
async fn stopping_with_firehose_down_hands_everything_back() {
    let config = config();
    let q = TestQueue::new(&config).await;
    q.publish_views(10).await;
    let sink = FakeFirehose::new(Mode::Fail);
    let (stop_tx, stop) = watch::channel(false);
    let mut long = settings(&q);
    long.hold_limit = Duration::from_secs(600);
    let task = tokio::spawn(run(config, "test-c".into(), sink.clone(), stop, long));

    assert!(wait_for(Duration::from_secs(15), || *sink.calls.lock().unwrap() > 0).await);
    stop_tx.send(true).unwrap();
    // The shutdown budget is 8 s.
    tokio::time::timeout(Duration::from_secs(12), task)
        .await
        .expect("consumer stopped within the budget")
        .unwrap();
    assert_eq!(q.wait_ready(q.name, 10, Duration::from_secs(5)).await, 10);
    assert_eq!(q.ready(&q.dlq).await, 0);
    q.delete().await;
}

#[tokio::test]
async fn a_crash_mid_batch_loses_nothing() {
    let config = config();
    let q = TestQueue::new(&config).await;
    let ids = q.publish_views(10).await;

    // A put that never returns, then the process dies: nothing was acked.
    let hung = FakeFirehose::new(Mode::Hang);
    let (_tx, stop) = watch::channel(false);
    let task = tokio::spawn(run(
        config.clone(),
        "test-d1".into(),
        hung.clone(),
        stop,
        settings(&q),
    ));
    assert!(wait_for(Duration::from_secs(15), || *hung.calls.lock().unwrap() > 0).await);
    task.abort();
    let _ = task.await;

    let sink = FakeFirehose::new(Mode::Accept);
    let (stop_tx, stop) = watch::channel(false);
    let task = tokio::spawn(run(
        config,
        "test-d2".into(),
        sink.clone(),
        stop,
        settings(&q),
    ));
    assert!(wait_for(Duration::from_secs(20), || sink.ids().len() == 10).await);
    assert_eq!(sink.ids(), ids);
    stop_tx.send(true).unwrap();
    task.await.unwrap();
    assert_eq!(q.ready(&q.dlq).await, 0);
    q.delete().await;
}

#[tokio::test]
async fn an_event_that_cant_go_into_the_lake_is_dead_lettered() {
    let config = config();
    let q = TestQueue::new(&config).await;
    q.publish_raw(b"not json").await;
    let bad_id = Event::new(
        "/test",
        "us-west-2",
        VIDEO_VIEWED,
        format!("comment.created:{}", uuid::Uuid::new_v4()),
        serde_json::json!({ "video_id": uuid::Uuid::new_v4().to_string() }),
    );
    q.publish_raw(&serde_json::to_vec(&bad_id).unwrap()).await;
    let ids = q.publish_views(1).await;
    let sink = FakeFirehose::new(Mode::Accept);
    let (stop_tx, stop) = watch::channel(false);
    let task = tokio::spawn(run(
        config,
        "test-e".into(),
        sink.clone(),
        stop,
        settings(&q),
    ));

    assert!(wait_for(Duration::from_secs(15), || sink.ids().len() == 1).await);
    assert_eq!(sink.ids(), ids);
    assert_eq!(q.wait_ready(&q.dlq, 2, Duration::from_secs(10)).await, 2);
    stop_tx.send(true).unwrap();
    task.await.unwrap();
    q.delete().await;
}
