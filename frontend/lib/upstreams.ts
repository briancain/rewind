// Upstream addresses for the API proxy in `app/api/svc`. SERVER-ONLY BY DESIGN.
//
// These are deliberately NOT `NEXT_PUBLIC_*`. A `NEXT_PUBLIC_` value is inlined into the client
// bundle, which is exactly what we are moving away from: the browser used to call six public
// per-service hostnames directly, and that cannot work behind an edge-authenticating load balancer,
// because the auth session cookie is scoped to a single host and a cross-origin `fetch` cannot
// follow an identity-provider redirect. The browser now only ever calls this app's own origin.
//
// Defaults are the ports `scripts/dev.sh` starts, so `npm run dev` and the local integration stack
// work with no configuration and exercise the same proxy path the cluster uses. In the cluster,
// `scripts/deploy.sh` sets each of these to the Service's full in-cluster DNS name (the services run
// in other teams' namespaces), so service traffic stays inside the VPC and never traverses the load
// balancer at all.

export const UPSTREAMS = {
  identity: process.env.IDENTITY_URL || "http://localhost:8080",
  catalog: process.env.CATALOG_URL || "http://localhost:8081",
  upload: process.env.UPLOAD_URL || "http://localhost:8082",
  streaming: process.env.STREAMING_URL || "http://localhost:8083",
  social: process.env.SOCIAL_URL || "http://localhost:8084",
  search: process.env.SEARCH_URL || "http://localhost:8085",
  recommendations: process.env.RECOMMENDATIONS_URL || "http://localhost:8088",
} as const;

export type ServiceName = keyof typeof UPSTREAMS;

/**
 * Request headers forwarded upstream, as an allowlist rather than a denylist.
 *
 * `authorization` carries the caller's own session token, which the services authorize against.
 * recommendations is anonymous by design and never gets it. Everything else is dropped on purpose,
 * notably `cookie` (which holds the load balancer's auth session; the services are token-based and
 * have no use for it) and the `x-amzn-oidc-*` headers the load balancer injects. Forwarding
 * credentials a downstream doesn't consume only widens exposure.
 */
export function forwardedRequestHeaders(service: ServiceName): readonly string[] {
  return service === "recommendations"
    ? ["content-type", "accept"]
    : ["authorization", "content-type", "accept"];
}

/**
 * Allowlist guard. The proxy reads the service name out of the request path, so without this it
 * would be a server-side request forgery primitive — any caller could name an arbitrary upstream.
 * Only these keys resolve to an address; anything else is a 404 before any fetch happens.
 *
 * Uses `hasOwnProperty` rather than `in` so inherited `Object.prototype` keys (`constructor`,
 * `toString`, …) can't be smuggled through as service names.
 */
export function isServiceName(value: string): value is ServiceName {
  return Object.prototype.hasOwnProperty.call(UPSTREAMS, value);
}

/**
 * The upstream path for the proxied segments, or `null` if the proxy must refuse it.
 *
 * Refused: `/internal/...`, which every service keeps for calls from other services (identity's
 * session introspection) and which the browser has no business reaching; and `.` or `..`
 * segments, which `fetch` would resolve and could use to climb into `/internal` from another path.
 * Each segment is re-encoded, because Next hands them over decoded and a raw one could alter the
 * upstream path.
 */
export function upstreamPath(segments: readonly string[]): string | null {
  if (segments.some((s) => s === "." || s === "..")) return null;
  if (segments[0] === "internal") return null;
  return segments.map(encodeURIComponent).join("/");
}
