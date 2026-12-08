use axum::{
    body::Body,
    http::{Request, StatusCode},
    routing::{get, post},
    Router,
};
use serde_json::{json, Value};
use tower::ServiceExt;
use upload::{handlers, state::AppState};

async fn setup() -> (Router, String) {
    std::env::set_var("DYNAMODB_ENDPOINT", "http://localhost:8000");
    std::env::set_var("AWS_ACCESS_KEY_ID", "test");
    std::env::set_var("AWS_SECRET_ACCESS_KEY", "test");
    std::env::set_var("AWS_DEFAULT_REGION", "us-west-2");
    std::env::set_var("TABLE_PREFIX", "test_");

    let s3_endpoint = std::env::var("S3_ENDPOINT").unwrap_or("http://localhost:4566".to_string());
    let sqs_endpoint = std::env::var("SQS_ENDPOINT").unwrap_or("http://localhost:4566".to_string());

    let config = shared::config::ServiceConfig::from_env("upload");
    let db = shared::dynamo::create_client(&config).await;

    let aws_config = aws_config::defaults(aws_config::BehaviorVersion::latest())
        .load()
        .await;

    let s3_config = aws_sdk_s3::config::Builder::from(&aws_config)
        .endpoint_url(&s3_endpoint)
        .force_path_style(true)
        .build();
    let s3 = aws_sdk_s3::Client::from_conf(s3_config);

    let sqs_config = aws_sdk_sqs::config::Builder::from(&aws_config)
        .endpoint_url(&sqs_endpoint)
        .build();
    let sqs = aws_sdk_sqs::Client::from_conf(sqs_config);

    let bucket = "rewind-raw-test".to_string();
    let queue_name = format!("transcode-jobs-{}", uuid::Uuid::new_v4());

    // Create S3 bucket
    let bucket_result = s3
        .create_bucket()
        .bucket(&bucket)
        .create_bucket_configuration(
            aws_sdk_s3::types::CreateBucketConfiguration::builder()
                .location_constraint(aws_sdk_s3::types::BucketLocationConstraint::UsWest2)
                .build(),
        )
        .send()
        .await;
    if let Err(e) = &bucket_result {
        let msg = format!("{:?}", e);
        if !msg.contains("BucketAlreadyOwnedByYou") && !msg.contains("BucketAlreadyExists") {
            panic!("Failed to create bucket: {}", msg);
        }
    }

    // Create SQS queue
    let queue_resp = sqs
        .create_queue()
        .queue_name(&queue_name)
        .send()
        .await
        .unwrap();
    let queue_url = queue_resp.queue_url().unwrap().to_string();

    // Create sessions table + fake session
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
        aws_sdk_dynamodb::types::AttributeValue::S("test-user".to_string()),
    );
    shared::dynamo::put_item(&db, &shared::tables::table("sessions"), session)
        .await
        .unwrap();

    // Videos table, for the ownership lookup. Hash key only; suites that need its GSIs recreate it.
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
        .provisioned_throughput(
            aws_sdk_dynamodb::types::ProvisionedThroughput::builder()
                .read_capacity_units(5)
                .write_capacity_units(5)
                .build()
                .unwrap(),
        )
        .send()
        .await;

    let state = AppState {
        auth: shared::auth::AuthClient::new(
            &identity::spawn_for_tests(db.clone()).await,
            None,
            std::time::Duration::from_secs(2),
        ),
        db,
        s3,
        sqs,
        bucket,
        queue_url,
    };

    let app = Router::new()
        .route("/health", get(shared::health::health_check))
        .route("/uploads/initiate", post(handlers::initiate))
        .route("/uploads/complete", post(handlers::complete))
        .with_state(state);

    (app, token)
}

/// The user the default `setup` session belongs to.
const OWNER: &str = "test-user";

async fn test_db() -> aws_sdk_dynamodb::Client {
    let config = shared::config::ServiceConfig::from_env("upload");
    shared::dynamo::create_client(&config).await
}

/// Write a `videos` row owned by `owner` with the given status and return its id.
async fn seed_video(owner: &str, status: &str) -> String {
    use aws_sdk_dynamodb::types::AttributeValue;
    let video_id = format!("vid-{}", uuid::Uuid::new_v4());
    let mut item = std::collections::HashMap::new();
    item.insert("video_id".to_string(), AttributeValue::S(video_id.clone()));
    item.insert("channel_id".to_string(), AttributeValue::S(owner.into()));
    item.insert("status".to_string(), AttributeValue::S(status.into()));
    shared::dynamo::put_item(&test_db().await, &shared::tables::table("videos"), item)
        .await
        .unwrap();
    video_id
}

/// Create a session for `user_id` and return its bearer token.
async fn session_for(user_id: &str) -> String {
    use aws_sdk_dynamodb::types::AttributeValue;
    let token = format!("tok-{}", uuid::Uuid::new_v4());
    let mut item = std::collections::HashMap::new();
    item.insert(
        "session_token".to_string(),
        AttributeValue::S(token.clone()),
    );
    item.insert(
        "ttl".to_string(),
        aws_sdk_dynamodb::types::AttributeValue::N(session_expiry()),
    );
    item.insert("user_id".to_string(), AttributeValue::S(user_id.into()));
    shared::dynamo::put_item(&test_db().await, &shared::tables::table("sessions"), item)
        .await
        .unwrap();
    token
}

fn json_post(uri: &str, token: &str, body: Value) -> Request<Body> {
    Request::builder()
        .method("POST")
        .uri(uri)
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {}", token))
        .body(Body::from(body.to_string()))
        .unwrap()
}

fn initiate_body(video_id: &str) -> Value {
    json!({
        "video_id": video_id,
        "filename": "video.mp4",
        "content_type": "video/mp4",
        "part_count": 1
    })
}

async fn body_json(resp: axum::http::Response<Body>) -> Value {
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

#[tokio::test]
async fn initiate_returns_presigned_urls() {
    let (app, token) = setup().await;
    let video_id = seed_video(OWNER, "draft").await;

    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/uploads/initiate")
                .header("content-type", "application/json")
                .header("authorization", format!("Bearer {}", token))
                .body(Body::from(
                    json!({
                        "video_id": video_id,
                        "filename": "test.mp4",
                        "content_type": "video/mp4",
                        "part_count": 3
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_json(resp).await;
    assert!(!body["upload_id"].as_str().unwrap().is_empty());
    let urls = body["presigned_urls"].as_array().unwrap();
    assert_eq!(urls.len(), 3);
    // Each URL should be a valid presigned URL
    for url in urls {
        assert!(url.as_str().unwrap().contains("X-Amz-Signature"));
    }
}

#[tokio::test]
async fn initiate_requires_auth() {
    let (app, _) = setup().await;

    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/uploads/initiate")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "video_id": "vid-123",
                        "filename": "test.mp4",
                        "content_type": "video/mp4",
                        "part_count": 1
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn full_upload_flow() {
    let (app, token) = setup().await;
    let video_id = seed_video(OWNER, "draft").await;

    // 1. Initiate
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/uploads/initiate")
                .header("content-type", "application/json")
                .header("authorization", format!("Bearer {}", token))
                .body(Body::from(
                    json!({
                        "video_id": video_id,
                        "filename": "video.mp4",
                        "content_type": "video/mp4",
                        "part_count": 1
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_json(resp).await;
    let upload_id = body["upload_id"].as_str().unwrap().to_string();
    let s3_key = body["s3_key"].as_str().unwrap().to_string();
    let presigned_url = body["presigned_urls"][0].as_str().unwrap();

    // 2. Upload a part using the presigned URL
    let client = reqwest::Client::new();
    let upload_resp = client
        .put(presigned_url)
        .body(b"fake video content".to_vec())
        .send()
        .await
        .unwrap();

    assert!(upload_resp.status().is_success());

    // 3. Complete (server assembles parts from S3 ListParts — no client etags)
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/uploads/complete")
                .header("content-type", "application/json")
                .header("authorization", format!("Bearer {}", token))
                .body(Body::from(
                    json!({
                        "video_id": video_id,
                        "upload_id": upload_id,
                        "s3_key": s3_key,
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_json(resp).await;
    assert!(body["s3_key"].as_str().unwrap().contains(&video_id));
}

/// Multi-part upload: the server must assemble both parts via ListParts (client sends no parts).
#[tokio::test]
async fn multipart_upload_assembles_via_list_parts() {
    let (app, token) = setup().await;
    let video_id = seed_video(OWNER, "draft").await;

    // Two 5 MB parts (S3 requires every part except the last to be >= 5 MB).
    let part_size = 5 * 1024 * 1024;
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/uploads/initiate")
                .header("content-type", "application/json")
                .header("authorization", format!("Bearer {}", token))
                .body(Body::from(
                    json!({
                        "video_id": video_id,
                        "filename": "video.mp4",
                        "content_type": "video/mp4",
                        "part_count": 2
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_json(resp).await;
    let upload_id = body["upload_id"].as_str().unwrap().to_string();
    let s3_key = body["s3_key"].as_str().unwrap().to_string();
    let urls = body["presigned_urls"].as_array().unwrap();
    assert_eq!(urls.len(), 2);

    let client = reqwest::Client::new();
    for (i, url) in urls.iter().enumerate() {
        let byte = b'a' + i as u8;
        let part = client
            .put(url.as_str().unwrap())
            .body(vec![byte; part_size])
            .send()
            .await
            .unwrap();
        assert!(part.status().is_success());
    }

    // Complete with only the identifiers — no parts array.
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/uploads/complete")
                .header("content-type", "application/json")
                .header("authorization", format!("Bearer {}", token))
                .body(Body::from(
                    json!({
                        "video_id": video_id,
                        "upload_id": upload_id,
                        "s3_key": s3_key,
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
}

#[tokio::test]
async fn initiate_rejects_empty_video_id() {
    let (app, token) = setup().await;
    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/uploads/initiate")
                .header("content-type", "application/json")
                .header("authorization", format!("Bearer {}", token))
                .body(Body::from(
                    json!({
                        "video_id": "",
                        "filename": "test.mp4",
                        "content_type": "video/mp4",
                        "part_count": 1
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn initiate_rejects_zero_parts() {
    let (app, token) = setup().await;
    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/uploads/initiate")
                .header("content-type", "application/json")
                .header("authorization", format!("Bearer {}", token))
                .body(Body::from(
                    json!({
                        "video_id": "vid-1",
                        "filename": "test.mp4",
                        "content_type": "video/mp4",
                        "part_count": 0
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn initiate_rejects_non_video_content_type() {
    let (app, token) = setup().await;
    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/uploads/initiate")
                .header("content-type", "application/json")
                .header("authorization", format!("Bearer {}", token))
                .body(Body::from(
                    json!({
                        "video_id": "vid-1",
                        "filename": "test.exe",
                        "content_type": "application/octet-stream",
                        "part_count": 1
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn complete_rejects_upload_with_no_parts() {
    let (app, token) = setup().await;
    let video_id = seed_video(OWNER, "draft").await;

    // Initiate but upload no parts, then complete — ListParts is empty, so it must 400.
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/uploads/initiate")
                .header("content-type", "application/json")
                .header("authorization", format!("Bearer {}", token))
                .body(Body::from(
                    json!({
                        "video_id": video_id,
                        "filename": "video.mp4",
                        "content_type": "video/mp4",
                        "part_count": 1
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_json(resp).await;
    let upload_id = body["upload_id"].as_str().unwrap().to_string();
    let s3_key = body["s3_key"].as_str().unwrap().to_string();

    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/uploads/complete")
                .header("content-type", "application/json")
                .header("authorization", format!("Bearer {}", token))
                .body(Body::from(
                    json!({
                        "video_id": video_id,
                        "upload_id": upload_id,
                        "s3_key": s3_key,
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
}

/// A stale/invalid upload_id makes S3 return `NoSuchUpload`. `AppError::from_aws` must classify
/// that as a client error (400), not a spurious 500 (the bug that stranded a draft in the live
/// demo — the S3 code was swallowed into AppError::internal -> 500).
#[tokio::test]
async fn complete_with_invalid_upload_id_returns_400_not_500() {
    let (app, token) = setup().await;
    let video_id = seed_video(OWNER, "draft").await;

    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/uploads/complete")
                .header("content-type", "application/json")
                .header("authorization", format!("Bearer {}", token))
                .body(Body::from(
                    json!({
                        "video_id": video_id,
                        "upload_id": "this-upload-id-does-not-exist",
                        "s3_key": format!("raw/{}/video.mp4", video_id),
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
}

// --- Ownership: only the video's owner may upload into it ---

#[tokio::test]
async fn initiate_by_non_owner_is_forbidden() {
    let (app, _) = setup().await;
    let video_id = seed_video(OWNER, "draft").await;
    let intruder = session_for("someone-else").await;

    let resp = app
        .oneshot(json_post(
            "/uploads/initiate",
            &intruder,
            initiate_body(&video_id),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn initiate_for_unknown_video_is_not_found() {
    let (app, token) = setup().await;
    let video_id = format!("vid-{}", uuid::Uuid::new_v4());

    let resp = app
        .oneshot(json_post(
            "/uploads/initiate",
            &token,
            initiate_body(&video_id),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn initiate_for_deleted_video_is_not_found() {
    let (app, token) = setup().await;
    let video_id = seed_video(OWNER, "deleted").await;

    let resp = app
        .oneshot(json_post(
            "/uploads/initiate",
            &token,
            initiate_body(&video_id),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn complete_by_non_owner_is_forbidden() {
    let (app, token) = setup().await;
    let video_id = seed_video(OWNER, "draft").await;

    // The owner starts an upload and sends a part...
    let resp = app
        .clone()
        .oneshot(json_post(
            "/uploads/initiate",
            &token,
            initiate_body(&video_id),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_json(resp).await;
    let part = reqwest::Client::new()
        .put(body["presigned_urls"][0].as_str().unwrap())
        .body(b"fake video content".to_vec())
        .send()
        .await
        .unwrap();
    assert!(part.status().is_success());

    // ...and someone else tries to complete it.
    let intruder = session_for("someone-else").await;
    let resp = app
        .oneshot(json_post(
            "/uploads/complete",
            &intruder,
            json!({
                "video_id": video_id,
                "upload_id": body["upload_id"],
                "s3_key": body["s3_key"],
            }),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn complete_with_another_videos_key_is_rejected() {
    let (app, token) = setup().await;
    let mine = seed_video(OWNER, "draft").await;
    let theirs = seed_video("someone-else", "draft").await;

    let resp = app
        .oneshot(json_post(
            "/uploads/complete",
            &token,
            json!({
                "video_id": mine,
                "upload_id": "any-upload-id",
                "s3_key": format!("raw/{}/video.mp4", theirs),
            }),
        ))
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
