// Prometheus metrics for the frontend: Node process metrics plus the request duration of the
// `/api/svc` proxy, under the same name and labels the Rust services use
// (`http_server_request_duration_seconds`, OpenTelemetry semantic-convention names).
//
// The registry lives on `globalThis` because Next.js bundles instrumentation and route handlers
// separately, so a module-level registry would be a different object in each and the metrics
// listener would never see the proxy's samples.

import { Histogram, Registry, collectDefaultMetrics } from "prom-client";

/** OpenTelemetry's default buckets for `http.server.request.duration`, in seconds. */
const DURATION_BUCKETS = [0.005, 0.01, 0.025, 0.05, 0.075, 0.1, 0.25, 0.5, 0.75, 1, 2.5, 5, 7.5, 10];

const STANDARD_METHODS = new Set(["GET", "HEAD", "POST", "PUT", "DELETE", "CONNECT", "OPTIONS", "TRACE", "PATCH"]);

type FrontendMetrics = { registry: Registry; requestDuration: Histogram<string> };

const GLOBAL_KEY = Symbol.for("rewind.frontend.metrics");

export function metrics(): FrontendMetrics {
  const g = globalThis as unknown as Record<symbol, FrontendMetrics | undefined>;
  let m = g[GLOBAL_KEY];
  if (!m) {
    const registry = new Registry();
    collectDefaultMetrics({ register: registry });
    const requestDuration = new Histogram({
      name: "http_server_request_duration_seconds",
      help: "Duration of HTTP server requests",
      labelNames: ["http_request_method", "http_route", "http_response_status_code"],
      buckets: DURATION_BUCKETS,
      registers: [registry],
    });
    m = { registry, requestDuration };
    g[GLOBAL_KEY] = m;
  }
  return m;
}

/** Method label: standard methods as-is, anything else as `_OTHER`, so labels stay bounded. */
export function methodLabel(method: string): string {
  const upper = method.toUpperCase();
  return STANDARD_METHODS.has(upper) ? upper : "_OTHER";
}

/** Route label for the proxy: one per known service, one shared label for anything else. */
export function proxyRouteLabel(service: string | null): string {
  return service ? `/api/svc/${service}` : "/api/svc/[service]";
}

export function recordRequest(method: string, route: string, status: number, seconds: number): void {
  metrics()
    .requestDuration.labels({
      http_request_method: methodLabel(method),
      http_route: route,
      http_response_status_code: String(status),
    })
    .observe(seconds);
}
