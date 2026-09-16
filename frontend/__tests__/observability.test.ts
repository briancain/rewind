import fs from "fs";
import path from "path";
import {
  KNOWN_ROUTES,
  buildNotFoundLogRecord,
  clientIpFromXff,
  isKnownRoute,
} from "@/lib/observability";

describe("clientIpFromXff", () => {
  it("takes the LAST entry — the ALB appends the peer it observed", () => {
    // Earlier entries are caller-supplied; trusting the leftmost would let a client forge its source.
    expect(clientIpFromXff("1.2.3.4, 34.140.82.1")).toBe("34.140.82.1");
  });

  it("handles a single entry", () => {
    expect(clientIpFromXff("34.140.82.1")).toBe("34.140.82.1");
  });

  it("falls back to unknown when the header is absent or empty", () => {
    expect(clientIpFromXff(null)).toBe("unknown");
    expect(clientIpFromXff("")).toBe("unknown");
    expect(clientIpFromXff("  ,  ")).toBe("unknown");
  });
});

describe("isKnownRoute", () => {
  it.each(["/", "/login", "/register", "/search", "/surf", "/upload", "/account", "/history"])(
    "treats the static route %s as known",
    (p) => {
      expect(isKnownRoute(p)).toBe(true);
    }
  );

  it("matches dynamic segments", () => {
    expect(isKnownRoute("/watch/abc-123")).toBe(true);
    expect(isKnownRoute("/channel/some-user")).toBe(true);
  });

  it("rejects extra segments beyond a dynamic route", () => {
    expect(isKnownRoute("/watch/abc/extra")).toBe(false);
  });

  // The API proxy is variable-depth, so the matcher can't be a plain segment-count comparison.
  it("matches a catch-all route at any depth", () => {
    expect(isKnownRoute("/api/svc/identity/me")).toBe(true);
    expect(isKnownRoute("/api/svc/social/videos/abc-123/stats")).toBe(true);
    expect(isKnownRoute("/api/svc/catalog/videos/a/b/c/d/e")).toBe(true);
  });

  it("requires at least one segment for a required catch-all", () => {
    // Next's `[...path]` (as opposed to `[[...path]]`) does not match zero segments.
    expect(isKnownRoute("/api/svc/identity")).toBe(false);
    expect(isKnownRoute("/api/svc")).toBe(false);
  });

  it("ignores a trailing slash so Next's redirect isn't logged as a 404", () => {
    expect(isKnownRoute("/login/")).toBe(true);
  });

  it("treats public files and the favicon as known", () => {
    expect(isKnownRoute("/favicon.ico")).toBe(true);
    expect(isKnownRoute("/next.svg")).toBe(true);
  });

  it("treats framework internals as known so they aren't logged as 404s", () => {
    expect(isKnownRoute("/_next/webpack-hmr")).toBe(true);
    expect(isKnownRoute("/_next/data/build/x.json")).toBe(true);
  });

  it.each([
    "/wp-login.php",
    "/index.php",
    "/.env",
    "/.git/config",
    "/actuator/env",
    "/owa/auth/logon.aspx",
    "/nope",
  ])("flags scanner probe %s as unknown", (p) => {
    expect(isKnownRoute(p)).toBe(false);
  });

  it("is case-sensitive, matching Next's routing", () => {
    expect(isKnownRoute("/Login")).toBe(false);
  });
});

describe("buildNotFoundLogRecord", () => {
  it("emits status 404 at the top level for the frontend-404 metric filter", () => {
    const rec = buildNotFoundLogRecord({
      path: "/wp-login.php",
      clientIp: "34.140.82.1",
      userAgent: "scanner/1.0",
    });
    expect(rec.status).toBe(404);
    expect(rec.logger).toBe("frontend");
    expect(rec.event).toBe("not_found");
    expect(rec.path).toBe("/wp-login.php");
    expect(rec.client_ip).toBe("34.140.82.1");
  });

  it("truncates attacker-controlled fields so log volume stays bounded", () => {
    const rec = buildNotFoundLogRecord({
      path: "/" + "a".repeat(5000),
      userAgent: "u".repeat(5000),
    });
    expect(rec.path).toHaveLength(256);
    expect(rec.user_agent).toHaveLength(200);
  });

  it("defaults a missing client IP to unknown", () => {
    expect(buildNotFoundLogRecord({ path: "/x" }).client_ip).toBe("unknown");
  });
});

// Drift guard: KNOWN_ROUTES is a hand-maintained mirror of the App Router tree, so a new route that
// isn't added here would be logged as a 404 while returning 200, silently inflating vuln-scan-404.
// Walk app/ and require the two to agree.
describe("KNOWN_ROUTES matches the app/ directory", () => {
  const appDir = path.join(__dirname, "..", "app");

  function discoverRoutes(dir: string, prefix = ""): string[] {
    const found: string[] = [];
    const entries = fs.readdirSync(dir, { withFileTypes: true });

    const isRouteFile = entries.some(
      (e) => e.isFile() && /^(page|route)\.(tsx?|jsx?)$/.test(e.name)
    );
    if (isRouteFile) found.push(prefix === "" ? "/" : prefix);

    for (const entry of entries) {
      if (!entry.isDirectory()) continue;
      // Route groups `(x)` don't add a path segment; private folders `_x` aren't routable.
      if (entry.name.startsWith("_")) continue;
      const segment = entry.name.startsWith("(") ? "" : `/${entry.name}`;
      found.push(...discoverRoutes(path.join(dir, entry.name), `${prefix}${segment}`));
    }
    return found;
  }

  it("declares every route found on disk, and no extras", () => {
    const onDisk = discoverRoutes(appDir).sort();
    expect(onDisk.length).toBeGreaterThan(0);
    expect([...KNOWN_ROUTES].sort()).toEqual(onDisk);
  });
});
