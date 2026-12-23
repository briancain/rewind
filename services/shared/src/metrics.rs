//! Prometheus metrics for every service: request duration per route, calls to other services, cache
//! lookups, and message processing time for the SQS consumers.
//!
//! Names and labels follow the OpenTelemetry semantic conventions (`http.server.request.duration`,
//! `http.client.request.duration`, `messaging.process.duration`) as Prometheus spells them, so dashboards and alerts read the same
//! across services. Labels are bounded on purpose: the route is the matched route template, never
//! the raw path, and unknown methods collapse to `_OTHER`, so a scanner can't create series.
//!
//! The registry is process-global because every request and every message records into it, and the
//! metrics listener (see `shared::server`) is the only reader.

use std::sync::LazyLock;
use std::time::Duration;

use axum::{
    http::{header, Method, StatusCode},
    response::IntoResponse,
    routing::get,
    Router,
};
use prometheus_client::{
    encoding::{text::encode, EncodeLabelSet},
    metrics::{counter::Counter, family::Family, gauge::Gauge, histogram::Histogram},
    registry::{Registry, Unit},
};

/// Bucket boundaries in seconds: the OpenTelemetry default for `http.server.request.duration`.
const DURATION_BUCKETS: [f64; 14] = [
    0.005, 0.01, 0.025, 0.05, 0.075, 0.1, 0.25, 0.5, 0.75, 1.0, 2.5, 5.0, 7.5, 10.0,
];

/// `http_route` for a request that matched no route (404s, probes for paths we don't serve).
pub const UNMATCHED_ROUTE: &str = "unmatched";

#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
struct HttpLabels {
    http_request_method: String,
    http_route: String,
    http_response_status_code: u16,
}

#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
struct MessageLabels {
    messaging_destination_name: String,
    /// Empty on success, which PromQL treats the same as the label being absent.
    error_type: String,
}

#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
struct ClientLabels {
    /// The called service's name (`identity`, `social`), not its URL, so the label stays bounded.
    server_address: String,
    http_request_method: String,
    /// 0 when no response came back (timeout, refused connection); `error_type` says which.
    http_response_status_code: u16,
    error_type: String,
}

#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
struct PublishedLabels {
    /// The event type, which is also its routing key (`video.published`).
    event_type: String,
    outcome: String,
}

#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
struct ConsumedLabels {
    queue: String,
    outcome: String,
}

#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
struct OutcomeLabels {
    outcome: String,
}

#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
struct DependencyLabels {
    dependency: String,
}

#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
struct ResultLabels {
    result: String,
}

#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
struct ReasonLabels {
    reason: String,
}

#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
struct CacheLabels {
    operation: String,
    result: String,
}

type DurationFamily<L> = Family<L, Histogram, fn() -> Histogram>;

struct Metrics {
    registry: Registry,
    http: DurationFamily<HttpLabels>,
    client: DurationFamily<ClientLabels>,
    cache: Family<CacheLabels, Counter>,
    messages: DurationFamily<MessageLabels>,
    events_published: Family<PublishedLabels, Counter>,
    events_consumed: Family<ConsumedLabels, Counter>,
    analytics_records: Family<OutcomeLabels, Counter>,
    analytics_flush: Histogram,
    analytics_held_age: Gauge,
    analytics_pauses: Counter,
    recommendations_responses: Family<OutcomeLabels, Counter>,
    recommendations_degraded: Family<DependencyLabels, Counter>,
    recommendations_trending_refresh: Family<ResultLabels, Counter>,
    recommendations_dropped: Family<ReasonLabels, Counter>,
    recommendations_trending_last_read: Gauge,
    recommendations_trending_computed_at: Gauge,
}

fn duration_histogram() -> Histogram {
    Histogram::new(DURATION_BUCKETS)
}

static METRICS: LazyLock<Metrics> = LazyLock::new(|| {
    let mut registry = Registry::default();
    let http: DurationFamily<HttpLabels> = Family::new_with_constructor(duration_histogram);
    registry.register_with_unit(
        "http_server_request_duration",
        "Duration of HTTP server requests",
        Unit::Seconds,
        http.clone(),
    );
    let client: DurationFamily<ClientLabels> = Family::new_with_constructor(duration_histogram);
    registry.register_with_unit(
        "http_client_request_duration",
        "Duration of HTTP requests to other services",
        Unit::Seconds,
        client.clone(),
    );
    let cache = Family::<CacheLabels, Counter>::default();
    registry.register(
        "cache_requests",
        "Cache operations by result (hit, miss, ok, error)",
        cache.clone(),
    );
    let messages: DurationFamily<MessageLabels> = Family::new_with_constructor(duration_histogram);
    registry.register_with_unit(
        "messaging_process_duration",
        "Duration of processing one queue message",
        Unit::Seconds,
        messages.clone(),
    );
    let events_published = Family::<PublishedLabels, Counter>::default();
    registry.register(
        "events_published",
        "Events handed to the publisher, by outcome (confirmed, or why it was lost)",
        events_published.clone(),
    );
    let events_consumed = Family::<ConsumedLabels, Counter>::default();
    registry.register(
        "events_consumed",
        "Events delivered to a consumer, by outcome (processed, retried, malformed)",
        events_consumed.clone(),
    );
    let analytics_records = Family::<OutcomeLabels, Counter>::default();
    registry.register(
        "analytics_records",
        "analytics-ingest records by outcome (delivered, failed, malformed, requeued)",
        analytics_records.clone(),
    );
    let analytics_flush = duration_histogram();
    registry.register_with_unit(
        "analytics_flush_duration",
        "Time to get one batch accepted by Firehose, retries included",
        Unit::Seconds,
        analytics_flush.clone(),
    );
    let analytics_held_age = Gauge::default();
    registry.register_with_unit(
        "analytics_oldest_held_timestamp",
        "When analytics-ingest received the oldest event it still holds unacknowledged, in Unix time (0 when none)",
        Unit::Seconds,
        analytics_held_age.clone(),
    );
    let analytics_pauses = Counter::default();
    registry.register(
        "analytics_pauses",
        "Times analytics-ingest handed its events back and paused because Firehose kept failing",
        analytics_pauses.clone(),
    );
    let recommendations_responses = Family::<OutcomeLabels, Counter>::default();
    registry.register(
        "recommendations_responses",
        "recommendations answers by outcome (full, degraded, empty, unavailable, shed)",
        recommendations_responses.clone(),
    );
    let recommendations_degraded = Family::<DependencyLabels, Counter>::default();
    registry.register(
        "recommendations_degraded",
        "recommendations answers missing a source, by the failed dependency (channel, feed, social, trending)",
        recommendations_degraded.clone(),
    );
    let recommendations_trending_refresh = Family::<ResultLabels, Counter>::default();
    registry.register(
        "recommendations_trending_refresh",
        "Background reads of this Region's trending item, by result (ok, absent, error)",
        recommendations_trending_refresh.clone(),
    );
    let recommendations_dropped = Family::<ReasonLabels, Counter>::default();
    registry.register(
        "recommendations_candidates_dropped",
        "Candidates dropped after catalog's check, by reason (not_returned, not_public, channel_cap)",
        recommendations_dropped.clone(),
    );
    let recommendations_trending_last_read = Gauge::default();
    registry.register_with_unit(
        "recommendations_trending_last_read_timestamp",
        "When this pod last read the trending table without an error, in Unix time",
        Unit::Seconds,
        recommendations_trending_last_read.clone(),
    );
    let recommendations_trending_computed_at = Gauge::default();
    registry.register_with_unit(
        "recommendations_trending_computed_at_timestamp",
        "When the trending result this pod holds was computed, in Unix time",
        Unit::Seconds,
        recommendations_trending_computed_at.clone(),
    );

    Metrics {
        registry,
        http,
        client,
        cache,
        messages,
        events_published,
        events_consumed,
        analytics_records,
        analytics_flush,
        analytics_held_age,
        analytics_pauses,
        recommendations_responses,
        recommendations_degraded,
        recommendations_trending_refresh,
        recommendations_dropped,
        recommendations_trending_last_read,
        recommendations_trending_computed_at,
    }
});

/// The method label: standard methods as-is, anything else as `_OTHER`.
fn method_label(method: &Method) -> &'static str {
    match *method {
        Method::GET => "GET",
        Method::HEAD => "HEAD",
        Method::POST => "POST",
        Method::PUT => "PUT",
        Method::DELETE => "DELETE",
        Method::CONNECT => "CONNECT",
        Method::OPTIONS => "OPTIONS",
        Method::TRACE => "TRACE",
        Method::PATCH => "PATCH",
        _ => "_OTHER",
    }
}

/// Record one finished HTTP request. `route` is the matched route template, if any.
pub fn record_http(method: &Method, route: Option<&str>, status: StatusCode, elapsed: Duration) {
    METRICS
        .http
        .get_or_create(&HttpLabels {
            http_request_method: method_label(method).to_string(),
            http_route: route.unwrap_or(UNMATCHED_ROUTE).to_string(),
            http_response_status_code: status.as_u16(),
        })
        .observe(elapsed.as_secs_f64());
}

/// Record one finished call to another service. `status` is `None` when no response came back, in
/// which case `error_type` names why (`timeout`, `connect`, `other`).
pub fn record_client(
    server: &'static str,
    method: &Method,
    status: Option<StatusCode>,
    error_type: Option<&'static str>,
    elapsed: Duration,
) {
    METRICS
        .client
        .get_or_create(&ClientLabels {
            server_address: server.to_string(),
            http_request_method: method_label(method).to_string(),
            http_response_status_code: status.map_or(0, |s| s.as_u16()),
            error_type: error_type.unwrap_or_default().to_string(),
        })
        .observe(elapsed.as_secs_f64());
}

/// Count one cache operation (`get`, `set`, `del`) by its result (`hit`, `miss`, `ok`, `error`).
pub fn record_cache(operation: &'static str, result: &'static str) {
    METRICS
        .cache
        .get_or_create(&CacheLabels {
            operation: operation.to_string(),
            result: result.to_string(),
        })
        .inc();
}

/// Record one processed queue message. `queue` is the logical queue name (not its URL);
/// `error_type` is `None` on success, otherwise a short fixed class such as `"processing"`.
pub fn record_message(queue: &'static str, error_type: Option<&'static str>, elapsed: Duration) {
    METRICS
        .messages
        .get_or_create(&MessageLabels {
            messaging_destination_name: queue.to_string(),
            error_type: error_type.unwrap_or_default().to_string(),
        })
        .observe(elapsed.as_secs_f64());
}

/// Count one event's publish outcome: `confirmed`, or why it was lost (see `shared::events`).
pub fn record_event_published(event_type: &str, outcome: &'static str) {
    METRICS
        .events_published
        .get_or_create(&PublishedLabels {
            event_type: event_type.to_string(),
            outcome: outcome.to_string(),
        })
        .inc();
}

/// Count one delivery's outcome on `queue`: `processed`, `retried` or `malformed`.
pub fn record_event_consumed(queue: &str, outcome: &'static str) {
    METRICS
        .events_consumed
        .get_or_create(&ConsumedLabels {
            queue: queue.to_string(),
            outcome: outcome.to_string(),
        })
        .inc();
}

/// Count `n` analytics-ingest records with `outcome`: `delivered` (Firehose accepted it),
/// `failed` (a put attempt failed; it is retried), `malformed` (dead-lettered) or `requeued`
/// (handed back to the queue unconfirmed).
pub fn record_analytics(outcome: &'static str, n: u64) {
    METRICS
        .analytics_records
        .get_or_create(&OutcomeLabels {
            outcome: outcome.to_string(),
        })
        .inc_by(n);
}

/// Record how long one batch took to be accepted.
pub fn record_analytics_flush(elapsed: Duration) {
    METRICS.analytics_flush.observe(elapsed.as_secs_f64());
}

/// Record when the oldest event still held unacknowledged arrived (`None` when nothing is held). A
/// time rather than an age, so the age keeps growing between updates while a batch is stuck.
pub fn set_analytics_oldest_held_since(since: Option<std::time::SystemTime>) {
    let secs = since
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_secs() as i64);
    METRICS.analytics_held_age.set(secs);
}

/// Count one pause (events handed back after Firehose failed for too long).
pub fn record_analytics_pause() {
    METRICS.analytics_pauses.inc();
}

/// Count one recommendations answer by `outcome`: `full`, `degraded`, `empty`, `unavailable` or
/// `shed`.
pub fn record_recommendations_response(outcome: &'static str) {
    METRICS
        .recommendations_responses
        .get_or_create(&OutcomeLabels {
            outcome: outcome.to_string(),
        })
        .inc();
}

/// Count one answer missing `dependency` (`channel`, `feed`, `social` or `trending`).
pub fn record_recommendations_degraded(dependency: &'static str) {
    METRICS
        .recommendations_degraded
        .get_or_create(&DependencyLabels {
            dependency: dependency.to_string(),
        })
        .inc();
}

/// Count one trending read by `result`: `ok`, `absent` or `error`.
pub fn record_recommendations_trending_refresh(result: &'static str) {
    METRICS
        .recommendations_trending_refresh
        .get_or_create(&ResultLabels {
            result: result.to_string(),
        })
        .inc();
}

/// Count one candidate dropped after catalog's check, by `reason`.
pub fn record_recommendations_dropped(reason: &'static str) {
    METRICS
        .recommendations_dropped
        .get_or_create(&ReasonLabels {
            reason: reason.to_string(),
        })
        .inc();
}

fn unix_secs(t: std::time::SystemTime) -> i64 {
    t.duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

/// Record when the trending table was last read without an error.
pub fn set_recommendations_trending_last_read(at: std::time::SystemTime) {
    METRICS
        .recommendations_trending_last_read
        .set(unix_secs(at));
}

/// Record when the trending result held was computed.
pub fn set_recommendations_trending_computed_at(at: std::time::SystemTime) {
    METRICS
        .recommendations_trending_computed_at
        .set(unix_secs(at));
}

/// The registry in the OpenMetrics text format.
pub fn render() -> String {
    let mut out = String::new();
    // Writing to a String can't fail.
    encode(&mut out, &METRICS.registry).expect("encoding metrics into a String");
    out
}

async fn metrics_handler() -> impl IntoResponse {
    (
        StatusCode::OK,
        [(
            header::CONTENT_TYPE,
            "application/openmetrics-text; version=1.0.0; charset=utf-8",
        )],
        render(),
    )
}

/// The metrics listener's router: `GET /metrics` only.
pub fn router() -> Router {
    Router::new().route("/metrics", get(metrics_handler))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_methods_collapse_to_other() {
        assert_eq!(method_label(&Method::GET), "GET");
        assert_eq!(
            method_label(&Method::from_bytes(b"PROPFIND").unwrap()),
            "_OTHER"
        );
    }

    #[test]
    fn unmatched_requests_share_one_route_label() {
        record_http(
            &Method::GET,
            None,
            StatusCode::NOT_FOUND,
            Duration::from_millis(3),
        );
        let text = render();
        assert!(text.contains(r#"http_route="unmatched""#), "{text}");
        assert!(
            text.contains(r#"http_response_status_code="404""#),
            "{text}"
        );
    }

    #[test]
    fn requests_are_recorded_by_route_template() {
        record_http(
            &Method::POST,
            Some("/videos/{id}/like"),
            StatusCode::CREATED,
            Duration::from_millis(40),
        );
        let text = render();
        assert!(
            text.contains("# TYPE http_server_request_duration_seconds histogram"),
            "{text}"
        );
        assert!(text.contains(r#"http_route="/videos/{id}/like""#), "{text}");
        assert!(text.contains(r#"le="0.05""#), "{text}");
    }

    #[test]
    fn client_calls_without_a_response_record_status_zero() {
        record_client(
            "identity",
            &Method::POST,
            None,
            Some("timeout"),
            Duration::from_millis(300),
        );
        let text = render();
        assert!(
            text.contains("# TYPE http_client_request_duration_seconds histogram"),
            "{text}"
        );
        assert!(
            text.contains(r#"server_address="identity",http_request_method="POST",http_response_status_code="0",error_type="timeout""#),
            "{text}"
        );
    }

    #[test]
    fn cache_operations_are_counted_by_result() {
        record_cache("get", "hit");
        let text = render();
        assert!(
            text.contains(r#"cache_requests_total{operation="get",result="hit"}"#),
            "{text}"
        );
    }

    #[test]
    fn messages_record_their_error_class() {
        record_message("test-queue", Some("processing"), Duration::from_millis(7));
        let text = render();
        assert!(
            text.contains(r#"messaging_destination_name="test-queue",error_type="processing""#),
            "{text}"
        );
    }
}
