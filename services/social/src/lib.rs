pub mod handlers;
pub mod models;
pub mod repo;
pub mod state;

/// One throwaway stats read, so the DynamoDB connection (and the AWS credentials it needs) is open
/// before the first real request. Otherwise the first `GET /stats` on a new pod pays for all of it
/// and outlasts the catalog's 300 ms timeout, and the feed is served degraded. Failures are only
/// logged: DynamoDB may be reachable later.
pub async fn warm_up(db: &aws_sdk_dynamodb::Client) {
    let ids = ["warm-up".to_string()];
    let warm = repo::get_stats_many(db, &ids);
    match tokio::time::timeout(std::time::Duration::from_secs(10), warm).await {
        Ok(Ok(_)) => {}
        Ok(Err(e)) => tracing::warn!(error = %e, "warm-up stats read failed"),
        Err(_) => tracing::warn!("warm-up took over 10 s; serving anyway"),
    }
}
