use axum::{routing::get, Router};
use shared::{config::ServiceConfig, health::health_check};
use std::sync::Arc;
use streaming::{
    handlers,
    signing::PolicySigner,
    state::{AppState, CdnSigning},
};

/// Load the CDN signing key, if this deployment has one.
///
/// Returns `None` when unconfigured or unreadable rather than failing startup: the CDN decides
/// whether unsigned requests are served, so a signing problem should not also take the service down.
/// The secret holds both halves of what's needed — the key and the id the CDN knows it by — so they
/// cannot drift apart.
async fn load_cdn_signing() -> Option<CdnSigning> {
    // Every path that returns `None` logs why: with signing off the CDN rejects every video, and
    // a silent start hides that until a viewer reports it.
    let Some(secret_id) = std::env::var("CDN_SIGNING_SECRET_ID")
        .ok()
        .filter(|s| !s.is_empty())
    else {
        tracing::warn!("CDN policy signing disabled: CDN_SIGNING_SECRET_ID is not set");
        return None;
    };
    let Some(cookie_domain) = std::env::var("CDN_COOKIE_DOMAIN")
        .ok()
        .filter(|s| !s.is_empty())
    else {
        tracing::warn!("CDN policy signing disabled: CDN_COOKIE_DOMAIN is not set");
        return None;
    };
    let ttl_secs = std::env::var("CDN_COOKIE_TTL_SECS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(3600);

    // The shared base config carries the project's timeout settings, so a hung secret read can't
    // stall startup indefinitely.
    let config = shared::aws::base_config().await;
    let client = aws_sdk_secretsmanager::Client::new(&config);
    let value = match client.get_secret_value().secret_id(&secret_id).send().await {
        Ok(v) => v,
        Err(e) => {
            tracing::error!("could not read the CDN signing secret: {e}");
            return None;
        }
    };
    let parsed: Option<serde_json::Value> = value
        .secret_string()
        .and_then(|s| serde_json::from_str(s).ok());
    let fields = parsed.as_ref().and_then(|p| {
        Some((
            p.get("private_key")?.as_str()?,
            p.get("key_pair_id")?.as_str()?,
        ))
    });
    let Some((private_key, key_pair_id)) = fields else {
        tracing::error!(
            "the CDN signing secret is not JSON with private_key and key_pair_id; not signing"
        );
        return None;
    };
    if key_pair_id.is_empty() {
        tracing::error!("the CDN signing secret has no key id; not signing");
        return None;
    }

    match PolicySigner::new(key_pair_id, private_key) {
        Ok(signer) => {
            tracing::info!("CDN policy signing enabled (ttl {}s)", ttl_secs);
            Some(CdnSigning {
                signer,
                cookie_domain,
                ttl_secs,
            })
        }
        Err(e) => {
            tracing::error!("CDN signing key could not be parsed: {e}");
            None
        }
    }
}

#[tokio::main]
async fn main() {
    let config = ServiceConfig::from_env("streaming");
    shared::tracing_setup::init(&config.service_name);

    let db = shared::dynamo::create_client(&config).await;

    let s3 = shared::aws::s3_client().await;

    let bucket = std::env::var("VIDEO_BUCKET").unwrap_or_else(|_| "rewind-videos".into());

    let cdn_signer = load_cdn_signing().await.map(Arc::new);

    let state = AppState {
        auth: shared::auth::AuthClient::from_env(),
        db,
        s3,
        bucket,
        cdn_signer,
    };

    let app = Router::new()
        .route("/health", get(health_check))
        .route("/videos/{id}/stream-url", get(handlers::stream_url))
        .route("/videos/{id}/thumbnail-url", get(handlers::thumbnail_url))
        .with_state(state)
        .layer(shared::cors::permissive());

    let app = shared::middleware::with_logging(app);

    let listener = shared::server::listen(&config).await;
    axum::serve(listener, app)
        .with_graceful_shutdown(shared::server::Shutdown::listen().http())
        .await
        .unwrap();
}

#[cfg(test)]
mod tests {
    use axum::{body::Body, http::Request};
    use tower::ServiceExt;

    use super::*;

    #[tokio::test]
    async fn health_returns_200() {
        let app = Router::new().route("/health", get(health_check));
        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/health")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
    }
}
