//! The batching consumer (docs/DESIGN.md §10.20). Unlike `shared::events::spawn_consumer`, which
//! acks one event at a time, this one holds up to a batch of deliveries unacknowledged while
//! Firehose takes them, and acks each only once Firehose has accepted its record. So a pod killed
//! at any point loses nothing that reached the queue: whatever it hadn't acked is delivered again
//! (Firehose and the lake's queries tolerate the duplicates).
//!
//! Handing events back uses `basic.nack` with requeue on purpose: since RabbitMQ 4.3 it doesn't
//! count toward the delivery limit, so a Firehose outage can't dead-letter good events. Poison
//! (malformed) events are rejected without requeue and go to the dead-letter queue at once. A
//! closed channel would also return the deliveries but count each toward the limit, so the
//! consumer is cancelled first and everything held is nacked before the channel ever closes.

use std::time::Duration;

use futures_util::StreamExt;
use lapin::{
    message::Delivery,
    options::{
        BasicAckOptions, BasicCancelOptions, BasicConsumeOptions, BasicNackOptions,
        BasicQosOptions, BasicRejectOptions,
    },
    types::FieldTable,
    Channel, Consumer,
};
use tokio::sync::watch;
use tokio::time::Instant;

use crate::flush::{flush, stopped, GaveUp, Sink, HOLD_LIMIT};
use crate::record::{LakeRecord, QUEUE};
use shared::events::{Event, EventsConfig};

/// Deliveries the broker may have outstanding to this consumer: one batch held while it is sent,
/// plus the next one arriving.
pub const PREFETCH: u16 = 1000;
/// PutRecordBatch takes at most 500 records and 4 MiB per call.
pub const MAX_RECORDS: usize = 500;
pub const MAX_BYTES: usize = 3_500_000;
/// A batch is sent at the latest this long after its first event arrived.
pub const MAX_AGE: Duration = Duration::from_secs(5);
/// How long to wait after handing events back before consuming again.
const PAUSE: Duration = Duration::from_secs(60);

/// The queue, how long a batch may keep retrying, and how long to pause after handing it back.
/// Tests use their own queue and shorter times.
#[derive(Clone, Copy, Debug)]
pub struct Settings {
    pub queue: &'static str,
    pub hold_limit: Duration,
    pub pause: Duration,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            queue: QUEUE,
            hold_limit: HOLD_LIMIT,
            pause: PAUSE,
        }
    }
}

struct Batch {
    deliveries: Vec<Delivery>,
    lines: Vec<Vec<u8>>,
    bytes: usize,
    first: Option<Instant>,
}

impl Batch {
    fn new() -> Self {
        Self {
            deliveries: Vec::new(),
            lines: Vec::new(),
            bytes: 0,
            first: None,
        }
    }

    fn full(&self) -> bool {
        self.lines.len() >= MAX_RECORDS || self.bytes >= MAX_BYTES
    }
}

/// How one consuming session ended.
enum End {
    /// The pod is stopping; everything is acked or handed back.
    Stopped,
    /// Firehose kept failing; everything was handed back. Pause, then consume again.
    Paused,
    /// The channel or connection failed; reconnect.
    Broken,
}

/// Consume until the stop flag turns true. Reconnects with a jittered backoff.
pub async fn run<S: Sink>(
    config: EventsConfig,
    name: String,
    sink: S,
    stop: watch::Receiver<bool>,
    settings: Settings,
) {
    let mut failures = 0u32;
    while !*stop.borrow() {
        let opened = async {
            let connection = config.connect(&name).await?;
            let channel = connection.create_channel().await?;
            channel
                .basic_qos(PREFETCH, BasicQosOptions { global: false })
                .await?;
            Ok::<_, lapin::Error>((connection, channel))
        }
        .await;
        let (connection, channel) = match opened {
            Ok(c) => c,
            Err(e) => {
                failures += 1;
                let wait = jittered(Duration::from_secs(1 << failures.min(5)));
                tracing::warn!(error = %e, retry_in_ms = wait.as_millis() as u64, "can't reach the broker; retrying");
                sleep_unless_stopped(wait, stop.clone()).await;
                continue;
            }
        };

        // One channel per connection; consume again on it after each pause.
        let mut tag = 0u32;
        let end = loop {
            tag += 1;
            let consumer_tag = format!("{name}-{tag}");
            let consumer = match channel
                .basic_consume(
                    settings.queue.into(),
                    consumer_tag.as_str().into(),
                    BasicConsumeOptions::default(),
                    FieldTable::default(),
                )
                .await
            {
                Ok(c) => c,
                Err(e) => {
                    tracing::warn!(error = %e, "can't consume; reconnecting");
                    break End::Broken;
                }
            };
            failures = 0;
            tracing::info!(queue = settings.queue, "consuming");
            match session(
                &channel,
                consumer,
                &consumer_tag,
                &sink,
                stop.clone(),
                settings,
            )
            .await
            {
                End::Paused => {
                    shared::metrics::record_analytics_pause();
                    let wait = jittered(settings.pause);
                    tracing::warn!(
                        pause_ms = wait.as_millis() as u64,
                        "Firehose kept failing; events handed back, pausing"
                    );
                    sleep_unless_stopped(wait, stop.clone()).await;
                    if *stop.borrow() {
                        break End::Stopped;
                    }
                }
                other => break other,
            }
        };
        shared::metrics::set_analytics_oldest_held_since(None);
        let _ = channel.close(200, "bye".into()).await;
        let _ = connection.close(200, "bye".into()).await;
        if let End::Stopped = end {
            break;
        }
        failures += 1;
        sleep_unless_stopped(jittered(Duration::from_secs(1)), stop.clone()).await;
    }
}

/// One consumer: collect deliveries into batches and send each, until the pod stops, the channel
/// fails, or a batch can't get through within the hold limit.
async fn session<S: Sink>(
    channel: &Channel,
    mut consumer: Consumer,
    consumer_tag: &str,
    sink: &S,
    mut stop: watch::Receiver<bool>,
    settings: Settings,
) -> End {
    let mut batch = Batch::new();
    loop {
        let deadline = batch.first.map(|t| t + MAX_AGE);
        let next = tokio::select! {
            biased;
            _ = stopped(&mut stop) => None,
            _ = sleep_until(deadline) => Some(None),
            d = consumer.next() => Some(Some(d)),
        };
        let stopping = next.is_none();
        match next {
            None | Some(None) => {}
            Some(Some(None)) => {
                tracing::warn!("the broker cancelled the consumer; reconnecting");
                return End::Broken;
            }
            Some(Some(Some(Err(e)))) => {
                tracing::warn!(error = %e, "consumer failed; reconnecting");
                return End::Broken;
            }
            Some(Some(Some(Ok(delivery)))) => {
                if !add(&mut batch, delivery).await {
                    return End::Broken;
                }
                if !batch.full() {
                    continue;
                }
            }
        }

        if stopping {
            // Take no more: the broker stops sending, then the batch gets its last chance.
            let _ = channel
                .basic_cancel(consumer_tag.into(), BasicCancelOptions::default())
                .await;
        }
        let gave_up = send(&mut batch, sink, stop.clone(), settings.hold_limit).await;
        match gave_up {
            Ok(GaveUp::No) if !stopping => continue,
            Ok(GaveUp::HoldLimit) => {
                let _ = channel
                    .basic_cancel(consumer_tag.into(), BasicCancelOptions::default())
                    .await;
                hand_back_everything(channel).await;
                return End::Paused;
            }
            Ok(_) => {
                hand_back_everything(channel).await;
                return End::Stopped;
            }
            Err(()) => return End::Broken,
        }
    }
}

/// Add one delivery to the batch, or dead-letter it if it can't go into the lake. False if the
/// channel failed.
async fn add(batch: &mut Batch, delivery: Delivery) -> bool {
    let record = serde_json::from_slice::<Event>(&delivery.data)
        .map_err(|e| e.to_string())
        .and_then(|e| LakeRecord::from_event(&e));
    match record {
        Ok(r) => {
            let line = r.to_line();
            batch.bytes += line.len();
            batch.lines.push(line);
            batch.deliveries.push(delivery);
            if batch.first.is_none() {
                batch.first = Some(Instant::now());
                shared::metrics::set_analytics_oldest_held_since(
                    Some(std::time::SystemTime::now()),
                );
            }
            true
        }
        Err(why) => {
            tracing::warn!(why, "event can't go into the lake; dead-lettering it");
            shared::metrics::record_analytics("malformed", 1);
            shared::metrics::record_event_consumed(QUEUE, "malformed");
            delivery
                .acker
                .reject(BasicRejectOptions { requeue: false })
                .await
                .is_ok()
        }
    }
}

/// Send the batch and ack what Firehose accepted. Unaccepted deliveries are dropped from the batch
/// unacked, for [`hand_back_everything`]. Err if an ack failed (the channel is gone).
async fn send<S: Sink>(
    batch: &mut Batch,
    sink: &S,
    stop: watch::Receiver<bool>,
    hold_limit: Duration,
) -> Result<GaveUp, ()> {
    if batch.lines.is_empty() {
        *batch = Batch::new();
        return Ok(GaveUp::No);
    }
    let started = Instant::now();
    let (flushed, gave_up) = flush(sink, &batch.lines, hold_limit, stop).await;
    let mut deliveries: Vec<Option<Delivery>> = std::mem::take(&mut batch.deliveries)
        .into_iter()
        .map(Some)
        .collect();
    *batch = Batch::new();
    shared::metrics::set_analytics_oldest_held_since(None);
    let mut ok = true;
    for i in &flushed.confirmed {
        if let Some(d) = deliveries[*i].take() {
            if d.acker.ack(BasicAckOptions::default()).await.is_err() {
                ok = false;
            }
        }
    }
    shared::metrics::record_analytics("delivered", flushed.confirmed.len() as u64);
    for _ in &flushed.confirmed {
        shared::metrics::record_event_consumed(QUEUE, "processed");
    }
    if !flushed.unconfirmed.is_empty() {
        shared::metrics::record_analytics("requeued", flushed.unconfirmed.len() as u64);
    }
    if gave_up == GaveUp::No {
        shared::metrics::record_analytics_flush(started.elapsed());
    }
    if ok {
        Ok(gave_up)
    } else {
        tracing::warn!("ack failed; reconnecting");
        Err(())
    }
}

/// Requeue every delivery still unacknowledged on the channel, including any the client has
/// received but not yet read (delivery tag 0 with `multiple` means all of them).
async fn hand_back_everything(channel: &Channel) {
    if let Err(e) = channel
        .basic_nack(
            0,
            BasicNackOptions {
                multiple: true,
                requeue: true,
            },
        )
        .await
    {
        tracing::warn!(error = %e, "couldn't hand events back; the broker will redeliver them when the channel closes");
    }
}

async fn sleep_until(deadline: Option<Instant>) {
    match deadline {
        Some(d) => tokio::time::sleep_until(d).await,
        None => std::future::pending().await,
    }
}

async fn sleep_unless_stopped(wait: Duration, mut stop: watch::Receiver<bool>) {
    tokio::select! {
        _ = tokio::time::sleep(wait) => {}
        _ = stopped(&mut stop) => {}
    }
}

fn jittered(d: Duration) -> Duration {
    let n = uuid::Uuid::new_v4().as_u128() as u64;
    d.mul_f64(0.5 + 0.5 * (n as f64 / u64::MAX as f64))
}
