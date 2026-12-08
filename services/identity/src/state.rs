use aws_sdk_dynamodb::Client as DynamoClient;
use aws_sdk_ses::Client as SesClient;
use shared::cache::Cache;

use crate::callers::CallerAuth;

#[derive(Clone)]
pub struct AppState {
    pub db: DynamoClient,
    pub ses: Option<SesClient>,
    pub base_url: String,
    pub from_email: String,
    /// Introspection answers, under `session:*` (see `sessions`).
    pub cache: Cache,
    /// Who may call `/internal/introspect`.
    pub callers: CallerAuth,
}
