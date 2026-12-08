//! Bearer-token authentication for every service except identity.
//!
//! Identity owns sessions. Other services ask it whether a token is valid through its introspection
//! endpoint, shaped after RFC 7662: `POST /internal/introspect` with a form field `token`, answered
//! with `{"active": true, "sub": <user id>, "exp": <unix seconds>}` or `{"active": false}`. The
//! caller proves which service it is with its projected Kubernetes service account token (audience
//! `identity`), which identity checks before answering.
//!
//! No retries here: a timeout or a 5xx from identity becomes a 503 for this request. Retrying at
//! more than one layer multiplies load on a struggling dependency.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::http::{HeaderMap, Method, StatusCode};
use serde::Deserialize;

use crate::error::AppError;
use crate::metrics::record_client;

/// Where the chart mounts the projected service account token for identity.
pub const DEFAULT_CALLER_TOKEN_FILE: &str = "/var/run/secrets/rewind/identity/token";

/// Introspection timeout when `INTROSPECT_TIMEOUT_MS` is unset. Measured p99.9 is 28 ms from the
/// caller (10k calls at 50/s, DESIGN §10.17). The rest is identity's worst case while its cache
/// is failing over: a cache read timing out (50 ms), then a DynamoDB read and a cold TokenReview.
const DEFAULT_TIMEOUT: Duration = Duration::from_millis(300);

/// How long a read of the caller token file is reused. The kubelet rewrites the file well before
/// the token expires, so a minute-old copy is always still valid.
const CALLER_TOKEN_REUSE: Duration = Duration::from_secs(60);

pub fn extract_token(headers: &HeaderMap) -> Result<String, AppError> {
    headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .filter(|t| !t.is_empty())
        .map(|s| s.to_string())
        .ok_or_else(|| AppError::Unauthorized("missing token".to_string()))
}

/// Identity's answer for one token.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Introspection {
    pub active: bool,
    #[serde(default)]
    pub sub: Option<String>,
    #[serde(default)]
    pub exp: Option<i64>,
}

#[derive(Clone)]
pub struct AuthClient {
    http: reqwest::Client,
    introspect_url: String,
    caller_token_file: Option<PathBuf>,
    caller_token: Arc<Mutex<Option<(String, Instant)>>>,
}

impl AuthClient {
    /// `identity_url` is identity's base URL (`http://identity.accounts.svc.cluster.local:3000`).
    /// `caller_token_file` is the projected token to present; `None` sends no caller credential,
    /// which identity only accepts when started with its local-development opt-in.
    pub fn new(identity_url: &str, caller_token_file: Option<PathBuf>, timeout: Duration) -> Self {
        let http = reqwest::Client::builder()
            .timeout(timeout)
            .connect_timeout(timeout)
            .build()
            .expect("http client");
        Self {
            http,
            introspect_url: format!("{}/internal/introspect", identity_url.trim_end_matches('/')),
            caller_token_file,
            caller_token: Arc::new(Mutex::new(None)),
        }
    }

    /// Reads `IDENTITY_URL` (required), `IDENTITY_TOKEN_FILE` (default
    /// [`DEFAULT_CALLER_TOKEN_FILE`]; empty sends no caller credential) and
    /// `INTROSPECT_TIMEOUT_MS`.
    pub fn from_env() -> Self {
        let url = std::env::var("IDENTITY_URL").expect("IDENTITY_URL must be set");
        let token_file = match std::env::var("IDENTITY_TOKEN_FILE") {
            Ok(v) if v.is_empty() => None,
            Ok(v) => Some(PathBuf::from(v)),
            Err(_) => Some(PathBuf::from(DEFAULT_CALLER_TOKEN_FILE)),
        };
        let timeout = std::env::var("INTROSPECT_TIMEOUT_MS")
            .map(|v| {
                Duration::from_millis(v.parse().expect("INTROSPECT_TIMEOUT_MS must be a number"))
            })
            .unwrap_or(DEFAULT_TIMEOUT);
        Self::new(&url, token_file, timeout)
    }

    /// The caller's user id. 401 for a missing or inactive token, 503 when identity can't answer.
    pub async fn authenticate(&self, headers: &HeaderMap) -> Result<String, AppError> {
        let token = extract_token(headers)?;
        let answer = self.introspect(&token).await?;
        match answer {
            Introspection {
                active: true,
                sub: Some(user_id),
                ..
            } if !user_id.is_empty() => Ok(user_id),
            _ => Err(AppError::Unauthorized("invalid session".to_string())),
        }
    }

    /// The caller's user id if the request carries a valid token, else `None`. For endpoints that
    /// also serve anonymous callers: when identity can't answer, the caller is treated as
    /// anonymous, which only ever shows less.
    pub async fn caller(&self, headers: &HeaderMap) -> Option<String> {
        if extract_token(headers).is_err() {
            return None;
        }
        match self.authenticate(headers).await {
            Ok(user_id) => Some(user_id),
            Err(AppError::Unavailable(e)) => {
                tracing::warn!(error = %e, "identity unavailable; serving the caller as anonymous");
                None
            }
            Err(_) => None,
        }
    }

    pub async fn introspect(&self, token: &str) -> Result<Introspection, AppError> {
        let started = Instant::now();
        let mut request = self
            .http
            .post(&self.introspect_url)
            .form(&[("token", token)]);
        if let Some(caller) = self.caller_credential() {
            request = request.bearer_auth(caller);
        }
        let response = match request.send().await {
            Ok(r) => r,
            Err(e) => {
                let kind = if e.is_timeout() {
                    "timeout"
                } else if e.is_connect() {
                    "connect"
                } else {
                    "other"
                };
                record_client(
                    "identity",
                    &Method::POST,
                    None,
                    Some(kind),
                    started.elapsed(),
                );
                return Err(AppError::Unavailable(format!(
                    "identity introspection: {kind}"
                )));
            }
        };
        let status = response.status();
        let result = if status == StatusCode::OK {
            response.json::<Introspection>().await.map_err(|e| {
                AppError::Unavailable(format!("identity introspection: bad response: {e}"))
            })
        } else if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
            // Identity refused *us*, not the end user's token: a deployment fault (missing token
            // mount, caller not on identity's list). Every request will fail until it's fixed.
            tracing::error!(%status, "identity refused this service's caller credential");
            Err(AppError::Internal(format!(
                "identity refused the caller credential ({status})"
            )))
        } else {
            Err(AppError::Unavailable(format!(
                "identity introspection: status {status}"
            )))
        };
        let error_type = result.as_ref().err().map(|_| "status");
        record_client(
            "identity",
            &Method::POST,
            Some(status),
            error_type,
            started.elapsed(),
        );
        result
    }

    fn caller_credential(&self) -> Option<String> {
        let path = self.caller_token_file.as_ref()?;
        let mut cached = self.caller_token.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((token, read_at)) = cached.as_ref() {
            if read_at.elapsed() < CALLER_TOKEN_REUSE {
                return Some(token.clone());
            }
        }
        match std::fs::read_to_string(path) {
            Ok(token) => {
                let token = token.trim().to_string();
                *cached = Some((token.clone(), Instant::now()));
                Some(token)
            }
            Err(e) => {
                tracing::warn!(path = %path.display(), error = %e, "can't read the caller token");
                None
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{routing::post, Form, Json, Router};
    use std::collections::HashMap;

    #[test]
    fn extract_token_valid() {
        let mut headers = HeaderMap::new();
        headers.insert("authorization", "Bearer abc123".parse().unwrap());
        assert_eq!(extract_token(&headers).unwrap(), "abc123");
    }

    #[test]
    fn extract_token_missing_header() {
        let headers = HeaderMap::new();
        let err = extract_token(&headers).unwrap_err();
        assert!(matches!(err, AppError::Unauthorized(_)));
    }

    #[test]
    fn extract_token_no_bearer_prefix() {
        let mut headers = HeaderMap::new();
        headers.insert("authorization", "Token abc123".parse().unwrap());
        let err = extract_token(&headers).unwrap_err();
        assert!(matches!(err, AppError::Unauthorized(_)));
    }

    #[test]
    fn extract_token_rejects_an_empty_bearer() {
        let mut headers = HeaderMap::new();
        headers.insert("authorization", "Bearer ".parse().unwrap());
        assert!(extract_token(&headers).is_err());
    }

    fn bearer(token: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert("authorization", format!("Bearer {token}").parse().unwrap());
        headers
    }

    /// A stand-in identity: `good` is active for user `u1`; `slow` never answers in time; the
    /// caller credential it saw is echoed back as the user id for token `whoami`.
    async fn fake_identity() -> String {
        async fn introspect(
            headers: HeaderMap,
            Form(form): Form<HashMap<String, String>>,
        ) -> Json<serde_json::Value> {
            match form.get("token").map(String::as_str) {
                Some("good") => Json(serde_json::json!({"active": true, "sub": "u1", "exp": 1})),
                Some("slow") => {
                    tokio::time::sleep(Duration::from_secs(2)).await;
                    Json(serde_json::json!({"active": true, "sub": "u1"}))
                }
                Some("whoami") => {
                    let caller = headers
                        .get("authorization")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("none")
                        .to_string();
                    Json(serde_json::json!({"active": true, "sub": caller}))
                }
                _ => Json(serde_json::json!({"active": false})),
            }
        }
        let app = Router::new().route("/internal/introspect", post(introspect));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("http://{addr}")
    }

    #[tokio::test]
    async fn active_token_resolves_to_its_user() {
        let client = AuthClient::new(&fake_identity().await, None, DEFAULT_TIMEOUT);
        assert_eq!(client.authenticate(&bearer("good")).await.unwrap(), "u1");
        assert_eq!(client.caller(&bearer("good")).await.as_deref(), Some("u1"));
    }

    #[tokio::test]
    async fn inactive_token_is_401_and_anonymous() {
        let client = AuthClient::new(&fake_identity().await, None, DEFAULT_TIMEOUT);
        let err = client.authenticate(&bearer("nope")).await.unwrap_err();
        assert!(matches!(err, AppError::Unauthorized(_)), "{err:?}");
        assert_eq!(client.caller(&bearer("nope")).await, None);
        assert_eq!(client.caller(&HeaderMap::new()).await, None);
    }

    #[tokio::test]
    async fn slow_identity_is_503_not_a_hang() {
        let client = AuthClient::new(&fake_identity().await, None, Duration::from_millis(100));
        let started = Instant::now();
        let err = client.authenticate(&bearer("slow")).await.unwrap_err();
        assert!(matches!(err, AppError::Unavailable(_)), "{err:?}");
        assert!(started.elapsed() < Duration::from_secs(1));
        // Optional auth degrades to anonymous instead of failing the request.
        assert_eq!(client.caller(&bearer("slow")).await, None);
    }

    #[tokio::test]
    async fn unreachable_identity_is_503() {
        let client = AuthClient::new("http://127.0.0.1:1", None, DEFAULT_TIMEOUT);
        let err = client.authenticate(&bearer("good")).await.unwrap_err();
        assert!(matches!(err, AppError::Unavailable(_)), "{err:?}");
    }

    #[tokio::test]
    async fn presents_the_caller_token_from_its_file() {
        let dir = std::env::temp_dir().join(format!("auth-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("token");
        std::fs::write(&file, "sa-token\n").unwrap();
        let client = AuthClient::new(&fake_identity().await, Some(file), DEFAULT_TIMEOUT);
        let seen = client.authenticate(&bearer("whoami")).await.unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(seen, "Bearer sa-token");
    }
}
