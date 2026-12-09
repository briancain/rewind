//! Listener setup shared by every service: the app listener, plus the metrics listener on its own
//! port so `/metrics` is never reachable through the app port (and so never through the load
//! balancer, which only targets the app port). Also the shutdown signal every service stops on.

use std::net::SocketAddr;
use std::time::Duration;

use tokio::net::TcpListener;
use tokio::sync::watch;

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

/// How long a stopping pod keeps serving after SIGTERM, so callers' proxies and the load balancer
/// stop sending it new requests before it closes its listener.
const ENDPOINT_DRAIN: Duration = Duration::from_secs(5);

/// How long a service with queue workers waits after its HTTP server stops, so the job each worker
/// is on can finish. With the endpoint drain and the event publisher's 10 s, this stays inside the
/// default 30 s termination grace period.
pub const WORKER_GRACE: Duration = Duration::from_secs(12);

/// SIGTERM (or Ctrl-C locally), shared by everything in the process that must stop cleanly. The
/// binary runs as PID 1 in its container, where the kernel ignores a signal with no handler, so
/// without this a pod would serve until the kubelet kills it at the end of its grace period.
#[derive(Clone)]
pub struct Shutdown {
    rx: watch::Receiver<bool>,
}

impl Shutdown {
    /// Start listening for the signal.
    pub fn listen() -> Self {
        let (tx, rx) = watch::channel(false);
        tokio::spawn(async move {
            wait_for_signal().await;
            tracing::info!("shutdown signal received");
            let _ = tx.send(true);
        });
        Self { rx }
    }

    /// Resolves once the signal has arrived.
    pub async fn signalled(&self) {
        let mut rx = self.rx.clone();
        let _ = rx.wait_for(|s| *s).await;
    }

    /// For `axum::serve(..).with_graceful_shutdown(..)`: the signal, then the endpoint drain delay.
    /// In-flight requests then finish before `serve` returns.
    pub fn http(&self) -> impl std::future::Future<Output = ()> + Send + 'static {
        let this = self.clone();
        async move {
            this.signalled().await;
            tokio::time::sleep(ENDPOINT_DRAIN).await;
        }
    }

    /// The raw flag, for background loops (event consumers).
    pub fn receiver(&self) -> watch::Receiver<bool> {
        self.rx.clone()
    }
}

async fn wait_for_signal() {
    #[cfg(unix)]
    {
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("installing the SIGTERM handler");
        tokio::select! {
            _ = term.recv() => {}
            _ = tokio::signal::ctrl_c() => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}
