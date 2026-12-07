// The frontend's metrics listener, on its own port so `/metrics` is never served through the app
// port (and so never through the load balancer, which only targets the app port). Started from
// `instrumentation.ts` in the Node runtime, only when METRICS_PORT is set. Binds BIND_ADDR, which
// defaults to loopback; the cluster sets 0.0.0.0 (pod network only).

import { createServer } from "node:http";
import { metrics } from "./metrics";

export function startMetricsServer(): void {
  const port = Number(process.env.METRICS_PORT);
  if (!Number.isInteger(port) || port <= 0) return;
  const host = process.env.BIND_ADDR || "127.0.0.1";
  const { registry } = metrics();

  createServer(async (req, res) => {
    if (req.method !== "GET" || req.url !== "/metrics") {
      res.writeHead(404).end();
      return;
    }
    try {
      const body = await registry.metrics();
      res.writeHead(200, { "content-type": registry.contentType }).end(body);
    } catch {
      res.writeHead(500).end();
    }
  }).listen(port, host, () => {
    console.log(JSON.stringify({ level: "info", logger: "frontend", message: `metrics listening on ${host}:${port}` }));
  });
}
