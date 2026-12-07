//! Listener setup shared by every service: the app listener, plus the metrics listener on its own
//! port so `/metrics` is never reachable through the app port (and so never through the load
//! balancer, which only targets the app port).

use std::net::SocketAddr;

use tokio::net::TcpListener;

use crate::config::ServiceConfig;

/// Bind the app listener and, when `METRICS_PORT` is set, start the metrics listener in the
/// background. Panics if either port can't be bound, so a misconfigured pod fails fast.
pub async fn listen(config: &ServiceConfig) -> TcpListener {
    if let Some(port) = config.metrics_port {
        let addr = SocketAddr::new(config.bind_addr, port);
        let listener = TcpListener::bind(addr)
            .await
            .unwrap_or_else(|e| panic!("binding metrics listener on {addr}: {e}"));
        tracing::info!("metrics listening on {}", addr);
        tokio::spawn(async move {
            if let Err(e) = axum::serve(listener, crate::metrics::router()).await {
                tracing::error!(error = %e, "metrics listener stopped");
            }
        });
    }

    let addr = SocketAddr::new(config.bind_addr, config.port);
    let listener = TcpListener::bind(addr)
        .await
        .unwrap_or_else(|e| panic!("binding listener on {addr}: {e}"));
    tracing::info!("listening on {}", addr);
    listener
}
