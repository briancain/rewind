use std::net::{IpAddr, Ipv4Addr};

use serde::Deserialize;

#[derive(Debug, Deserialize)]
pub struct ServiceConfig {
    pub port: u16,
    /// Address the listeners bind to. Defaults to loopback so a service started on a laptop isn't
    /// reachable from the network; the cluster sets `BIND_ADDR=0.0.0.0` (pod network only).
    pub bind_addr: IpAddr,
    /// Port for the Prometheus metrics listener. Off unless `METRICS_PORT` is set, so several
    /// services started side by side on one host don't fight over it.
    pub metrics_port: Option<u16>,
    pub service_name: String,
    pub dynamodb_endpoint: Option<String>,
}

impl ServiceConfig {
    pub fn from_env(service_name: &str) -> Self {
        Self {
            port: std::env::var("PORT")
                .unwrap_or_else(|_| "3000".to_string())
                .parse()
                .expect("PORT must be a number"),
            bind_addr: std::env::var("BIND_ADDR")
                .map(|v| v.parse().expect("BIND_ADDR must be an IP address"))
                .unwrap_or(IpAddr::V4(Ipv4Addr::LOCALHOST)),
            metrics_port: std::env::var("METRICS_PORT")
                .ok()
                .map(|v| v.parse().expect("METRICS_PORT must be a number")),
            service_name: service_name.to_string(),
            dynamodb_endpoint: std::env::var("DYNAMODB_ENDPOINT").ok(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    // `from_env` reads process-global env vars (PORT, DYNAMODB_ENDPOINT), which are shared across
    // all test threads. Serialize the env-mutating tests with a lock so they are parallel-safe and
    // don't depend on `--test-threads=1`. (`unwrap_or_else(into_inner)` tolerates a poisoned lock
    // from an earlier panicking test so it doesn't cascade and hide the real failure.)
    static ENV_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn from_env_defaults() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        std::env::remove_var("PORT");
        std::env::remove_var("DYNAMODB_ENDPOINT");
        std::env::remove_var("BIND_ADDR");
        std::env::remove_var("METRICS_PORT");
        let config = ServiceConfig::from_env("test-svc");
        assert_eq!(config.port, 3000);
        assert_eq!(config.bind_addr, IpAddr::V4(Ipv4Addr::LOCALHOST));
        assert!(config.metrics_port.is_none());
        assert_eq!(config.service_name, "test-svc");
        assert!(config.dynamodb_endpoint.is_none());
    }

    #[test]
    fn from_env_custom_port() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        std::env::set_var("PORT", "8080");
        let config = ServiceConfig::from_env("identity");
        assert_eq!(config.port, 8080);
        std::env::remove_var("PORT");
    }

    #[test]
    fn from_env_bind_addr_and_metrics_port() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        std::env::set_var("BIND_ADDR", "0.0.0.0");
        std::env::set_var("METRICS_PORT", "9102");
        let config = ServiceConfig::from_env("svc");
        std::env::remove_var("BIND_ADDR");
        std::env::remove_var("METRICS_PORT");
        assert_eq!(config.bind_addr, IpAddr::V4(Ipv4Addr::UNSPECIFIED));
        assert_eq!(config.metrics_port, Some(9102));
    }

    #[test]
    fn from_env_rejects_an_empty_bind_addr() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        std::env::set_var("BIND_ADDR", "");
        let result = std::panic::catch_unwind(|| ServiceConfig::from_env("svc"));
        std::env::remove_var("BIND_ADDR");
        assert!(result.is_err());
    }

    #[test]
    fn from_env_with_dynamo_endpoint() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        std::env::set_var("DYNAMODB_ENDPOINT", "http://localhost:8000");
        let config = ServiceConfig::from_env("svc");
        assert_eq!(config.dynamodb_endpoint.unwrap(), "http://localhost:8000");
        std::env::remove_var("DYNAMODB_ENDPOINT");
    }
}
