import { ApiError, serviceUrl, svc } from "@/lib/api";
import { UPSTREAMS, forwardedRequestHeaders, isServiceName, upstreamPath } from "@/lib/upstreams";

describe("api helper", () => {
  // The browser must only ever address this app's own origin: the platform is served from a single
  // authenticated host, and a cross-origin fetch to a per-service hostname could not complete the
  // identity-provider redirect that host would demand.
  it("builds same-origin proxy paths, never absolute service URLs", () => {
    expect(serviceUrl("identity", "/me")).toBe("/api/svc/identity/me");
    expect(serviceUrl("catalog", "/videos/feed")).toBe("/api/svc/catalog/videos/feed");
    expect(serviceUrl("search", "/search?q=test")).toBe("/api/svc/search/search?q=test");
  });

  it("emits no absolute URL for any service", () => {
    for (const service of Object.keys(UPSTREAMS)) {
      expect(serviceUrl(service, "/x")).toMatch(/^\/api\/svc\//);
    }
  });
});

describe("svc errors", () => {
  const realFetch = global.fetch;
  afterEach(() => {
    global.fetch = realFetch;
  });

  it("throws an ApiError carrying the status and body", async () => {
    global.fetch = jest.fn().mockResolvedValue({
      ok: false,
      status: 404,
      statusText: "Not Found",
      text: () => Promise.resolve("video not found"),
    }) as unknown as typeof fetch;
    const err = (await svc("catalog", "/videos/x").catch((e: unknown) => e)) as ApiError;
    expect(err).toBeInstanceOf(ApiError);
    expect(err).toBeInstanceOf(Error);
    expect(err.status).toBe(404);
    expect(err.message).toBe("video not found");
  });

  it("falls back to the status text for an empty body", async () => {
    global.fetch = jest.fn().mockResolvedValue({
      ok: false,
      status: 503,
      statusText: "Service Unavailable",
      text: () => Promise.resolve(""),
    }) as unknown as typeof fetch;
    const err = (await svc("catalog", "/videos/x").catch((e: unknown) => e)) as ApiError;
    expect(err.status).toBe(503);
    expect(err.message).toBe("Service Unavailable");
  });
});

describe("upstream allowlist", () => {
  it("accepts exactly the known services", () => {
    expect(Object.keys(UPSTREAMS).sort()).toEqual([
      "catalog",
      "identity",
      "recommendations",
      "search",
      "social",
      "streaming",
      "upload",
    ]);
  });

  // The proxy takes the service name from the request path, so this guard is what stops it being a
  // server-side request forgery primitive.
  it.each(["", "nope", "http://169.254.169.254", "../identity", "constructor", "toString"])(
    "rejects %p as a service name",
    (candidate) => {
      expect(isServiceName(candidate)).toBe(false);
    }
  );

  it.each([
    [["internal", "introspect"]],
    [["users", "..", "internal", "introspect"]],
    [["."]],
    [["..", ".."]],
  ])("refuses to proxy %p", (segments) => {
    expect(upstreamPath(segments)).toBeNull();
  });

  it("re-encodes the segments it proxies", () => {
    expect(upstreamPath(["videos", "a b", "comments"])).toBe("videos/a%20b/comments");
    expect(upstreamPath(["users", "internal"])).toBe("users/internal");
    expect(upstreamPath([])).toBe("");
  });

  it("never forwards the caller's token to recommendations", () => {
    expect(forwardedRequestHeaders("recommendations")).not.toContain("authorization");
    expect(forwardedRequestHeaders("catalog")).toContain("authorization");
  });

  it("defaults every upstream to a local port so dev and integration runs need no config", () => {
    for (const url of Object.values(UPSTREAMS)) {
      expect(url).toMatch(/^http:\/\/localhost:\d+$/);
    }
  });
});
