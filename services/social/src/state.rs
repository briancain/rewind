use aws_sdk_dynamodb::Client;

#[derive(Clone)]
pub struct AppState {
    /// Checks bearer tokens with identity.
    pub auth: shared::auth::AuthClient,
    pub db: Client,
}
