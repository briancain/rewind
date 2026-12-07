/**
 * @jest-environment node
 */
import { methodLabel, metrics, proxyRouteLabel, recordRequest } from "@/lib/metrics";

describe("frontend metrics", () => {
  it("keeps standard methods and collapses the rest", () => {
    expect(methodLabel("get")).toBe("GET");
    expect(methodLabel("PROPFIND")).toBe("_OTHER");
  });

  it("labels the proxy by service, and unknown services together", () => {
    expect(proxyRouteLabel("identity")).toBe("/api/svc/identity");
    expect(proxyRouteLabel(null)).toBe("/api/svc/[service]");
  });

  it("records a request in the shared registry", async () => {
    recordRequest("GET", "/api/svc/identity", 200, 0.04);
    const text = await metrics().registry.metrics();
    expect(text).toContain("# TYPE http_server_request_duration_seconds histogram");
    expect(text).toContain('http_route="/api/svc/identity"');
    expect(text).toContain('http_response_status_code="200"');
  });

  it("returns the same registry on every call", () => {
    expect(metrics()).toBe(metrics());
  });
});
