//! Environment and helpers for the integration test suites (feature `test-support`).
//!
//! The suites run against whatever AWS-compatible endpoints the environment names. With nothing
//! set they use DynamoDB Local on :8000 and LocalStack on :4566, as `cargo test` always has. With
//! the endpoints, `AWS_SHARED_CREDENTIALS_FILE` and `SSL_CERT_FILE` set (scripts/test-emulator.sh,
//! CI) they run against AWS Emulator, which serves HTTPS with its own certificate, signs with
//! per-run keys and, like DynamoDB, creates and deletes tables asynchronously.

use aws_sdk_dynamodb::operation::create_table::builders::CreateTableFluentBuilder;
use aws_sdk_dynamodb::types::{IndexStatus, TableStatus};
use aws_sdk_dynamodb::Client;
use std::time::{Duration, Instant};

const DEFAULT_DYNAMODB_ENDPOINT: &str = "http://localhost:8000";
const DEFAULT_LOCALSTACK_ENDPOINT: &str = "http://localhost:4566";

/// How long a table may take to become ACTIVE or to go away before a test gives up.
const TABLE_WAIT: Duration = Duration::from_secs(60);
const TABLE_POLL: Duration = Duration::from_millis(100);

fn is_unset(var: &str) -> bool {
    std::env::var(var)
        .map(|v| v.trim().is_empty())
        .unwrap_or(true)
}

fn default_var(var: &str, value: &str) {
    if is_unset(var) {
        std::env::set_var(var, value);
    }
}

/// Set the environment the services read, before a suite builds its state.
///
/// Always forces the test table prefix, SES off and the Region, so a suite never touches real
/// tables or sends mail. Endpoints keep any value already set and otherwise default to the local
/// containers. Fake static keys are set unless a shared credentials file is named: environment
/// keys take precedence over the file, and the emulator only accepts the keys it wrote there.
pub fn init() {
    std::env::set_var("TABLE_PREFIX", "test_");
    std::env::set_var("DISABLE_SES", "1");
    std::env::set_var("AWS_DEFAULT_REGION", "us-west-2");
    default_var("DYNAMODB_ENDPOINT", DEFAULT_DYNAMODB_ENDPOINT);
    default_var("S3_ENDPOINT", DEFAULT_LOCALSTACK_ENDPOINT);
    default_var("SQS_ENDPOINT", DEFAULT_LOCALSTACK_ENDPOINT);
    if is_unset("AWS_SHARED_CREDENTIALS_FILE") {
        std::env::set_var("AWS_ACCESS_KEY_ID", "test");
        std::env::set_var("AWS_SECRET_ACCESS_KEY", "test");
    }
}

/// The DynamoDB endpoint the suites use (after [`init`]).
pub fn dynamodb_endpoint() -> String {
    init();
    std::env::var("DYNAMODB_ENDPOINT").expect("init sets DYNAMODB_ENDPOINT")
}

/// The S3 endpoint the suites use (after [`init`]).
pub fn s3_endpoint() -> String {
    init();
    std::env::var("S3_ENDPOINT").expect("init sets S3_ENDPOINT")
}

/// The SQS endpoint the suites use (after [`init`]).
pub fn sqs_endpoint() -> String {
    init();
    std::env::var("SQS_ENDPOINT").expect("init sets SQS_ENDPOINT")
}

/// A DynamoDB client built the way the services build theirs, from the test environment.
pub async fn dynamo_client() -> Client {
    init();
    let config = crate::config::ServiceConfig::from_env("test");
    crate::dynamo::create_client(&config).await
}

/// An HTTP client for requests a test sends itself, such as presigned S3 PUTs and GETs.
///
/// It uses rustls rather than the platform TLS stack, which ignores `SSL_CERT_FILE` on macOS, and
/// adds the certificates in `SSL_CERT_FILE` as roots when it is set, so it trusts the emulator.
pub fn http_client() -> reqwest::Client {
    let mut builder = reqwest::Client::builder().use_rustls_tls();
    if let Ok(path) = std::env::var("SSL_CERT_FILE") {
        if !path.trim().is_empty() {
            let pem =
                std::fs::read(&path).unwrap_or_else(|e| panic!("read SSL_CERT_FILE {path}: {e}"));
            for cert in reqwest::Certificate::from_pem_bundle(&pem)
                .unwrap_or_else(|e| panic!("parse SSL_CERT_FILE {path}: {e}"))
            {
                builder = builder.add_root_certificate(cert);
            }
        }
    }
    builder.build().expect("build test HTTP client")
}

/// Wait until `table` and every global secondary index on it are ACTIVE.
pub async fn wait_table_active(db: &Client, table: &str) {
    let start = Instant::now();
    loop {
        let resp = db
            .describe_table()
            .table_name(table)
            .send()
            .await
            .unwrap_or_else(|e| panic!("describe {table}: {:?}", e.into_service_error()));
        let desc = resp
            .table()
            .unwrap_or_else(|| panic!("describe {table}: no table"));
        let table_ready = desc.table_status() == Some(&TableStatus::Active);
        let indexes_ready = desc
            .global_secondary_indexes()
            .iter()
            .all(|gsi| gsi.index_status() == Some(&IndexStatus::Active));
        if table_ready && indexes_ready {
            return;
        }
        assert!(
            start.elapsed() < TABLE_WAIT,
            "{table} not ACTIVE after {TABLE_WAIT:?}: {:?}",
            desc.table_status()
        );
        tokio::time::sleep(TABLE_POLL).await;
    }
}

/// The table's status, or `None` when it doesn't exist (or can't be described).
async fn table_status(db: &Client, table: &str) -> Option<TableStatus> {
    db.describe_table()
        .table_name(table)
        .send()
        .await
        .ok()?
        .table()?
        .table_status()
        .cloned()
}

/// Wait until DescribeTable says `table` doesn't exist.
pub async fn wait_table_gone(db: &Client, table: &str) {
    let start = Instant::now();
    loop {
        match db.describe_table().table_name(table).send().await {
            Err(e)
                if e.as_service_error()
                    .is_some_and(|s| s.is_resource_not_found_exception()) =>
            {
                return
            }
            Err(e) => panic!("describe {table}: {:?}", e.into_service_error()),
            Ok(_) => {}
        }
        assert!(
            start.elapsed() < TABLE_WAIT,
            "{table} still exists after {TABLE_WAIT:?}"
        );
        tokio::time::sleep(TABLE_POLL).await;
    }
}

/// Delete `table` if it exists and wait until it is gone. A table that is still being created
/// can't be deleted yet, so that case waits for it and tries again.
pub async fn delete_table(db: &Client, table: &str) {
    loop {
        match db.delete_table().table_name(table).send().await {
            Ok(_) => break,
            Err(e) => {
                let err = e.into_service_error();
                if err.is_resource_not_found_exception() {
                    return;
                }
                if err.is_resource_in_use_exception() {
                    if table_status(db, table).await == Some(TableStatus::Deleting) {
                        break;
                    }
                    wait_table_active(db, table).await;
                    continue;
                }
                panic!("delete {table}: {err:?}");
            }
        }
    }
    wait_table_gone(db, table).await;
}

/// [`delete_table`] for several tables at once. A delete takes seconds on the emulator, so the
/// tables are deleted side by side rather than one after another.
pub async fn delete_tables(db: &Client, tables: &[&str]) {
    futures_util::future::join_all(tables.iter().map(|t| delete_table(db, t))).await;
}

/// Create the table `request` describes and wait until it is ACTIVE. A table that already exists
/// is fine (suites share tables); any other error fails the test.
pub async fn create_table(db: &Client, request: CreateTableFluentBuilder) {
    let table = request
        .get_table_name()
        .clone()
        .expect("create_table request names a table");
    loop {
        let Err(e) = request.clone().send().await else {
            break;
        };
        let err = e.into_service_error();
        if !err.is_resource_in_use_exception() {
            panic!("create {table}: {err:?}");
        }
        // A table another suite is still deleting blocks the create until it is gone.
        if table_status(db, &table).await == Some(TableStatus::Deleting) {
            wait_table_gone(db, &table).await;
            continue;
        }
        break;
    }
    wait_table_active(db, &table).await;
}

/// [`create_table`] for several tables at once, side by side, since each create takes a moment to
/// become ACTIVE on the emulator.
pub async fn create_tables(db: &Client, requests: Vec<CreateTableFluentBuilder>) {
    futures_util::future::join_all(requests.into_iter().map(|r| create_table(db, r))).await;
}
