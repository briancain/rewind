//! The service against stand-in catalog and social servers. The trending test needs DynamoDB Local
//! on :8000; the others need nothing.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::{
    body::Body,
    extract::{Query, State},
    http::{HeaderMap, Request, StatusCode},
    response::{IntoResponse, Response},
    routing::get,
    Json, Router,
};
use recommendations::service::{Recommender, CATALOG_UNAVAILABLE, MISS_DEADLINE};
use recommendations::trending::{Refresh, Trending};
use recommendations::upstream::Upstreams;
use serde_json::{json, Value};
use tower::ServiceExt;

const HANG: u8 = 1;
const GARBAGE: u8 = 2;
const FAIL: u8 = 3;

#[derive(Clone, Default)]
struct Stub {
    videos: Arc<Mutex<Vec<Value>>>,
    ids_mode: Arc<AtomicU8>,
    feed_mode: Arc<AtomicU8>,
    stats_mode: Arc<AtomicU8>,
    saw_authorization: Arc<AtomicBool>,
}

impl Stub {
    fn add(&self, id: &str, channel: &str, status: &str, visibility: &str) {
        let mut videos = self.videos.lock().unwrap();
        let n = videos.len();
        videos.push(json!({
            "video_id": id, "channel_id": channel, "title": format!("title {id}"),
            "description": "", "genre": "x", "tags": [], "status": status, "visibility": visibility,
            "thumbnail_url": null, "manifest_url": null, "duration_seconds": 12.0,
            "created_at": format!("2026-12-01T00:00:{n:02}Z"),
            "updated_at": "2026-12-01T00:00:00Z",
        }));
    }

    fn set(&self, id: &str, visibility: &str) {
        for v in self.videos.lock().unwrap().iter_mut() {
            if v["video_id"] == id {
                v["visibility"] = json!(visibility);
            }
        }
    }

    fn note(&self, headers: &HeaderMap) {
        if headers.contains_key("authorization") {
            self.saw_authorization.store(true, Ordering::SeqCst);
        }
    }
}

async fn misbehave(mode: u8) -> Option<Response> {
    match mode {
        HANG => {
            tokio::time::sleep(Duration::from_secs(10)).await;
            Some(StatusCode::OK.into_response())
        }
        GARBAGE => Some((StatusCode::OK, "not json").into_response()),
        FAIL => Some(StatusCode::SERVICE_UNAVAILABLE.into_response()),
        _ => None,
    }
}

fn is_public(v: &Value) -> bool {
    v["status"] == "published" && v["visibility"] == "public"
}

async fn list_videos(
    State(stub): State<Stub>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    stub.note(&headers);
    if let Some(ids) = q.get("ids") {
        if let Some(r) = misbehave(stub.ids_mode.load(Ordering::SeqCst)).await {
            return r;
        }
        let ids: Vec<&str> = ids.split(',').collect();
        let videos: Vec<Value> = stub
            .videos
            .lock()
            .unwrap()
            .iter()
            .filter(|v| ids.contains(&v["video_id"].as_str().unwrap()) && is_public(v))
            .cloned()
            .collect();
        return Json(json!({ "videos": videos })).into_response();
    }
    let channel = q.get("channel_id").cloned().unwrap_or_default();
    let videos: Vec<Value> = stub
        .videos
        .lock()
        .unwrap()
        .iter()
        .filter(|v| v["channel_id"] == channel.as_str() && v["visibility"] == "public")
        .cloned()
        .collect();
    Json(json!({ "videos": videos })).into_response()
}

async fn feed(State(stub): State<Stub>, headers: HeaderMap) -> Response {
    stub.note(&headers);
    if let Some(r) = misbehave(stub.feed_mode.load(Ordering::SeqCst)).await {
        return r;
    }
    let mut videos: Vec<Value> = stub
        .videos
        .lock()
        .unwrap()
        .iter()
        .filter(|v| is_public(v))
        .cloned()
        .collect();
    videos.reverse();
    Json(json!({ "videos": videos, "degraded": false })).into_response()
}

async fn stats(
    State(stub): State<Stub>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    stub.note(&headers);
    if let Some(r) = misbehave(stub.stats_mode.load(Ordering::SeqCst)).await {
        return r;
    }
    let stats: Vec<Value> = q
        .get("ids")
        .map(String::as_str)
        .unwrap_or_default()
        .split(',')
        .map(
            |id| json!({"video_id": id, "likes": 0, "dislikes": 0, "views": 7, "comment_count": 0}),
        )
        .collect();
    Json(json!({ "stats": stats })).into_response()
}

async fn serve(stub: Stub) -> String {
    let app = Router::new()
        .route("/videos", get(list_videos))
        .route("/videos/feed", get(feed))
        .route("/stats", get(stats))
        .with_state(stub);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}")
}

/// A catalog with an anchor `a` on channel `mine` (6 more public there, one private), other
/// channels' public videos `p0..p9`, and trending listing private, unlisted, draft, failed and
/// deleted ids among public ones.
async fn world() -> (Router, Stub, Arc<Trending>) {
    let stub = Stub::default();
    stub.add("a", "mine", "published", "public");
    for i in 0..6 {
        stub.add(&format!("m{i}"), "mine", "published", "public");
    }
    stub.add("m-private", "mine", "published", "private");
    for i in 0..10 {
        stub.add(&format!("p{i}"), &format!("ch{i}"), "published", "public");
    }
    stub.add("priv", "x", "published", "private");
    stub.add("unl", "x", "published", "unlisted");
    stub.add("draft", "x", "draft", "public");
    stub.add("failed", "x", "failed", "public");
    stub.add("deleted", "x", "deleted", "public");
    let trending = Arc::new(Trending::default());
    trending.apply(
        Refresh::Ok,
        [
            "priv", "p0", "unl", "draft", "p1", "failed", "deleted", "gone",
        ]
        .map(String::from)
        .to_vec(),
        Instant::now(),
    );
    let base = serve(stub.clone()).await;
    let rec = Recommender::new(
        Upstreams::new(&base, &base, Duration::from_millis(300)),
        trending.clone(),
    );
    (recommendations::router(Arc::new(rec)), stub, trending)
}

async fn call(app: &Router, query: &str) -> (StatusCode, Vec<u8>) {
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/recommendations?{query}"))
                .header("authorization", "Bearer someone")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let status = resp.status();
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, body.to_vec())
}

async fn rail(app: &Router, query: &str) -> Value {
    let (status, body) = call(app, query).await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    serde_json::from_slice(&body).unwrap()
}

fn ids(rail: &Value) -> Vec<String> {
    rail["videos"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v["video_id"].as_str().unwrap().to_string())
        .collect()
}

const NEVER: [&str; 7] = [
    "a",
    "priv",
    "unl",
    "draft",
    "failed",
    "deleted",
    "m-private",
];

#[tokio::test]
async fn answers_only_public_videos_and_never_the_anchor() {
    let (app, stub, _) = world().await;
    let r = rail(&app, "video_id=a&limit=20").await;
    assert_eq!(r["degraded"], false);
    let got = ids(&r);
    assert!(!got.is_empty());
    for never in NEVER {
        assert!(!got.contains(&never.to_string()), "{never} in {got:?}");
    }
    let mut unique = got.clone();
    unique.sort();
    unique.dedup();
    assert_eq!(unique.len(), got.len(), "no repeats");
    let mine = r["videos"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|v| v["channel_id"] == "mine")
        .count();
    assert!(mine <= 4, "{mine} from the anchor's channel");
    assert!(got.contains(&"p0".to_string()) && got.contains(&"p1".to_string()));
    let videos = r["videos"].as_array().unwrap();
    assert!(videos.iter().any(|v| v["reason"] == "channel"));
    assert!(videos.iter().any(|v| v["reason"] == "trending"));
    assert!(videos.iter().all(|v| v["views"] == 7));
    assert!(
        !stub.saw_authorization.load(Ordering::SeqCst),
        "the caller's token was forwarded"
    );
}

#[tokio::test]
async fn limit_is_honored() {
    let (app, _, _) = world().await;
    assert_eq!(ids(&rail(&app, "video_id=a&limit=3").await).len(), 3);
    assert_eq!(ids(&rail(&app, "video_id=a").await).len(), 12);
}

#[tokio::test]
async fn a_private_anchor_answers_like_a_missing_one() {
    let (app, _, _) = world().await;
    let missing = rail(&app, "video_id=nope&limit=20").await;
    for anchor in ["priv", "unl", "draft", "m-private"] {
        let r = rail(&app, &format!("video_id={anchor}&limit=20")).await;
        assert_eq!(r, missing, "anchor {anchor}");
    }
    assert!(missing["videos"]
        .as_array()
        .unwrap()
        .iter()
        .all(|v| v["reason"] != "channel"));
}

#[tokio::test]
async fn an_anchor_made_private_after_caching_answers_like_a_missing_one() {
    let (app, stub, _) = world().await;
    let before = rail(&app, "video_id=a&limit=20").await;
    assert!(ids(&before).iter().any(|id| id.starts_with('m')));
    stub.set("a", "private");
    let after = rail(&app, "video_id=a&limit=20").await;
    let missing = rail(&app, "video_id=nope&limit=20").await;
    assert_eq!(after, missing);
}

#[tokio::test]
async fn a_candidate_made_private_after_caching_is_dropped() {
    let (app, stub, _) = world().await;
    assert!(ids(&rail(&app, "video_id=a&limit=20").await).contains(&"p0".to_string()));
    stub.set("p0", "private");
    assert!(!ids(&rail(&app, "video_id=a&limit=20").await).contains(&"p0".to_string()));
}

#[tokio::test]
async fn catalog_failures_give_503_with_the_fixed_body_within_the_deadline() {
    for mode in [HANG, GARBAGE, FAIL] {
        let (app, stub, _) = world().await;
        stub.ids_mode.store(mode, Ordering::SeqCst);
        let started = Instant::now();
        let (status, body) = call(&app, "video_id=a").await;
        assert!(
            started.elapsed() < MISS_DEADLINE + Duration::from_millis(20),
            "mode {mode}: took {:?}",
            started.elapsed()
        );
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "mode {mode}");
        assert_eq!(body, CATALOG_UNAVAILABLE.as_bytes(), "mode {mode}");
    }
}

#[tokio::test]
async fn soft_sources_failing_degrade_the_answer() {
    let (app, stub, _) = world().await;
    stub.stats_mode.store(HANG, Ordering::SeqCst);
    let started = Instant::now();
    let r = rail(&app, "video_id=a").await;
    assert!(started.elapsed() < MISS_DEADLINE + Duration::from_millis(20));
    assert_eq!(r["degraded"], true);
    assert!(r["videos"][0].get("views").is_none());

    let (app, stub, _) = world().await;
    stub.feed_mode.store(FAIL, Ordering::SeqCst);
    let r = rail(&app, "video_id=a").await;
    assert_eq!(r["degraded"], true);
    assert!(!ids(&r).is_empty(), "channel and trending still answer");
}

#[tokio::test]
async fn trending_failing_since_start_degrades_but_an_absent_item_does_not() {
    let (app, _, trending) = world().await;
    trending.apply(Refresh::Absent, vec![], Instant::now());
    assert_eq!(rail(&app, "video_id=a").await["degraded"], false);

    let stub = Stub::default();
    stub.add("a", "mine", "published", "public");
    let base = serve(stub).await;
    let fresh = Arc::new(Trending::default());
    fresh.apply(Refresh::Error, vec![], Instant::now());
    let app = recommendations::router(Arc::new(Recommender::new(
        Upstreams::new(&base, &base, Duration::from_millis(300)),
        fresh,
    )));
    let r = rail(&app, "video_id=a").await;
    assert_eq!(r["degraded"], true);
    assert_eq!(r["videos"], json!([]));
}

#[tokio::test]
async fn bad_queries_are_400_with_fixed_bodies() {
    let (app, _, _) = world().await;
    for (q, body) in [
        ("", "invalid video_id"),
        ("video_id=", "invalid video_id"),
        ("video_id=a,b", "invalid video_id"),
        ("video_id=a&limit=0", "invalid limit"),
        ("video_id=a&limit=21", "invalid limit"),
    ] {
        let (status, got) = call(&app, q).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{q}");
        assert_eq!(got, body.as_bytes(), "{q}");
    }
}

#[tokio::test]
async fn trending_item_with_non_public_ids_returns_none_of_them() {
    std::env::set_var("DYNAMODB_ENDPOINT", "http://localhost:8000");
    std::env::set_var("AWS_ACCESS_KEY_ID", "test");
    std::env::set_var("AWS_SECRET_ACCESS_KEY", "test");
    std::env::set_var("AWS_DEFAULT_REGION", "us-west-2");
    std::env::set_var("TABLE_PREFIX", "test_");
    let config = shared::config::ServiceConfig::from_env("recommendations");
    let db = shared::dynamo::create_client(&config).await;
    let table = shared::tables::table("trending");
    let _ = db
        .create_table()
        .table_name(&table)
        .key_schema(
            aws_sdk_dynamodb::types::KeySchemaElement::builder()
                .attribute_name("region")
                .key_type(aws_sdk_dynamodb::types::KeyType::Hash)
                .build()
                .unwrap(),
        )
        .attribute_definitions(
            aws_sdk_dynamodb::types::AttributeDefinition::builder()
                .attribute_name("region")
                .attribute_type(aws_sdk_dynamodb::types::ScalarAttributeType::S)
                .build()
                .unwrap(),
        )
        .billing_mode(aws_sdk_dynamodb::types::BillingMode::PayPerRequest)
        .send()
        .await;
    use aws_sdk_dynamodb::types::AttributeValue as A;
    let entry = |id: &str| {
        A::M(HashMap::from([
            ("video_id".to_string(), A::S(id.into())),
            ("views".to_string(), A::N("9".into())),
            ("score".to_string(), A::N("1.0".into())),
        ]))
    };
    let region = format!("test-{}", std::process::id());
    db.put_item()
        .table_name(&table)
        .item("region", A::S(region.clone()))
        .item("as_of", A::S("2026-12-22".into()))
        .item("computed_at", A::S("2026-12-22T01:30:00Z".into()))
        .item(
            "videos",
            A::L(
                ["priv", "unl", "deleted", "draft", "p3"]
                    .map(entry)
                    .to_vec(),
            ),
        )
        .send()
        .await
        .unwrap();

    let (_, stub, _) = world().await;
    let base = serve(stub).await;
    let trending = Arc::new(Trending::default());
    assert_eq!(trending.refresh(&db, &table, &region).await, Refresh::Ok);
    assert_eq!(*trending.ids(), ["priv", "unl", "deleted", "draft", "p3"]);
    let app = recommendations::router(Arc::new(Recommender::new(
        Upstreams::new(&base, &base, Duration::from_millis(300)),
        trending.clone(),
    )));
    let r = rail(&app, "video_id=nope&limit=20").await;
    let got = ids(&r);
    // `a` is an ordinary public video here, not the anchor.
    for never in &NEVER[1..] {
        assert!(!got.contains(&never.to_string()), "{never} in {got:?}");
    }
    assert!(got.contains(&"p3".to_string()));
    assert_eq!(
        trending.refresh(&db, &table, "no-such-region").await,
        Refresh::Absent
    );
}

#[tokio::test]
async fn sheds_past_the_in_flight_limit_and_health_still_answers() {
    let (app, stub, _) = world().await;
    stub.ids_mode.store(HANG, Ordering::SeqCst);
    let calls: Vec<_> = (0..recommendations::MAX_IN_FLIGHT + 8)
        .map(|_| {
            let app = app.clone();
            tokio::spawn(async move { call(&app, "video_id=a").await })
        })
        .collect();
    tokio::time::sleep(Duration::from_millis(50)).await;
    let health = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/health")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(health.status(), StatusCode::OK);
    let mut shed = 0;
    for c in calls {
        let (status, body) = c.await.unwrap();
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        if body == b"overloaded" {
            shed += 1;
        }
    }
    assert!(shed >= 8, "{shed} shed");
}
