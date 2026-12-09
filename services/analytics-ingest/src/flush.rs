//! Getting one batch of records accepted by Firehose (docs/DESIGN.md §10.20).
//!
//! `PutRecordBatch` can succeed as a call while failing some of its records, so every record is
//! judged by its own entry in the response: a record is confirmed only when Firehose returns a
//! `RecordId` for it, and only the failed ones are sent again. A failed call (throttled,
//! unreachable, even access denied) is retried the same way, with capped, jittered backoff. The
//! batch gives up after [`HOLD_LIMIT`], so the consumer can hand its events back to the queue well
//! before RabbitMQ's consumer timeout, and, once the pod is stopping, after the shutdown budget.

use std::future::Future;
use std::time::Duration;

use tokio::time::Instant;

use tokio::sync::watch;

/// How long a batch keeps retrying before its events go back to the queue. The queue's consumer
/// timeout is 30 minutes (helm/messaging/values.yaml); a consumer holding deliveries past it is
/// cancelled by the broker.
pub const HOLD_LIMIT: Duration = Duration::from_secs(10 * 60);

/// After SIGTERM, the time left for the put in flight and any retry. With the 5 s the rest of the
/// shutdown takes, this fits the default 30 s grace period.
pub const SHUTDOWN_BUDGET: Duration = Duration::from_secs(8);

const MAX_BACKOFF: Duration = Duration::from_secs(30);

/// What Firehose said about each record of one call, in order: `true` for accepted.
pub type PutResult = Result<Vec<bool>, String>;

/// Something that accepts newline-terminated JSON records. Firehose in production, a fake in tests.
pub trait Sink: Send + Sync {
    fn put(&self, records: Vec<Vec<u8>>) -> impl Future<Output = PutResult> + Send;
}

/// The result of [`flush`]: which items Firehose accepted and which it didn't, by their position
/// in the batch.
#[derive(Debug, Default, PartialEq)]
pub struct Flushed {
    pub confirmed: Vec<usize>,
    pub unconfirmed: Vec<usize>,
}

/// Why [`flush`] stopped before every record was accepted.
#[derive(Debug, PartialEq, Eq)]
pub enum GaveUp {
    No,
    HoldLimit,
    Shutdown,
}

/// Send `records` until each is accepted, the hold limit passes, or the shutdown budget runs out.
pub async fn flush<S: Sink>(
    sink: &S,
    records: &[Vec<u8>],
    hold_limit: Duration,
    mut stop: watch::Receiver<bool>,
) -> (Flushed, GaveUp) {
    let started = Instant::now();
    let mut pending: Vec<usize> = (0..records.len()).collect();
    let mut confirmed = Vec::with_capacity(records.len());
    let mut attempt = 0u32;
    let mut stop_deadline: Option<Instant> = (*stop.borrow()).then(|| started + SHUTDOWN_BUDGET);

    while !pending.is_empty() {
        let batch: Vec<Vec<u8>> = pending.iter().map(|&i| records[i].clone()).collect();
        let put = sink.put(batch);
        tokio::pin!(put);
        let result = match stop_deadline {
            Some(deadline) => tokio::time::timeout_at(deadline, &mut put).await.ok(),
            None => tokio::select! {
                r = &mut put => Some(r),
                _ = stopped(&mut stop) => {
                    let deadline = Instant::now() + SHUTDOWN_BUDGET;
                    stop_deadline = Some(deadline);
                    tokio::time::timeout_at(deadline, &mut put).await.ok()
                }
            },
        };

        match result {
            Some(Ok(accepted)) if accepted.len() == pending.len() => {
                let mut still = Vec::new();
                for (i, ok) in pending.iter().zip(accepted) {
                    if ok {
                        confirmed.push(*i);
                    } else {
                        still.push(*i);
                    }
                }
                if !still.is_empty() {
                    shared::metrics::record_analytics("failed", still.len() as u64);
                    tracing::warn!(
                        failed = still.len(),
                        "Firehose refused some records; resending them"
                    );
                }
                if still.len() < pending.len() {
                    attempt = 0;
                }
                pending = still;
            }
            Some(Ok(accepted)) => {
                // A response that doesn't match the request can't be trusted for any record.
                tracing::warn!(
                    sent = pending.len(),
                    answered = accepted.len(),
                    "Firehose answered for the wrong number of records; resending all"
                );
                shared::metrics::record_analytics("failed", pending.len() as u64);
            }
            Some(Err(e)) => {
                tracing::warn!(error = %e, records = pending.len(), "PutRecordBatch failed; retrying");
                shared::metrics::record_analytics("failed", pending.len() as u64);
            }
            None => {
                tracing::warn!(
                    records = pending.len(),
                    "shutdown budget ran out with a put in flight"
                );
            }
        }
        if pending.is_empty() {
            break;
        }

        let wait = backoff(attempt);
        attempt += 1;
        let now = Instant::now();
        if let Some(deadline) = stop_deadline {
            if now + wait >= deadline {
                return (unconfirmed(confirmed, pending), GaveUp::Shutdown);
            }
        } else if now.duration_since(started) + wait >= hold_limit {
            return (unconfirmed(confirmed, pending), GaveUp::HoldLimit);
        }
        tokio::select! {
            _ = tokio::time::sleep(wait) => {}
            _ = stopped(&mut stop), if stop_deadline.is_none() => {
                stop_deadline = Some(Instant::now() + SHUTDOWN_BUDGET);
            }
        }
    }
    (
        Flushed {
            confirmed,
            unconfirmed: Vec::new(),
        },
        GaveUp::No,
    )
}

fn unconfirmed(confirmed: Vec<usize>, pending: Vec<usize>) -> Flushed {
    Flushed {
        confirmed,
        unconfirmed: pending,
    }
}

/// Resolves once the stop flag is true (or its sender is gone). Returns `()` so no borrow of the
/// flag is held across an await.
pub async fn stopped(stop: &mut watch::Receiver<bool>) {
    let _ = stop.wait_for(|s| *s).await;
}

/// Full jitter over a cap doubling from 100 ms to 30 s.
fn backoff(attempt: u32) -> Duration {
    let cap = Duration::from_millis(100)
        .saturating_mul(1u32 << attempt.min(9))
        .min(MAX_BACKOFF);
    let n = uuid::Uuid::new_v4().as_u128() as u64;
    cap.mul_f64((n as f64 / u64::MAX as f64).max(0.05))
}

/// The Firehose sink: one `PutRecordBatch` per call.
pub struct Firehose {
    client: aws_sdk_firehose::Client,
    stream: String,
}

impl Firehose {
    pub async fn from_env() -> Self {
        let stream = std::env::var("FIREHOSE_STREAM").expect("FIREHOSE_STREAM must be set");
        let shared = shared::aws::base_config().await;
        let mut builder = aws_sdk_firehose::config::Builder::from(&shared);
        if let Ok(endpoint) = std::env::var("FIREHOSE_ENDPOINT") {
            builder = builder.endpoint_url(endpoint);
        }
        Self {
            client: aws_sdk_firehose::Client::from_conf(builder.build()),
            stream,
        }
    }
}

impl Sink for Firehose {
    async fn put(&self, records: Vec<Vec<u8>>) -> PutResult {
        use aws_sdk_firehose::{primitives::Blob, types::Record};
        let records: Vec<Record> = records
            .into_iter()
            .map(|r| Record::builder().data(Blob::new(r)).build())
            .collect::<Result<_, _>>()
            .map_err(|e| e.to_string())?;
        let out = self
            .client
            .put_record_batch()
            .delivery_stream_name(&self.stream)
            .set_records(Some(records))
            .send()
            .await
            .map_err(|e| aws_sdk_firehose::error::DisplayErrorContext(e).to_string())?;
        Ok(out
            .request_responses()
            .iter()
            .map(|r| r.record_id().is_some() && r.error_code().is_none())
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::Mutex;

    /// Replies with the scripted answers in order, then accepts everything.
    struct Fake {
        script: Mutex<VecDeque<Script>>,
        calls: Mutex<Vec<usize>>,
    }

    enum Script {
        Fail,
        RefuseFirst(usize),
        Hang,
    }

    impl Fake {
        fn new(script: Vec<Script>) -> Self {
            Self {
                script: Mutex::new(script.into()),
                calls: Mutex::new(Vec::new()),
            }
        }
    }

    impl Sink for Fake {
        async fn put(&self, records: Vec<Vec<u8>>) -> PutResult {
            self.calls.lock().unwrap().push(records.len());
            let next = self.script.lock().unwrap().pop_front();
            match next {
                None => Ok(vec![true; records.len()]),
                Some(Script::Fail) => Err("throttled".into()),
                Some(Script::RefuseFirst(n)) => Ok((0..records.len()).map(|i| i >= n).collect()),
                Some(Script::Hang) => {
                    tokio::time::sleep(Duration::from_secs(3600)).await;
                    Ok(vec![true; records.len()])
                }
            }
        }
    }

    fn records(n: usize) -> Vec<Vec<u8>> {
        (0..n)
            .map(|i| format!("{{\"id\":\"{i}\"}}\n").into_bytes())
            .collect()
    }

    fn running() -> watch::Receiver<bool> {
        let (tx, rx) = watch::channel(false);
        std::mem::forget(tx);
        rx
    }

    #[tokio::test(start_paused = true)]
    async fn all_accepted_first_time() {
        let sink = Fake::new(vec![]);
        let (f, why) = flush(&sink, &records(3), HOLD_LIMIT, running()).await;
        assert_eq!(why, GaveUp::No);
        assert_eq!(f.confirmed, vec![0, 1, 2]);
        assert_eq!(*sink.calls.lock().unwrap(), vec![3]);
    }

    #[tokio::test(start_paused = true)]
    async fn only_refused_records_are_resent() {
        let sink = Fake::new(vec![Script::RefuseFirst(2), Script::RefuseFirst(1)]);
        let (f, why) = flush(&sink, &records(5), HOLD_LIMIT, running()).await;
        assert_eq!(why, GaveUp::No);
        let mut c = f.confirmed.clone();
        c.sort();
        assert_eq!(c, vec![0, 1, 2, 3, 4]);
        assert_eq!(*sink.calls.lock().unwrap(), vec![5, 2, 1]);
    }

    #[tokio::test(start_paused = true)]
    async fn failed_calls_are_retried() {
        let sink = Fake::new(vec![Script::Fail, Script::Fail, Script::Fail]);
        let (f, why) = flush(&sink, &records(2), HOLD_LIMIT, running()).await;
        assert_eq!(why, GaveUp::No);
        assert_eq!(f.confirmed.len(), 2);
        assert_eq!(sink.calls.lock().unwrap().len(), 4);
    }

    #[tokio::test(start_paused = true)]
    async fn gives_up_at_the_hold_limit() {
        let sink = Fake::new((0..10_000).map(|_| Script::Fail).collect());
        let started = tokio::time::Instant::now();
        let (f, why) = flush(&sink, &records(4), HOLD_LIMIT, running()).await;
        assert_eq!(why, GaveUp::HoldLimit);
        assert_eq!(f.unconfirmed, vec![0, 1, 2, 3]);
        assert!(f.confirmed.is_empty());
        assert!(started.elapsed() <= HOLD_LIMIT);
    }

    #[tokio::test(start_paused = true)]
    async fn keeps_what_was_accepted_when_giving_up() {
        let mut script = vec![Script::RefuseFirst(1)];
        script.extend((0..10_000).map(|_| Script::Fail));
        let sink = Fake::new(script);
        let (f, why) = flush(&sink, &records(3), HOLD_LIMIT, running()).await;
        assert_eq!(why, GaveUp::HoldLimit);
        assert_eq!(f.confirmed, vec![1, 2]);
        assert_eq!(f.unconfirmed, vec![0]);
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_bounds_a_put_in_flight() {
        let sink = Fake::new(vec![Script::Hang]);
        let (tx, rx) = watch::channel(false);
        let started = tokio::time::Instant::now();
        let task = tokio::spawn(async move { flush(&sink, &records(2), HOLD_LIMIT, rx).await });
        tokio::time::sleep(Duration::from_secs(1)).await;
        tx.send(true).unwrap();
        let (f, why) = task.await.unwrap();
        assert_eq!(why, GaveUp::Shutdown);
        assert_eq!(f.unconfirmed, vec![0, 1]);
        assert!(started.elapsed() <= Duration::from_secs(1) + SHUTDOWN_BUDGET);
    }

    #[tokio::test(start_paused = true)]
    async fn a_stopping_pod_still_flushes_within_the_budget() {
        let sink = Fake::new(vec![Script::Fail]);
        let (tx, rx) = watch::channel(true);
        let (f, why) = flush(&sink, &records(2), HOLD_LIMIT, rx).await;
        drop(tx);
        assert_eq!(why, GaveUp::No);
        assert_eq!(f.confirmed.len(), 2);
    }

    #[test]
    fn backoff_is_capped() {
        for a in 0..40 {
            assert!(backoff(a) <= MAX_BACKOFF);
        }
    }
}
