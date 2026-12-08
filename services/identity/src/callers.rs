//! Who may ask identity about a session token (RFC 7662 §2.1: the introspection endpoint must
//! authenticate its callers).
//!
//! Each calling service presents its projected Kubernetes service account token, minted for the
//! audience `identity`. Identity asks the Kubernetes API to verify it (TokenReview) and accepts it
//! only if the token is valid for that audience and its service account is on the allowed list.
//! Verdicts are reused for a minute so a busy caller doesn't cost one API call per request.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::Deserialize;
use sha2::{Digest, Sha256};
use shared::error::AppError;

/// The audience callers' projected tokens are minted for.
pub const AUDIENCE: &str = "identity";

const SA_DIR: &str = "/var/run/secrets/kubernetes.io/serviceaccount";
const VERDICT_REUSE: Duration = Duration::from_secs(60);
const MAX_CACHED_VERDICTS: usize = 1024;
const REVIEW_TIMEOUT: Duration = Duration::from_secs(1);

#[derive(Clone)]
pub enum CallerAuth {
    /// Verify every caller with the Kubernetes TokenReview API.
    TokenReview(Arc<TokenReviewer>),
    /// Local development only (`INTROSPECT_ALLOW_UNAUTHENTICATED_CALLERS=1`): no caller check.
    AllowAny,
    /// Not in a cluster and no opt-in: refuse every caller rather than guess.
    DenyAll,
}

impl CallerAuth {
    pub fn from_env() -> Self {
        if std::env::var("INTROSPECT_ALLOW_UNAUTHENTICATED_CALLERS").as_deref() == Ok("1") {
            tracing::warn!(
                "INTROSPECT_ALLOW_UNAUTHENTICATED_CALLERS=1: introspection answers any caller; \
                 local development only"
            );
            return CallerAuth::AllowAny;
        }
        let (Ok(host), Ok(port)) = (
            std::env::var("KUBERNETES_SERVICE_HOST"),
            std::env::var("KUBERNETES_SERVICE_PORT"),
        ) else {
            tracing::warn!("not running in a cluster: introspection refuses every caller");
            return CallerAuth::DenyAll;
        };
        let allowed =
            parse_allowed(&std::env::var("INTROSPECT_ALLOWED_CALLERS").unwrap_or_default());
        assert!(
            !allowed.is_empty(),
            "INTROSPECT_ALLOWED_CALLERS must list at least one namespace/serviceaccount"
        );
        let ca = std::fs::read(format!("{SA_DIR}/ca.crt")).expect("cluster CA certificate");
        let http = reqwest::Client::builder()
            .tls_built_in_root_certs(false)
            .add_root_certificate(reqwest::Certificate::from_pem(&ca).expect("cluster CA PEM"))
            .timeout(REVIEW_TIMEOUT)
            .build()
            .expect("kubernetes API client");
        CallerAuth::TokenReview(Arc::new(TokenReviewer {
            http,
            url: format!("https://{host}:{port}/apis/authentication.k8s.io/v1/tokenreviews"),
            own_token_file: format!("{SA_DIR}/token"),
            allowed,
            verdicts: Mutex::new(HashMap::new()),
        }))
    }

    /// The calling service account (`system:serviceaccount:<ns>:<name>`), or 401 if the caller
    /// isn't allowed. 503 if the Kubernetes API can't answer.
    pub async fn verify(&self, bearer: Option<&str>) -> Result<String, AppError> {
        match self {
            CallerAuth::AllowAny => Ok("unverified".to_string()),
            CallerAuth::DenyAll => Err(AppError::Unauthorized("caller not allowed".to_string())),
            CallerAuth::TokenReview(reviewer) => {
                let token = bearer.filter(|t| !t.is_empty()).ok_or_else(|| {
                    AppError::Unauthorized("caller credential required".to_string())
                })?;
                reviewer.verify(token).await
            }
        }
    }
}

/// `accounts/identity,discovery/video-catalog` -> the service account usernames Kubernetes reports.
pub fn parse_allowed(raw: &str) -> HashSet<String> {
    raw.split(',')
        .map(str::trim)
        .filter_map(|entry| entry.split_once('/'))
        .filter(|(ns, sa)| !ns.is_empty() && !sa.is_empty())
        .map(|(ns, sa)| format!("system:serviceaccount:{ns}:{sa}"))
        .collect()
}

/// A caller token's verdict (its service account if allowed) and when it was reached, by the
/// SHA-256 of the token.
type Verdicts = HashMap<[u8; 32], (Option<String>, Instant)>;

pub struct TokenReviewer {
    http: reqwest::Client,
    url: String,
    own_token_file: String,
    allowed: HashSet<String>,
    verdicts: Mutex<Verdicts>,
}

#[derive(Deserialize)]
struct Review {
    status: Option<ReviewStatus>,
}

#[derive(Deserialize)]
struct ReviewStatus {
    #[serde(default)]
    authenticated: bool,
    user: Option<ReviewUser>,
    #[serde(default)]
    audiences: Vec<String>,
}

#[derive(Deserialize)]
struct ReviewUser {
    username: Option<String>,
}

impl TokenReviewer {
    async fn verify(&self, token: &str) -> Result<String, AppError> {
        let key: [u8; 32] = Sha256::digest(token.as_bytes()).into();
        if let Some(verdict) = self.cached(&key) {
            return verdict.ok_or_else(|| AppError::Unauthorized("caller not allowed".to_string()));
        }
        let username = self.review(token).await?;
        let allowed = username.filter(|u| self.allowed.contains(u));
        if allowed.is_none() {
            tracing::warn!("introspection refused a caller that isn't on the allowed list");
        }
        self.remember(key, allowed.clone());
        allowed.ok_or_else(|| AppError::Unauthorized("caller not allowed".to_string()))
    }

    /// The token's service account if Kubernetes says it's valid for our audience, else `None`.
    async fn review(&self, token: &str) -> Result<Option<String>, AppError> {
        let own = std::fs::read_to_string(&self.own_token_file)
            .map_err(|e| AppError::Internal(format!("reading identity's own token: {e}")))?;
        let body = serde_json::json!({
            "apiVersion": "authentication.k8s.io/v1",
            "kind": "TokenReview",
            "spec": { "token": token, "audiences": [AUDIENCE] },
        });
        let response = self
            .http
            .post(&self.url)
            .bearer_auth(own.trim())
            .json(&body)
            .send()
            .await
            .map_err(|e| AppError::Unavailable(format!("token review: {e}")))?;
        if !response.status().is_success() {
            return Err(AppError::Unavailable(format!(
                "token review: status {}",
                response.status()
            )));
        }
        let review: Review = response
            .json()
            .await
            .map_err(|e| AppError::Unavailable(format!("token review: bad response: {e}")))?;
        Ok(review.status.and_then(accepted_username))
    }

    fn cached(&self, key: &[u8; 32]) -> Option<Option<String>> {
        let verdicts = self.verdicts.lock().unwrap_or_else(|e| e.into_inner());
        verdicts
            .get(key)
            .filter(|(_, at)| at.elapsed() < VERDICT_REUSE)
            .map(|(v, _)| v.clone())
    }

    fn remember(&self, key: [u8; 32], verdict: Option<String>) {
        let mut verdicts = self.verdicts.lock().unwrap_or_else(|e| e.into_inner());
        if verdicts.len() >= MAX_CACHED_VERDICTS {
            verdicts.retain(|_, (_, at)| at.elapsed() < VERDICT_REUSE);
            if verdicts.len() >= MAX_CACHED_VERDICTS {
                verdicts.clear();
            }
        }
        verdicts.insert(key, (verdict, Instant::now()));
    }
}

/// Kubernetes may authenticate a token for a different audience than asked when the request names
/// none, so the audience is checked here too.
fn accepted_username(status: ReviewStatus) -> Option<String> {
    if !status.authenticated || !status.audiences.iter().any(|a| a == AUDIENCE) {
        return None;
    }
    status.user.and_then(|u| u.username)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allowed_list_becomes_service_account_usernames() {
        let allowed = parse_allowed(" discovery/video-catalog,media/streaming,,bad, /x");
        assert_eq!(allowed.len(), 2);
        assert!(allowed.contains("system:serviceaccount:discovery:video-catalog"));
        assert!(allowed.contains("system:serviceaccount:media:streaming"));
    }

    fn status(authenticated: bool, audiences: &[&str], user: &str) -> ReviewStatus {
        ReviewStatus {
            authenticated,
            user: Some(ReviewUser {
                username: Some(user.to_string()),
            }),
            audiences: audiences.iter().map(|a| a.to_string()).collect(),
        }
    }

    #[test]
    fn only_an_authenticated_token_for_our_audience_is_accepted() {
        assert_eq!(
            accepted_username(status(true, &["identity"], "system:serviceaccount:a:b")).as_deref(),
            Some("system:serviceaccount:a:b")
        );
        assert_eq!(accepted_username(status(false, &["identity"], "x")), None);
        assert_eq!(
            accepted_username(status(true, &["sts.amazonaws.com"], "x")),
            None
        );
        assert_eq!(accepted_username(status(true, &[], "x")), None);
    }

    #[tokio::test]
    async fn deny_all_refuses_and_allow_any_admits() {
        assert!(matches!(
            CallerAuth::DenyAll.verify(Some("t")).await,
            Err(AppError::Unauthorized(_))
        ));
        assert!(CallerAuth::AllowAny.verify(None).await.is_ok());
    }
}
