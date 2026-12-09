use axum::{routing::get, Router};
use shared::config::ServiceConfig;

#[tokio::main]
async fn main() {
    if std::env::args().nth(1).as_deref() == Some("trending") {
        shared::tracing_setup::init("trending");
        match analytics_ingest::trending::run().await {
            Ok(()) => return,
            Err(e) => {
                tracing::error!(error = %e, "trending failed");
                std::process::exit(e.exit_code());
            }
        }
    }

    let config = ServiceConfig::from_env("analytics-ingest");
    shared::tracing_setup::init(&config.service_name);
    let shutdown = shared::server::Shutdown::listen();

    let consumer = match shared::events::EventsConfig::from_env() {
        Some(events) => {
            let sink = analytics_ingest::flush::Firehose::from_env().await;
            let name = format!(
                "analytics-ingest-{}",
                std::env::var("HOSTNAME").unwrap_or_else(|_| "local".to_string())
            );
            Some(tokio::spawn(analytics_ingest::consumer::run(
                events,
                name,
                sink,
                shutdown.receiver(),
                analytics_ingest::consumer::Settings::default(),
            )))
        }
        None => {
            tracing::warn!("AMQP_HOST isn't set; not consuming");
            None
        }
    };

    // /health stays static: the probes shouldn't restart a pod because the broker or Firehose
    // is down, which a restart can't fix.
    let app = Router::new().route("/health", get(shared::health::health_check));
    let listener = shared::server::listen(&config).await;
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    // The consumer starts its last flush at the signal and finishes within its budget.
    shutdown.signalled().await;
    if let Some(consumer) = consumer {
        let _ = tokio::time::timeout(std::time::Duration::from_secs(15), consumer).await;
    }
    server.abort();
}
