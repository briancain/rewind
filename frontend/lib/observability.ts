// Pure helpers for the frontend's structured server logs. Kept free of Next APIs so they unit-test
// without a request; the I/O (reading headers, writing the line) stays at the edge in not-found.tsx.

/** Cap attacker-controlled strings so a scanner can't inflate log volume via long URLs/headers. */
function truncate(value: string | null | undefined, max: number): string | null {
  if (!value) return null;
  return value.length > max ? value.slice(0, max) : value;
}

/**
 * Client IP from an X-Forwarded-For chain. Reads the LAST entry: the ALB appends the peer address
 * it observed (`xff_header_processing.mode = append`), so every earlier entry is caller-supplied and
 * forgeable. Matches the Rust `shared::middleware` convention.
 */
export function clientIpFromXff(xff: string | null | undefined): string {
  if (!xff) return "unknown";
  const parts = xff
    .split(",")
    .map((p) => p.trim())
    .filter((p) => p.length > 0);
  return parts.length > 0 ? parts[parts.length - 1] : "unknown";
}

/**
 * Every route this app serves, as App Router patterns (`[x]` = dynamic segment). Used to decide
 * whether a request will 404, since Proxy runs before routing and can't see the response status.
 * `__tests__/observability.test.ts` walks `app/` and fails if this drifts from the real routes.
 */
export const KNOWN_ROUTES = [
  "/",
  "/account",
  "/api/health",
  "/api/playback-error",
  "/api/svc/[service]/[...path]",
  "/channel/[id]",
  "/health",
  "/history",
  "/login",
  "/register",
  "/search",
  "/surf",
  "/upload",
  "/watch/[id]",
] as const;

/** Files served straight from `public/` (plus the favicon), which are routable but not routes. */
const PUBLIC_FILES = new Set([
  "/favicon.ico",
  "/file.svg",
  "/globe.svg",
  "/next.svg",
  "/vercel.svg",
  "/window.svg",
]);

function segments(path: string): string[] {
  return path === "/" ? [] : path.slice(1).split("/");
}

/** Drop a trailing slash so `/login/` (which Next redirects) isn't misread as unknown. */
function normalize(pathname: string): string {
  if (pathname.length > 1 && pathname.endsWith("/")) return pathname.slice(0, -1);
  return pathname;
}

/**
 * Match one App Router pattern against a request's segments.
 *
 * Three kinds of segment: a literal, a dynamic `[x]` matching exactly one, and a catch-all
 * `[...x]` matching all remaining segments (Next requires at least one; the `[[...x]]` optional
 * form matches zero or more). The catch-all case is why this can't be a plain length-equality
 * check — the API proxy route is variable-depth.
 */
function matchesRoute(routeParts: string[], parts: string[]): boolean {
  for (let i = 0; i < routeParts.length; i++) {
    const routePart = routeParts[i];

    if (routePart.startsWith("[...") || routePart.startsWith("[[...")) {
      // Consumes everything left. Optional form also matches nothing.
      return routePart.startsWith("[[") ? true : parts.length > i;
    }
    if (i >= parts.length) return false;
    if (routePart.startsWith("[")) {
      if (parts[i].length === 0) return false;
    } else if (routePart !== parts[i]) {
      return false;
    }
  }
  return parts.length === routeParts.length;
}

/** True if `pathname` will be served by a route or public file — i.e. will NOT 404. */
export function isKnownRoute(pathname: string): boolean {
  const path = normalize(pathname);
  // Framework internals (RSC payloads, HMR) are never app routes; the proxy matcher already skips
  // _next/static and _next/image, so this covers the rest rather than logging them as 404s.
  if (path === "/_next" || path.startsWith("/_next/")) return true;
  if (PUBLIC_FILES.has(path)) return true;

  const parts = segments(path);
  return KNOWN_ROUTES.some((route) => matchesRoute(segments(route), parts));
}

export type NotFoundLogRecord = {
  level: "warn";
  logger: "frontend";
  event: "not_found";
  status: 404;
  path: string | null;
  client_ip: string;
  user_agent: string | null;
};

/**
 * One flat record per frontend 404, with `status` at the top level so it lands at
 * `$.log_processed.status` for the `frontend-404` metric filter (which feeds `vuln-scan-404`).
 * Matches the shape used by instrumentation.ts and the playback-error route.
 */
export function buildNotFoundLogRecord(input: {
  path?: string | null;
  clientIp?: string | null;
  userAgent?: string | null;
}): NotFoundLogRecord {
  return {
    level: "warn",
    logger: "frontend",
    event: "not_found",
    status: 404,
    path: truncate(input.path, 256),
    client_ip: input.clientIp || "unknown",
    user_agent: truncate(input.userAgent, 200),
  };
}
