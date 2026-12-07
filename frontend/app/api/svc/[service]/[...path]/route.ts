// Same-origin proxy from the browser to the backend services.
//
// Why this exists: the platform is served from a single authenticated host. The browser calls
// `/api/svc/<service>/<path>` on this app's own origin and this handler forwards it to the service
// inside the cluster. That replaces six public per-service hostnames, which could not work behind an
// edge-authenticating load balancer — the auth session cookie is host-scoped, so each hostname would
// need its own interactive login, and a cross-origin `fetch` cannot follow an identity-provider
// redirect to obtain one. It also means the services are no longer publicly reachable at all.
//
// This is a transport hop, not a policy layer: the services still perform their own authorization on
// the caller's bearer token, which is forwarded unchanged.

import { NextRequest } from "next/server";
import { UPSTREAMS, isServiceName } from "@/lib/upstreams";
import { proxyRouteLabel, recordRequest } from "@/lib/metrics";

// Never cache or statically evaluate a proxied API response.
export const dynamic = "force-dynamic";

/**
 * Request headers forwarded upstream, as an allowlist rather than a denylist.
 *
 * `authorization` carries the caller's own session token, which the services authorize against.
 * Everything else is dropped on purpose — notably `cookie` (which holds the load balancer's auth
 * session; the services are token-based and have no use for it) and the `x-amzn-oidc-*` headers the
 * load balancer injects. Forwarding credentials a downstream doesn't consume only widens exposure.
 */
const FORWARDED_REQUEST_HEADERS = ["authorization", "content-type", "accept"] as const;

/** Response headers passed back to the browser. The body's type matters; upstream hop-by-hop and
 *  caching headers do not, and `cache-control` is set explicitly below.
 *
 *  `set-cookie` is forwarded because a service may need to hand the browser a credential — the
 *  content CDN's signed access cookie is issued this way. It is handled separately from the rest,
 *  because a response can legitimately carry several and collapsing them into one header would
 *  silently drop all but the last. */
const FORWARDED_RESPONSE_HEADERS = ["content-type", "content-disposition"] as const;

/** Bounded so a stalled service fails fast instead of holding a frontend worker open indefinitely.
 *  Mirrors the bounded-call stance the Rust services take on their AWS clients. */
const UPSTREAM_TIMEOUT_MS = Number(process.env.PROXY_TIMEOUT_MS) || 15_000;

/** Statuses that must not carry a response body, per the HTTP spec. */
const BODILESS_STATUSES = new Set([204, 205, 304]);

type ProxyContext = { params: Promise<{ service: string; path?: string[] }> };

/** Times every proxied request into the frontend's request-duration histogram. */
async function timedProxy(req: NextRequest, ctx: ProxyContext): Promise<Response> {
  const started = performance.now();
  const { service } = await ctx.params;
  const response = await proxy(req, ctx);
  const route = proxyRouteLabel(isServiceName(service) ? service : null);
  recordRequest(req.method, route, response.status, (performance.now() - started) / 1000);
  return response;
}

async function proxy(req: NextRequest, ctx: ProxyContext): Promise<Response> {
  const { service, path } = await ctx.params;

  if (!isServiceName(service)) {
    return Response.json({ error: "unknown service" }, { status: 404 });
  }

  // Re-encode each segment: Next hands them over decoded, and passing them through raw would let a
  // crafted segment alter the upstream path.
  const suffix = (path ?? []).map(encodeURIComponent).join("/");
  const target = `${UPSTREAMS[service]}/${suffix}${req.nextUrl.search}`;

  const headers = new Headers();
  for (const name of FORWARDED_REQUEST_HEADERS) {
    const value = req.headers.get(name);
    if (value) headers.set(name, value);
  }

  // Buffer rather than stream the request body. Every payload on this path is small JSON — large
  // media never comes through here, because uploads go straight to object storage via presigned
  // URLs — and buffering avoids needing a duplex stream.
  let body: ArrayBuffer | undefined;
  if (req.method !== "GET" && req.method !== "HEAD") {
    const buffered = await req.arrayBuffer();
    if (buffered.byteLength > 0) body = buffered;
  }

  try {
    const upstream = await fetch(target, {
      method: req.method,
      headers,
      body,
      // A redirect is a response to relay, not something to chase on the caller's behalf.
      redirect: "manual",
      cache: "no-store",
      signal: AbortSignal.timeout(UPSTREAM_TIMEOUT_MS),
    });

    const out = new Headers();
    for (const name of FORWARDED_RESPONSE_HEADERS) {
      const value = upstream.headers.get(name);
      if (value) out.set(name, value);
    }
    // Each cookie needs its own header. `getSetCookie` keeps them separate, where `get` would return
    // them joined into one string that the browser then parses as a single malformed cookie.
    for (const cookie of upstream.headers.getSetCookie?.() ?? []) {
      out.append("set-cookie", cookie);
    }
    out.set("cache-control", "no-store");

    return new Response(BODILESS_STATUSES.has(upstream.status) ? null : upstream.body, {
      status: upstream.status,
      headers: out,
    });
  } catch (err) {
    // Flat structured line with `status` at the top level, matching the shape the frontend's other
    // server logs use so it lands where the log metric filters look.
    console.error(
      JSON.stringify({
        level: "error",
        logger: "frontend",
        event: "proxy_error",
        status: 502,
        service,
        message: err instanceof Error ? err.message : String(err),
      })
    );
    return Response.json({ error: "upstream unavailable" }, { status: 502 });
  }
}

export const GET = timedProxy;
export const HEAD = timedProxy;
export const POST = timedProxy;
export const PUT = timedProxy;
export const PATCH = timedProxy;
export const DELETE = timedProxy;
