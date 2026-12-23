use std::sync::Arc;

use recommendations::{service::Recommender, trending::Trending, upstream::Upstreams};
use shared::config::ServiceConfig;

#[tokio::main]
async fn main() {
    let config = ServiceConfig::from_env("recommendations");
    shared::tracing_setup::init(&config.service_name);

    let region = std::env::var("AWS_REGION")
        .or_else(|_| std::env::var("AWS_DEFAULT_REGION"))
        .expect("AWS_REGION must be set");
    let table = shared::tables::table("trending");
    let db = shared::dynamo::create_client(&config).await;
    let upstreams = Upstreams::from_env();

    // Warm up before listening: credentials and the first trending read, and one catalog call for
    // its connection. A failure here is logged and doesn't stop the start.
    let trending = Arc::new(Trending::default());
    let outcome = trending.refresh(&db, &table, &region).await;
    tracing::info!(result = outcome.label(), "first trending read");
    if upstreams.recent().await.is_err() {
        tracing::warn!("catalog didn't answer the warm-up call");
    }
    trending.clone().spawn_refresh(db, table, region);

    let rec = Arc::new(Recommender::new(upstreams, trending));
    let app = shared::middleware::with_logging(recommendations::router(rec));

    let shutdown = shared::server::Shutdown::listen();
    let listener = shared::server::listen(&config).await;
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown.http())
        .await
        .unwrap();
}
