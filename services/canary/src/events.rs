//! End-to-end checks of RabbitMQ (docs/DESIGN.md §10.19): the canary reads the `rewind.events.log`
//! stream, which receives every event, so it can see what the services published without taking
//! anything from a consumer's queue.
//!
//! The reader starts at the stream's tail (`x-stream-offset: next`) before the run does anything,
//! so it sees exactly the events the run causes. Stream deliveries over AMQP 0-9-1 need a prefetch,
//! and each one is acked to give the broker credit for the next.

use std::sync::Arc;
use std::time::Duration;

use lapin::{
    options::{
        BasicAckOptions, BasicConsumeOptions, BasicPublishOptions, BasicQosOptions,
        ConfirmSelectOptions,
    },
    types::{AMQPValue, FieldTable},
    BasicProperties, Channel, Confirmation, Connection,
};
use shared::events::{Event, EventsConfig, EXCHANGE};
use tokio::sync::Mutex;

pub const EVENT_LOG: &str = "rewind.events.log";
pub const PING: &str = "canary.ping";
/// How long an event may take from the service's write to the log.
pub const ARRIVAL_TIMEOUT: Duration = Duration::from_secs(10);

pub struct EventLog {
    connection: Connection,
    channel: Channel,
    seen: Arc<Mutex<Vec<Event>>>,
}

impl EventLog {
    /// Connect as the canary's broker user and start reading the log's new events.
    pub async fn open(config: &EventsConfig) -> Result<Self, String> {
        let connection = config
            .connect("canary")
            .await
            .map_err(|e| format!("connect to RabbitMQ: {e}"))?;
        let channel = connection
            .create_channel()
            .await
            .map_err(|e| format!("open a channel: {e}"))?;
        channel
            .basic_qos(100, BasicQosOptions { global: false })
            .await
            .map_err(|e| format!("set prefetch: {e}"))?;
        let mut args = FieldTable::default();
        args.insert(
            "x-stream-offset".into(),
            AMQPValue::LongString("next".into()),
        );
        let mut consumer = channel
            .basic_consume(
                EVENT_LOG.into(),
                "canary".into(),
                BasicConsumeOptions::default(),
                args,
            )
            .await
            .map_err(|e| format!("read {EVENT_LOG}: {e}"))?;

        let seen = Arc::new(Mutex::new(Vec::new()));
        let sink = seen.clone();
        tokio::spawn(async move {
            use futures_util::StreamExt;
            while let Some(Ok(delivery)) = consumer.next().await {
                if let Ok(event) = serde_json::from_slice::<Event>(&delivery.data) {
                    sink.lock().await.push(event);
                }
                let _ = delivery.acker.ack(BasicAckOptions::default()).await;
            }
        });
        Ok(Self {
            connection,
            channel,
            seen,
        })
    }

    /// Publish the canary's own ping, with a confirm, and return its id.
    pub async fn ping(&self, region: &str) -> Result<String, String> {
        let channel = self
            .connection
            .create_channel()
            .await
            .map_err(|e| format!("open a channel: {e}"))?;
        channel
            .confirm_select(ConfirmSelectOptions::default())
            .await
            .map_err(|e| format!("enable confirms: {e}"))?;
        let id = format!("canary.ping:{}", uuid::Uuid::new_v4());
        let event = Event::new(
            &format!("/rewind/{region}/canary"),
            region,
            PING,
            id.clone(),
            serde_json::json!({}),
        );
        let confirm = channel
            .basic_publish(
                EXCHANGE.into(),
                PING.into(),
                BasicPublishOptions {
                    mandatory: true,
                    ..Default::default()
                },
                &serde_json::to_vec(&event).expect("an event always serializes"),
                BasicProperties::default()
                    .with_delivery_mode(2)
                    .with_content_type("application/cloudevents+json".into())
                    .with_message_id(id.as_str().into()),
            )
            .await
            .map_err(|e| format!("publish {PING}: {e}"))?;
        let outcome = tokio::time::timeout(ARRIVAL_TIMEOUT, confirm)
            .await
            .map_err(|_| format!("no confirm for {PING} within {ARRIVAL_TIMEOUT:?}"))?
            .map_err(|e| format!("confirm for {PING}: {e}"))?;
        let _ = channel.close(200, "bye".into()).await;
        match outcome {
            Confirmation::Ack(None) => Ok(id),
            Confirmation::Ack(Some(_)) => Err(format!("{PING} was unroutable (returned)")),
            other => Err(format!("{PING} not confirmed: {other:?}")),
        }
    }

    /// Wait until an event of `event_type` matching `matches` has arrived.
    pub async fn wait_for(
        &self,
        event_type: &str,
        matches: impl Fn(&Event) -> bool,
    ) -> Result<Event, String> {
        let deadline = tokio::time::Instant::now() + ARRIVAL_TIMEOUT;
        loop {
            if let Some(e) = self
                .seen
                .lock()
                .await
                .iter()
                .find(|e| e.event_type == event_type && matches(e))
            {
                return Ok(e.clone());
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(format!(
                    "no {event_type} event in {EVENT_LOG} within {ARRIVAL_TIMEOUT:?}"
                ));
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }

    /// Events of `event_type` matching `matches` seen so far.
    pub async fn count(&self, event_type: &str, matches: impl Fn(&Event) -> bool) -> usize {
        self.seen
            .lock()
            .await
            .iter()
            .filter(|e| e.event_type == event_type && matches(e))
            .count()
    }

    pub async fn close(self) {
        let _ = self.channel.close(200, "bye".into()).await;
        let _ = self.connection.close(200, "bye".into()).await;
    }
}
