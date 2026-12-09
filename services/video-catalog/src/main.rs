use axum::{
    routing::{delete, get, patch, post, put},
    Router,
};
use shared::config::ServiceConfig;
use video_catalog::{handlers, invalidation, state::AppState};

#[tokio::main]
async fn main() {
    let config = ServiceConfig::from_env("video-catalog");
    shared::tracing_setup::init(&config.service_name);

    let db = shared::dynamo::create_client(&config).await;
    let cache = shared::cache::Cache::from_env();
    let shutdown = shared::server::Shutdown::listen();
    let events = shared::events::Publisher::from_env("video-catalog");
    let feed = std::sync::Arc::new(video_catalog::feed::FeedService::from_env(cache));
    let state = AppState {
        feed: feed.clone(),
        auth: shared::auth::AuthClient::from_env(),
        db,
        events: events.clone(),
    };

    // Feed invalidation runs only with a broker configured.
    let consumer = shared::events::EventsConfig::from_env().map(|config| {
        let name = format!(
            "video-catalog-{}",
            std::env::var("HOSTNAME").unwrap_or_else(|_| "local".to_string())
        );
        shared::events::spawn_consumer(
            config,
            name,
            invalidation::QUEUE,
            invalidation::PREFETCH,
            shutdown.receiver(),
            move |event| invalidation::handle(feed.clone(), event),
        )
    });

    let app = Router::new()
        .route("/health", get(shared::health::health_check))
        .route("/videos", post(handlers::create_video))
        .route("/videos", get(handlers::list_videos))
        .route("/videos/feed", get(handlers::feed))
        .route("/videos/surf", get(handlers::surf))
        .route("/videos/{id}", get(handlers::get_video))
        .route("/videos/{id}", put(handlers::update_video))
        .route("/videos/{id}", delete(handlers::delete_video))
        .route("/videos/{id}/status", patch(handlers::update_status))
        .with_state(state)
        .layer(shared::cors::permissive());

    let app = shared::middleware::with_logging(app);

    let listener = shared::server::listen(&config).await;
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown.http())
        .await
        .unwrap();
    // The consumer stopped taking events at the signal; wait for the one it is on.
    if let Some(consumer) = consumer {
        let _ = tokio::time::timeout(std::time::Duration::from_secs(5), consumer).await;
    }
    events.shutdown().await;
}
