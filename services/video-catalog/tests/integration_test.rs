use axum::{
    body::Body,
    http::{Request, StatusCode},
    routing::{delete, get, patch, post, put},
    Router,
};
use serde_json::{json, Value};
use std::future::Future;
use tower::ServiceExt;
use video_catalog::{handlers, state::AppState};

async fn poll_until<F, Fut, T>(timeout: std::time::Duration, mut f: F) -> Option<T>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Option<T>>,
{
    let start = std::time::Instant::now();
    loop {
        if let Some(result) = f().await {
            return Some(result);
        }
        if start.elapsed() > timeout {
            return None;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
}

async fn setup() -> (Router, String) {
    setup_with_social(None).await
}

/// `social`: the stats service to call; `None` starts a stand-in that reports 5 views per video.
async fn setup_with_social(social: Option<String>) -> (Router, String) {
    std::env::set_var("DYNAMODB_ENDPOINT", "http://localhost:8000");
    std::env::set_var("AWS_ACCESS_KEY_ID", "test");
    std::env::set_var("AWS_SECRET_ACCESS_KEY", "test");
    std::env::set_var("AWS_DEFAULT_REGION", "us-west-2");
    std::env::set_var("TABLE_PREFIX", "test_");

    let config = shared::config::ServiceConfig::from_env("video-catalog");
    let db = shared::dynamo::create_client(&config).await;

    // Delete videos table if it exists (ensures GSIs are created fresh)
    let _ = db.delete_table().table_name("test_videos").send().await;
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;

    // Create videos table
    let _ = db
        .create_table()
        .table_name("test_videos")
        .key_schema(
            aws_sdk_dynamodb::types::KeySchemaElement::builder()
                .attribute_name("video_id")
                .key_type(aws_sdk_dynamodb::types::KeyType::Hash)
                .build()
                .unwrap(),
        )
        .attribute_definitions(
            aws_sdk_dynamodb::types::AttributeDefinition::builder()
                .attribute_name("video_id")
                .attribute_type(aws_sdk_dynamodb::types::ScalarAttributeType::S)
                .build()
                .unwrap(),
        )
        .attribute_definitions(
            aws_sdk_dynamodb::types::AttributeDefinition::builder()
                .attribute_name("channel_id")
                .attribute_type(aws_sdk_dynamodb::types::ScalarAttributeType::S)
                .build()
                .unwrap(),
        )
        .attribute_definitions(
            aws_sdk_dynamodb::types::AttributeDefinition::builder()
                .attribute_name("status")
                .attribute_type(aws_sdk_dynamodb::types::ScalarAttributeType::S)
                .build()
                .unwrap(),
        )
        .global_secondary_indexes(
            aws_sdk_dynamodb::types::GlobalSecondaryIndex::builder()
                .index_name("channel-index")
                .key_schema(
                    aws_sdk_dynamodb::types::KeySchemaElement::builder()
                        .attribute_name("channel_id")
                        .key_type(aws_sdk_dynamodb::types::KeyType::Hash)
                        .build()
                        .unwrap(),
                )
                .projection(
                    aws_sdk_dynamodb::types::Projection::builder()
                        .projection_type(aws_sdk_dynamodb::types::ProjectionType::All)
                        .build(),
                )
                .provisioned_throughput(
                    aws_sdk_dynamodb::types::ProvisionedThroughput::builder()
                        .read_capacity_units(5)
                        .write_capacity_units(5)
                        .build()
                        .unwrap(),
                )
                .build()
                .unwrap(),
        )
        .global_secondary_indexes(
            aws_sdk_dynamodb::types::GlobalSecondaryIndex::builder()
                .index_name("status-index")
                .key_schema(
                    aws_sdk_dynamodb::types::KeySchemaElement::builder()
                        .attribute_name("status")
                        .key_type(aws_sdk_dynamodb::types::KeyType::Hash)
                        .build()
                        .unwrap(),
                )
                .projection(
                    aws_sdk_dynamodb::types::Projection::builder()
                        .projection_type(aws_sdk_dynamodb::types::ProjectionType::All)
                        .build(),
                )
                .provisioned_throughput(
                    aws_sdk_dynamodb::types::ProvisionedThroughput::builder()
                        .read_capacity_units(5)
                        .write_capacity_units(5)
                        .build()
                        .unwrap(),
                )
                .build()
                .unwrap(),
        )
        .provisioned_throughput(
            aws_sdk_dynamodb::types::ProvisionedThroughput::builder()
                .read_capacity_units(5)
                .write_capacity_units(5)
                .build()
                .unwrap(),
        )
        .send()
        .await;

    // Wait for table and GSIs to become active
    loop {
        let desc = db
            .describe_table()
            .table_name("test_videos")
            .send()
            .await
            .unwrap();
        let table = desc.table().unwrap();
        let table_active =
            table.table_status() == Some(&aws_sdk_dynamodb::types::TableStatus::Active);
        let gsis_active = table
            .global_secondary_indexes()
            .iter()
            .all(|gsi| gsi.index_status() == Some(&aws_sdk_dynamodb::types::IndexStatus::Active));
        if table_active && gsis_active {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }

    // Create sessions table (for auth)
    let _ = db
        .create_table()
        .table_name("test_sessions")
        .key_schema(
            aws_sdk_dynamodb::types::KeySchemaElement::builder()
                .attribute_name("session_token")
                .key_type(aws_sdk_dynamodb::types::KeyType::Hash)
                .build()
                .unwrap(),
        )
        .attribute_definitions(
            aws_sdk_dynamodb::types::AttributeDefinition::builder()
                .attribute_name("session_token")
                .attribute_type(aws_sdk_dynamodb::types::ScalarAttributeType::S)
                .build()
                .unwrap(),
        )
        .provisioned_throughput(
            aws_sdk_dynamodb::types::ProvisionedThroughput::builder()
                .read_capacity_units(5)
                .write_capacity_units(5)
                .build()
                .unwrap(),
        )
        .send()
        .await;

    // Create a fake session for testing
    let user_id = format!("user-{}", uuid::Uuid::new_v4());
    let token = format!("tok-{}", uuid::Uuid::new_v4());
    let mut session = std::collections::HashMap::new();
    session.insert(
        "session_token".to_string(),
        aws_sdk_dynamodb::types::AttributeValue::S(token.clone()),
    );
    session.insert(
        "ttl".to_string(),
        aws_sdk_dynamodb::types::AttributeValue::N(session_expiry()),
    );
    session.insert(
        "user_id".to_string(),
        aws_sdk_dynamodb::types::AttributeValue::S(user_id.clone()),
    );
    shared::dynamo::put_item(&db, &shared::tables::table("sessions"), session)
        .await
        .unwrap();

    let identity_url = identity::spawn_for_tests(db.clone()).await;
    let social_url = match social {
        Some(url) => url,
        None => fake_social().await,
    };
    let state = AppState {
        feed: std::sync::Arc::new(video_catalog::feed::FeedService::new(
            &identity_url,
            Some(&social_url),
            shared::cache::Cache::disabled(),
            std::time::Duration::from_secs(2),
        )),
        auth: shared::auth::AuthClient::new(&identity_url, None, std::time::Duration::from_secs(2)),
        db,
        events: shared::events::Publisher::disabled(),
    };
    let app = Router::new()
        .route("/videos", post(handlers::create_video))
        .route("/videos", get(handlers::list_videos))
        .route("/videos/feed", get(handlers::feed))
        .route("/videos/surf", get(handlers::surf))
        .route("/videos/{id}", get(handlers::get_video))
        .route("/videos/{id}", put(handlers::update_video))
        .route("/videos/{id}", delete(handlers::delete_video))
        .route("/videos/{id}/status", patch(handlers::update_status))
        .with_state(state);

    (app, token)
}

async fn body_json(resp: axum::http::Response<Body>) -> Value {
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

#[tokio::test]
async fn full_crud_flow() {
    let (app, token) = setup().await;

    // Create video
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/videos")
                .header("content-type", "application/json")
                .header("authorization", format!("Bearer {}", token))
                .body(Body::from(
                    json!({
                        "title": "My Video",
                        "description": "A test video",
                        "genre": "tech",
                        "tags": ["rust", "tutorial"]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::CREATED);
    let body = body_json(resp).await;
    let video_id = body["video_id"].as_str().unwrap().to_string();
    assert_eq!(body["title"], "My Video");
    assert_eq!(body["status"], "draft");

    // Get video
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/videos/{}", video_id))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_json(resp).await;
    assert_eq!(body["title"], "My Video");

    // Update video
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri(format!("/videos/{}", video_id))
                .header("content-type", "application/json")
                .header("authorization", format!("Bearer {}", token))
                .body(Body::from(json!({"title": "Updated Title"}).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);

    // Publish (once transcode has written its output)
    give_output(&video_id).await;
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PATCH")
                .uri(format!("/videos/{}/status", video_id))
                .header("content-type", "application/json")
                .header("authorization", format!("Bearer {}", token))
                .body(Body::from(json!({"status": "published"}).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);

    // Feed should contain the video (poll until GSI propagates)
    let feed_videos = poll_until(std::time::Duration::from_secs(5), || {
        let app = app.clone();
        let video_id = video_id.clone();
        async move {
            let resp = app
                .oneshot(
                    Request::builder()
                        .uri("/videos/feed")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            if resp.status() != StatusCode::OK {
                return None;
            }
            let body = body_json(resp).await;
            let videos = body["videos"].as_array()?.clone();
            if videos.iter().any(|v| v["video_id"] == video_id) {
                Some(videos)
            } else {
                None
            }
        }
    })
    .await
    .expect("feed should contain the published video within timeout");
    let ours = feed_videos
        .iter()
        .find(|v| v["video_id"] == video_id)
        .unwrap();
    assert_eq!(ours["views"], 5, "views come from social");
}

#[tokio::test]
async fn owner_enforcement() {
    let (app, _token) = setup().await;

    // Create a different user's session
    std::env::set_var("DYNAMODB_ENDPOINT", "http://localhost:8000");
    let config = shared::config::ServiceConfig::from_env("video-catalog");
    let db = shared::dynamo::create_client(&config).await;

    let other_token = format!("tok-other-{}", uuid::Uuid::new_v4());
    let mut session = std::collections::HashMap::new();
    session.insert(
        "session_token".to_string(),
        aws_sdk_dynamodb::types::AttributeValue::S(other_token.clone()),
    );
    session.insert(
        "ttl".to_string(),
        aws_sdk_dynamodb::types::AttributeValue::N(session_expiry()),
    );
    session.insert(
        "user_id".to_string(),
        aws_sdk_dynamodb::types::AttributeValue::S("other-user".to_string()),
    );
    shared::dynamo::put_item(&db, &shared::tables::table("sessions"), session)
        .await
        .unwrap();

    // Create video as first user
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/videos")
                .header("content-type", "application/json")
                .header("authorization", format!("Bearer {}", _token))
                .body(Body::from(
                    json!({"title": "Owner Test", "description": "x", "genre": "x", "tags": []})
                        .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let body = body_json(resp).await;
    let video_id = body["video_id"].as_str().unwrap().to_string();

    // Try to update as other user — should fail
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri(format!("/videos/{}", video_id))
                .header("content-type", "application/json")
                .header("authorization", format!("Bearer {}", other_token))
                .body(Body::from(json!({"title": "Hacked"}).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn surf_returns_deterministic_results() {
    let (app, token) = setup().await;

    // Create and publish 3 videos
    for i in 0..3 {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/videos")
                    .header("content-type", "application/json")
                    .header("authorization", format!("Bearer {}", token))
                    .body(Body::from(
                        json!({"title": format!("Surf {}", i), "description": "x", "genre": "x", "tags": []}).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        let body = body_json(resp).await;
        let vid = body["video_id"].as_str().unwrap().to_string();
        give_output(&vid).await;

        app.clone()
            .oneshot(
                Request::builder()
                    .method("PATCH")
                    .uri(format!("/videos/{}/status", vid))
                    .header("content-type", "application/json")
                    .header("authorization", format!("Bearer {}", token))
                    .body(Body::from(json!({"status": "published"}).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
    }

    // Poll until surf returns a result (GSI propagation)
    poll_until(std::time::Duration::from_secs(5), || {
        let app = app.clone();
        async move {
            let resp = app
                .oneshot(
                    Request::builder()
                        .uri("/videos/surf?seed=42&offset=0")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            if resp.status() == StatusCode::OK {
                Some(())
            } else {
                None
            }
        }
    })
    .await
    .expect("surf should return a video within timeout");

    // Same seed + offset should return same video
    let resp1 = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/videos/surf?seed=42&offset=0")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let body1 = body_json(resp1).await;

    let resp2 = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/videos/surf?seed=42&offset=0")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let body2 = body_json(resp2).await;

    assert_eq!(body1["video_id"], body2["video_id"]);
}

#[tokio::test]
async fn unauthenticated_create_fails() {
    let (app, _) = setup().await;

    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/videos")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({"title": "No Auth", "description": "x", "genre": "x", "tags": []})
                        .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn delete_video_owner_only() {
    let (app, token) = setup().await;

    // Create a video
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/videos")
                .header("content-type", "application/json")
                .header("authorization", format!("Bearer {}", token))
                .body(Body::from(
                    serde_json::json!({"title":"to delete","description":"x","genre":"test","tags":[]}).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    let body = body_json(resp).await;
    let video_id = body["video_id"].as_str().unwrap().to_string();

    // Unauthenticated delete fails
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri(format!("/videos/{}", video_id))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

    // Owner delete succeeds
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri(format!("/videos/{}", video_id))
                .header("authorization", format!("Bearer {}", token))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);

    // Verify it's gone
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/videos/{}", video_id))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn unlisted_is_listed_only_to_the_owner() {
    let (app, token) = setup().await;

    // Create a video as the owner, then read back its channel_id (the owner's user id).
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/videos")
                .header("content-type", "application/json")
                .header("authorization", format!("Bearer {}", token))
                .body(Body::from(
                    json!({"title": "Unlisted Listing", "description": "x", "genre": "x", "tags": []})
                        .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let body = body_json(resp).await;
    let video_id = body["video_id"].as_str().unwrap().to_string();
    let owner_id = body["channel_id"].as_str().unwrap().to_string();

    // Make it unlisted.
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri(format!("/videos/{}", video_id))
                .header("content-type", "application/json")
                .header("authorization", format!("Bearer {}", token))
                .body(Body::from(json!({"visibility": "unlisted"}).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(resp.status().is_success());

    let list_contains = |resp_body: &Value, id: &str| -> bool {
        resp_body["videos"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v["video_id"].as_str() == Some(id))
    };

    // Anonymous request to the channel listing must NOT see the unlisted video.
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/videos?channel_id={}", owner_id))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let anon = body_json(resp).await;
    assert!(
        !list_contains(&anon, &video_id),
        "unlisted video leaked to an anonymous channel listing"
    );

    // The owner must still see it (that's how they find it again).
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/videos?channel_id={}", owner_id))
                .header("authorization", format!("Bearer {}", token))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let owner_view = body_json(resp).await;
    assert!(
        list_contains(&owner_view, &video_id),
        "owner cannot see their own unlisted video"
    );

    // A different signed-in user must NOT see it.
    std::env::set_var("DYNAMODB_ENDPOINT", "http://localhost:8000");
    let config = shared::config::ServiceConfig::from_env("video-catalog");
    let db = shared::dynamo::create_client(&config).await;
    let other_token = format!("tok-other-{}", uuid::Uuid::new_v4());
    let mut session = std::collections::HashMap::new();
    session.insert(
        "session_token".to_string(),
        aws_sdk_dynamodb::types::AttributeValue::S(other_token.clone()),
    );
    session.insert(
        "ttl".to_string(),
        aws_sdk_dynamodb::types::AttributeValue::N(session_expiry()),
    );
    session.insert(
        "user_id".to_string(),
        aws_sdk_dynamodb::types::AttributeValue::S(format!("other-{}", uuid::Uuid::new_v4())),
    );
    shared::dynamo::put_item(&db, &shared::tables::table("sessions"), session)
        .await
        .unwrap();

    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/videos?channel_id={}", owner_id))
                .header("authorization", format!("Bearer {}", other_token))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let other_view = body_json(resp).await;
    assert!(
        !list_contains(&other_view, &video_id),
        "unlisted video leaked to another signed-in user"
    );

    // Direct fetch by id still works — that is what "link-only" means.
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/videos/{}", video_id))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
}

#[tokio::test]
async fn create_video_rejects_empty_title() {
    let (app, token) = setup().await;
    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/videos")
                .header("content-type", "application/json")
                .header("authorization", format!("Bearer {}", token))
                .body(Body::from(
                    json!({
                        "title": "   ",
                        "description": "desc",
                        "genre": "test",
                        "tags": []
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
}

/// A session expiry an hour from now, as the sessions table stores it (unix seconds).
fn session_expiry() -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    (now + 3600).to_string()
}

/// A stand-in for social's `GET /stats?ids=`: every video has 5 views.
async fn fake_social() -> String {
    async fn stats(
        axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String, String>>,
    ) -> axum::Json<Value> {
        let stats: Vec<Value> = q
            .get("ids")
            .map(String::as_str)
            .unwrap_or_default()
            .split(',')
            .map(|id| json!({"video_id": id, "likes": 0, "dislikes": 0, "views": 5, "comment_count": 0}))
            .collect();
        axum::Json(json!({ "stats": stats }))
    }
    let app = Router::new().route("/stats", get(stats));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}")
}

/// Create a video as the session's user and publish it. Returns its id.
async fn publish_video(app: &Router, token: &str) -> String {
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/videos")
                .header("content-type", "application/json")
                .header("authorization", format!("Bearer {token}"))
                .body(Body::from(
                    json!({"title": "Feed", "description": "", "genre": "tech"}).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    let video_id = body_json(resp).await["video_id"]
        .as_str()
        .unwrap()
        .to_string();
    give_output(&video_id).await;
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PATCH")
                .uri(format!("/videos/{video_id}/status"))
                .header("content-type", "application/json")
                .header("authorization", format!("Bearer {token}"))
                .body(Body::from(json!({"status": "published"}).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);
    video_id
}

#[tokio::test]
async fn feed_is_served_degraded_when_social_is_down() {
    let (app, token) = setup_with_social(Some("http://127.0.0.1:1".to_string())).await;
    let video_id = publish_video(&app, &token).await;
    let feed = poll_until(std::time::Duration::from_secs(5), || {
        let app = app.clone();
        let video_id = video_id.clone();
        async move {
            let resp = app
                .oneshot(
                    Request::builder()
                        .uri("/videos/feed")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                resp.status(),
                StatusCode::OK,
                "a down dependency must not fail the feed"
            );
            let body = body_json(resp).await;
            body["videos"]
                .as_array()?
                .iter()
                .any(|v| v["video_id"] == video_id)
                .then_some(body)
        }
    })
    .await
    .expect("feed should contain the published video");
    assert_eq!(feed["degraded"], true);
    let ours = feed["videos"]
        .as_array()
        .unwrap()
        .iter()
        .find(|v| v["video_id"] == video_id)
        .unwrap();
    assert!(ours.get("views").is_none());
}

#[tokio::test]
async fn authenticated_calls_fail_with_503_when_identity_is_down() {
    let config = shared::config::ServiceConfig::from_env("video-catalog");
    let db = shared::dynamo::create_client(&config).await;
    let state = AppState {
        feed: std::sync::Arc::new(video_catalog::feed::FeedService::new(
            "http://127.0.0.1:1",
            None,
            shared::cache::Cache::disabled(),
            std::time::Duration::from_millis(200),
        )),
        auth: shared::auth::AuthClient::new(
            "http://127.0.0.1:1",
            None,
            std::time::Duration::from_millis(200),
        ),
        db,
        events: shared::events::Publisher::disabled(),
    };
    let app = Router::new()
        .route("/videos", post(handlers::create_video))
        .with_state(state);
    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/videos")
                .header("content-type", "application/json")
                .header("authorization", "Bearer any")
                .body(Body::from(
                    json!({"title": "x", "description": "", "genre": "tech"}).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
}

/// Seed a session for a fresh user. Returns the bearer token.
async fn seed_other_session() -> String {
    let config = shared::config::ServiceConfig::from_env("video-catalog");
    let db = shared::dynamo::create_client(&config).await;
    let token = format!("tok-other-{}", uuid::Uuid::new_v4());
    let mut session = std::collections::HashMap::new();
    session.insert(
        "session_token".to_string(),
        aws_sdk_dynamodb::types::AttributeValue::S(token.clone()),
    );
    session.insert(
        "ttl".to_string(),
        aws_sdk_dynamodb::types::AttributeValue::N(session_expiry()),
    );
    session.insert(
        "user_id".to_string(),
        aws_sdk_dynamodb::types::AttributeValue::S(format!("other-{}", uuid::Uuid::new_v4())),
    );
    shared::dynamo::put_item(&db, &shared::tables::table("sessions"), session)
        .await
        .unwrap();
    token
}

async fn set_visibility(app: &Router, token: &str, video_id: &str, visibility: &str) {
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri(format!("/videos/{video_id}"))
                .header("content-type", "application/json")
                .header("authorization", format!("Bearer {token}"))
                .body(Body::from(json!({ "visibility": visibility }).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);
}

/// The status and raw body (error bodies are plain text, not JSON).
async fn get_by_id(app: &Router, video_id: &str, token: Option<&str>) -> (StatusCode, Vec<u8>) {
    let mut req = Request::builder().uri(format!("/videos/{video_id}"));
    if let Some(token) = token {
        req = req.header("authorization", format!("Bearer {token}"));
    }
    let resp = app
        .clone()
        .oneshot(req.body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = resp.status();
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, body.to_vec())
}

#[tokio::test]
async fn private_video_by_id_is_owner_only() {
    let (app, token) = setup().await;
    let other = seed_other_session().await;
    let video_id = publish_video(&app, &token).await;
    let (_, missing) = get_by_id(&app, &uuid::Uuid::new_v4().to_string(), None).await;

    set_visibility(&app, &token, &video_id, "private").await;
    let (status, body) = get_by_id(&app, &video_id, Some(&token)).await;
    assert_eq!(status, StatusCode::OK, "owner reads their private video");
    let body: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(body["visibility"], "private");

    for (who, caller) in [("anonymous", None), ("another user", Some(other.as_str()))] {
        let (status, body) = get_by_id(&app, &video_id, caller).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{who} must not see it");
        assert_eq!(body, missing, "{who} gets the same body as a missing video");
    }
    let (status, _) = get_by_id(&app, &video_id, Some("not-a-session")).await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "an invalid token is anonymous"
    );

    set_visibility(&app, &token, &video_id, "unlisted").await;
    let (status, _) = get_by_id(&app, &video_id, None).await;
    assert_eq!(status, StatusCode::OK, "unlisted stays readable by link");

    set_visibility(&app, &token, &video_id, "public").await;
    let (status, _) = get_by_id(&app, &video_id, Some(&other)).await;
    assert_eq!(status, StatusCode::OK);

    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri(format!("/videos/{video_id}"))
                .header("authorization", format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(resp.status().is_success());
    let (status, _) = get_by_id(&app, &video_id, Some(&token)).await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "deleted is gone even for the owner"
    );
}

/// A stand-in identity that counts introspection calls and always fails them.
async fn counting_broken_identity() -> (String, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
    let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = calls.clone();
    let app = Router::new().fallback(move || {
        let counter = counter.clone();
        async move {
            counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            StatusCode::SERVICE_UNAVAILABLE
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{addr}"), calls)
}

#[tokio::test]
async fn get_by_id_asks_identity_only_for_private_and_survives_it_being_down() {
    let (app, token) = setup().await;
    let public_id = publish_video(&app, &token).await;
    let private_id = publish_video(&app, &token).await;
    set_visibility(&app, &token, &private_id, "private").await;

    let (identity_url, calls) = counting_broken_identity().await;
    let config = shared::config::ServiceConfig::from_env("video-catalog");
    let db = shared::dynamo::create_client(&config).await;
    let state = AppState {
        feed: std::sync::Arc::new(video_catalog::feed::FeedService::new(
            &identity_url,
            None,
            shared::cache::Cache::disabled(),
            std::time::Duration::from_millis(200),
        )),
        auth: shared::auth::AuthClient::new(
            &identity_url,
            None,
            std::time::Duration::from_millis(200),
        ),
        db,
        events: shared::events::Publisher::disabled(),
    };
    let down = Router::new()
        .route("/videos/{id}", get(handlers::get_video))
        .with_state(state);

    let (status, _) = get_by_id(&down, &public_id, Some(&token)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        calls.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "a public video never asks identity"
    );

    let (status, _) = get_by_id(&down, &private_id, Some(&token)).await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "identity down: the owner is served as anonymous, not a 5xx"
    );
    assert!(calls.load(std::sync::atomic::Ordering::SeqCst) >= 1);
}

/// What transcode writes when a video finishes: its manifest.
async fn give_output(id: &str) {
    use aws_sdk_dynamodb::types::AttributeValue as A;
    let config = shared::config::ServiceConfig::from_env("video-catalog");
    let db = shared::dynamo::create_client(&config).await;
    db.update_item()
        .table_name(shared::tables::table("videos"))
        .key("video_id", A::S(id.to_string()))
        .update_expression("SET manifest_url = :m")
        .expression_attribute_values(
            ":m",
            A::S(format!("https://cdn.example.com/hls/{id}/master.m3u8")),
        )
        .send()
        .await
        .unwrap();
}

/// Set a video's status directly, as transcode or delete would.
async fn set_status(id: &str, status: &str) {
    use aws_sdk_dynamodb::types::AttributeValue as A;
    let config = shared::config::ServiceConfig::from_env("video-catalog");
    let db = shared::dynamo::create_client(&config).await;
    db.update_item()
        .table_name(shared::tables::table("videos"))
        .key("video_id", A::S(id.to_string()))
        .update_expression("SET #s = :s")
        .expression_attribute_names("#s", "status")
        .expression_attribute_values(":s", A::S(status.to_string()))
        .send()
        .await
        .unwrap();
}

#[tokio::test]
async fn owner_status_changes_need_playable_output_and_an_owner_settable_status() {
    let (app, token) = setup().await;
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/videos")
                .header("content-type", "application/json")
                .header("authorization", format!("Bearer {}", token))
                .body(Body::from(
                    json!({"title": "Guard", "description": "x", "genre": "x", "tags": []})
                        .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let vid = body_json(resp).await["video_id"]
        .as_str()
        .unwrap()
        .to_string();

    let patch = |status: &'static str| {
        let app = app.clone();
        let token = token.clone();
        let vid = vid.clone();
        async move {
            app.oneshot(
                Request::builder()
                    .method("PATCH")
                    .uri(format!("/videos/{vid}/status"))
                    .header("content-type", "application/json")
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::from(json!({ "status": status }).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap()
            .status()
        }
    };

    assert_eq!(
        patch("published").await,
        StatusCode::CONFLICT,
        "draft, no output"
    );

    give_output(&vid).await;
    assert_eq!(
        patch("published").await,
        StatusCode::NO_CONTENT,
        "draft with output"
    );
    assert_eq!(patch("draft").await, StatusCode::NO_CONTENT, "unpublish");
    assert_eq!(
        patch("published").await,
        StatusCode::NO_CONTENT,
        "republish"
    );

    set_status(&vid, "processing").await;
    assert_eq!(patch("published").await, StatusCode::CONFLICT, "processing");
    assert_eq!(
        patch("draft").await,
        StatusCode::CONFLICT,
        "processing to draft"
    );

    set_status(&vid, "deleted").await;
    assert_eq!(patch("published").await, StatusCode::NOT_FOUND, "deleted");
}

/// Put a raw videos item, so the predicate sees exactly the attributes under test.
async fn put_raw_video(id: &str, status: Option<&str>, visibility: Option<&str>) {
    use aws_sdk_dynamodb::types::AttributeValue as A;
    let config = shared::config::ServiceConfig::from_env("video-catalog");
    let db = shared::dynamo::create_client(&config).await;
    let mut item = std::collections::HashMap::from([
        ("video_id".to_string(), A::S(id.to_string())),
        ("channel_id".to_string(), A::S("raw-channel".to_string())),
        ("title".to_string(), A::S(format!("raw {id}"))),
        (
            "created_at".to_string(),
            A::S("2026-12-01T00:00:00Z".to_string()),
        ),
    ]);
    if let Some(s) = status {
        item.insert("status".to_string(), A::S(s.to_string()));
    }
    if let Some(v) = visibility {
        item.insert("visibility".to_string(), A::S(v.to_string()));
    }
    shared::dynamo::put_item(&db, &shared::tables::table("videos"), item)
        .await
        .unwrap();
}

async fn batch(app: &Router, ids: &str, token: Option<&str>) -> (StatusCode, Value) {
    let mut req = Request::builder().uri(format!("/videos?ids={ids}"));
    if let Some(token) = token {
        req = req.header("authorization", format!("Bearer {token}"));
    }
    let resp = app
        .clone()
        .oneshot(req.body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

fn batch_ids(body: &Value) -> Vec<String> {
    body["videos"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v["video_id"].as_str().unwrap().to_string())
        .collect()
}

#[tokio::test]
async fn batch_by_ids_returns_only_published_public_in_request_order() {
    let (app, token) = setup().await;
    let statuses = [
        None,
        Some("published"),
        Some("draft"),
        Some("processing"),
        Some("failed"),
        Some("deleted"),
        Some("Published"),
    ];
    let visibilities = [
        None,
        Some("public"),
        Some("private"),
        Some("unlisted"),
        Some("PUBLIC"),
    ];
    let mut expected = Vec::new();
    let mut all = Vec::new();
    for (i, s) in statuses.iter().enumerate() {
        for (j, v) in visibilities.iter().enumerate() {
            let id = format!("raw-{i}-{j}-{}", uuid::Uuid::new_v4());
            put_raw_video(&id, *s, *v).await;
            if *s == Some("published") && *v == Some("public") {
                expected.push(id.clone());
            }
            all.push(id);
        }
    }
    all.reverse();
    expected.reverse();
    all.push("missing-id".to_string());
    let (status, body) = batch(&app, &all.join(","), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(batch_ids(&body), expected);
    let card = &body["videos"][0];
    assert_eq!(card["status"], "published");
    assert_eq!(card["visibility"], "public");
    for field in [
        "channel_id",
        "title",
        "thumbnail_url",
        "duration_seconds",
        "created_at",
    ] {
        assert!(card.get(field).is_some(), "{field}");
    }
    for field in ["description", "manifest_url", "tags"] {
        assert!(card.get(field).is_none(), "{field} leaked");
    }

    let (_, owner_view) = batch(&app, &all.join(","), Some(&token)).await;
    assert_eq!(owner_view, body, "the caller changes nothing");
}

#[tokio::test]
async fn batch_by_ids_drops_a_video_made_private_at_once() {
    let (app, token) = setup().await;
    let video_id = publish_video(&app, &token).await;
    let (_, body) = batch(&app, &video_id, None).await;
    assert_eq!(batch_ids(&body), std::slice::from_ref(&video_id));
    set_visibility(&app, &token, &video_id, "private").await;
    let (_, body) = batch(&app, &video_id, None).await;
    assert!(batch_ids(&body).is_empty());
    let (_, body) = batch(&app, &video_id, Some(&token)).await;
    assert!(batch_ids(&body).is_empty(), "not even for the owner");
}

#[tokio::test]
async fn batch_by_ids_rejects_bad_requests() {
    let (app, _) = setup().await;
    let too_many: Vec<String> = (0..=100).map(|i| format!("x{i}")).collect();
    let (status, _) = batch(&app, &too_many.join(","), None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _) = batch(&app, "a&channel_id=b", None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, body) = batch(&app, "", None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(batch_ids(&body).is_empty());
}
