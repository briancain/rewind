use aws_sdk_dynamodb::Client as DynamoClient;

#[derive(Clone)]
pub struct AppState {
    /// The public feed, enriched and cached.
    pub feed: std::sync::Arc<crate::feed::FeedService>,
    /// Checks bearer tokens with identity.
    pub auth: shared::auth::AuthClient,
    pub db: DynamoClient,
}
