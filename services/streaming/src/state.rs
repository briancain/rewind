use aws_sdk_dynamodb::Client as DynamoClient;
use aws_sdk_s3::Client as S3Client;
use std::sync::Arc;

use crate::signing::PolicySigner;

#[derive(Clone)]
pub struct AppState {
    /// Checks bearer tokens with identity.
    pub auth: shared::auth::AuthClient,
    pub db: DynamoClient,
    pub s3: S3Client,
    pub bucket: String,
    /// Signs viewer policies for CDN-delivered streams. `None` when no signing key is configured,
    /// in which case manifest URLs are returned unsigned — the local and single-region-dev shape,
    /// and also the safe state if the key can't be loaded, since the CDN itself decides whether an
    /// unsigned request is acceptable.
    pub cdn_signer: Option<Arc<CdnSigning>>,
}

/// The signer plus the cookie attributes that depend on where the app is served from.
pub struct CdnSigning {
    pub signer: PolicySigner,
    /// Domain to scope the cookies to. Must be a parent of the CDN host, because a response can set
    /// cookies for its own host or a parent domain — never for a sibling or a subdomain it isn't in.
    pub cookie_domain: String,
    /// How long an issued policy stays valid.
    pub ttl_secs: i64,
}
