//! The trending item's conditional write against DynamoDB Local: a newer day replaces the item, a
//! same-day rerun replaces it, an older day is refused. Needs DynamoDB Local on :8000 (the stack
//! `cargo test --all` uses).

use analytics_ingest::trending::{item, write, Entry};
use aws_sdk_dynamodb::types::{
    AttributeDefinition, AttributeValue, BillingMode, KeySchemaElement, KeyType,
    ScalarAttributeType,
};
use chrono::{TimeZone, Utc};

const TABLE: &str = "test_trending";

async fn client() -> aws_sdk_dynamodb::Client {
    std::env::set_var("DYNAMODB_ENDPOINT", "http://localhost:8000");
    std::env::set_var("AWS_ACCESS_KEY_ID", "test");
    std::env::set_var("AWS_SECRET_ACCESS_KEY", "test");
    std::env::set_var("AWS_DEFAULT_REGION", "us-west-2");
    let config = shared::config::ServiceConfig::from_env("trending");
    let db = shared::dynamo::create_client(&config).await;
    let _ = db
        .create_table()
        .table_name(TABLE)
        .billing_mode(BillingMode::PayPerRequest)
        .attribute_definitions(
            AttributeDefinition::builder()
                .attribute_name("region")
                .attribute_type(ScalarAttributeType::S)
                .build()
                .unwrap(),
        )
        .key_schema(
            KeySchemaElement::builder()
                .attribute_name("region")
                .key_type(KeyType::Hash)
                .build()
                .unwrap(),
        )
        .send()
        .await;
    db
}

fn entries(video: &str) -> Vec<Entry> {
    vec![Entry {
        video_id: video.to_string(),
        views: 7,
        score: 3.0,
    }]
}

async fn stored(db: &aws_sdk_dynamodb::Client, region: &str) -> (String, String) {
    let out = db
        .get_item()
        .table_name(TABLE)
        .key("region", AttributeValue::S(region.to_string()))
        .send()
        .await
        .unwrap();
    let i = out.item().unwrap();
    let as_of = i["as_of"].as_s().unwrap().clone();
    let AttributeValue::L(videos) = &i["videos"] else {
        panic!("videos isn't a list")
    };
    let AttributeValue::M(first) = &videos[0] else {
        panic!("video isn't a map")
    };
    (as_of, first["video_id"].as_s().unwrap().clone())
}

#[tokio::test]
async fn newer_and_same_day_results_replace_older_ones_dont() {
    let db = client().await;
    let region = format!("test-{}", uuid::Uuid::new_v4());
    let day = |d| Utc.with_ymd_and_hms(2026, 12, d, 1, 30, 0).unwrap();

    assert!(write(&db, TABLE, item(&region, day(10), &entries("a")))
        .await
        .unwrap());
    assert_eq!(
        stored(&db, &region).await,
        ("2026-12-10".into(), "a".into())
    );

    // A rerun the same day replaces the item.
    assert!(write(&db, TABLE, item(&region, day(10), &entries("b")))
        .await
        .unwrap());
    assert_eq!(
        stored(&db, &region).await,
        ("2026-12-10".into(), "b".into())
    );

    // An older run (a delayed retry) is refused and leaves the item.
    assert!(!write(&db, TABLE, item(&region, day(9), &entries("old")))
        .await
        .unwrap());
    assert_eq!(
        stored(&db, &region).await,
        ("2026-12-10".into(), "b".into())
    );

    // The next day replaces it.
    assert!(write(&db, TABLE, item(&region, day(11), &entries("c")))
        .await
        .unwrap());
    assert_eq!(
        stored(&db, &region).await,
        ("2026-12-11".into(), "c".into())
    );
}
