pub mod callers;
pub mod handlers;
pub mod models;
pub mod password;
pub mod repo;
pub mod sessions;
pub mod state;
pub mod validate;

use axum::{
    routing::{get, post},
    Router,
};

/// Every identity route. `/internal/*` is for the other services only: the frontend proxy refuses
/// those paths, and introspection checks its caller's credential.
pub fn router(state: state::AppState) -> Router {
    Router::new()
        .route("/health", get(shared::health::health_check))
        .route("/register", post(handlers::register))
        .route("/verify", get(handlers::verify_email))
        .route("/login", post(handlers::login))
        .route("/logout", post(handlers::logout))
        .route("/change-password", post(handlers::change_password))
        .route("/me", get(handlers::me))
        .route("/users", get(handlers::list_users))
        .route("/users/{id}", get(handlers::get_user))
        .route("/internal/introspect", post(handlers::introspect))
        .with_state(state)
        .layer(shared::cors::permissive())
}

/// One throwaway session read and one cache read, so the connections they need are open before
/// the first real request. Failures are only logged: the dependencies may come up later.
pub async fn warm_up(state: &state::AppState) {
    let warm = async {
        if let Err(e) = repo::get_session(&state.db, "warm-up").await {
            tracing::warn!(error = %e, "warm-up session read failed");
        }
        let _ = state.cache.get(&sessions::cache_key("warm-up")).await;
    };
    if tokio::time::timeout(std::time::Duration::from_secs(10), warm)
        .await
        .is_err()
    {
        tracing::warn!("warm-up took over 10 s; serving anyway");
    }
}

/// A real identity on a loopback port for other services' integration tests: introspection answers
/// any caller and nothing is cached. Only built with the `test-support` feature.
#[cfg(feature = "test-support")]
pub async fn spawn_for_tests(db: aws_sdk_dynamodb::Client) -> String {
    let state = state::AppState {
        db,
        ses: None,
        base_url: "http://localhost:3001".to_string(),
        from_email: "test@example.com".to_string(),
        cache: shared::cache::Cache::disabled(),
        callers: callers::CallerAuth::AllowAny,
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind a loopback port");
    let addr = listener.local_addr().expect("local addr");
    tokio::spawn(async move {
        axum::serve(listener, router(state))
            .await
            .expect("test identity");
    });
    format!("http://{addr}")
}
