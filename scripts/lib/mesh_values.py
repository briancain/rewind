#!/usr/bin/env python3
"""Istio values for one workload's helm/rewind-service release (docs/DESIGN.md §10.18).

The calls between Rewind's services are listed once, here: identity's INTROSPECT_ALLOWED_CALLERS
(deploy.sh) and every service's mesh ALLOW policy come from CALLERS below, so the two lists can't
drift. A caller is a workload name; it resolves to <namespace>/<service account> through the env
root's service_namespaces output (each release runs as a service account named after it).

Usage: mesh_values.py <workload>, with TF_OUT (terraform output -json), MESH_MTLS and
MESH_AUTHZ_DRY_RUN in the environment. Prints JSON (valid YAML) for helm -f.
"""
import json
import os
import sys

# Services that check sessions with identity.
INTROSPECT_CALLERS = ["video-catalog", "social", "upload", "streaming"]

# The frontend proxies browser calls to every backend; the canary checks every backend. Neither may
# reach identity's /internal/ paths. fortio is the load-test Job (monitoring/fortio) used to measure
# latency and to check retries and ejections; it may call only the routes it measures.
EDGE = ["frontend", "canary"]
CALLERS = {
    "identity": [
        {"sources": INTROSPECT_CALLERS, "methods": ["POST"], "paths": ["/internal/introspect"]},
        {"sources": EDGE, "notPaths": ["/internal/*"]},
        {"sources": ["video-catalog", "fortio"], "methods": ["GET"], "paths": ["/users"]},
    ],
    "video-catalog": [
        {"sources": EDGE},
        {"sources": ["fortio"], "methods": ["GET"], "paths": ["/videos/feed"]},
        # Anonymous reads only: the batch check, channel listings and the feed.
        {"sources": ["recommendations"], "methods": ["GET"], "paths": ["/videos", "/videos/feed"]},
    ],
    "recommendations": [
        {"sources": EDGE},
        {"sources": ["fortio"], "methods": ["GET"], "paths": ["/recommendations"]},
    ],
    "social": [
        {"sources": EDGE},
        {"sources": ["video-catalog", "recommendations", "fortio"], "methods": ["GET"], "paths": ["/stats"]},
        {"sources": ["fortio"], "methods": ["GET"], "paths": ["/history"]},
    ],
    "upload": [{"sources": EDGE}],
    "streaming": [{"sources": EDGE}],
    "search": [{"sources": EDGE}],
    # Queue workers: only Prometheus reaches them (metricsCallers).
    "transcode": [],
    "delete-cleanup": [],
    "analytics-ingest": [],
    # Reached only by the load balancer, in plaintext (plaintextPorts below).
    "frontend": [],
}

# Read calls between services that the mesh retries once, inside the callers' 300 ms timeout.
# The retry covers fast failures (connection refused or reset). Each try gets the whole 290 ms:
# the hourly canary saw a first call between services take more than 140 ms, and a shorter
# per-try timeout cut both tries and served the feed degraded.
RETRY = {"attempts": 1, "perTryTimeout": "290ms", "timeout": "290ms"}
RETRY_ROUTES = {
    "identity": [
        {"name": "introspect", "method": "POST", "path": "/internal/introspect", **RETRY},
        {"name": "users", "method": "GET", "path": "/users", **RETRY},
    ],
    "social": [{"name": "stats", "method": "GET", "path": "/stats", **RETRY}],
    # Only the batch check (`?ids=`): channel listings and the full catalog keep no timeout.
    "video-catalog": [
        {"name": "ids", "method": "GET", "path": "/videos", "queryParams": {"ids": {"regex": ".+"}}, **RETRY},
    ],
    # One try for a whole answer, above its own 1 s deadline on a cache miss.
    "recommendations": [
        {"name": "recommendations", "method": "GET", "path": "/recommendations",
         "attempts": 1, "perTryTimeout": "1.2s", "timeout": "1.2s"},
    ],
}


def main() -> None:
    tf = json.loads(os.environ["TF_OUT"])
    namespaces = tf["service_namespaces"]["value"]

    def identity(workload: str) -> str:
        if workload == "fortio":
            return f"{namespaces['canary']}/fortio"
        return f"{namespaces[workload]}/{workload}"

    if sys.argv[1:] == ["--introspect-callers"]:
        print(",".join(identity(w) for w in INTROSPECT_CALLERS))
        return

    workload = sys.argv[1]
    if workload not in CALLERS:
        sys.exit(f"mesh_values.py: no caller list for {workload}")
    values = {
        "enabled": True,
        "mtls": os.environ.get("MESH_MTLS", "STRICT"),
        "dryRun": os.environ.get("MESH_AUTHZ_DRY_RUN", "false") == "true",
        "callers": [
            {**rule, "sources": [identity(w) for w in rule["sources"]]} for rule in CALLERS[workload]
        ],
        "metricsCallers": [f"{namespaces['kube-prometheus-stack']}/kps-prometheus"],
        "retryRoutes": RETRY_ROUTES.get(workload, []),
    }
    if workload == "frontend":
        values["plaintextPorts"] = [3000]
        values["plaintextSources"] = tf["public_subnet_cidrs"]["value"]
    print(json.dumps({"mesh": values}, indent=2))


if __name__ == "__main__":
    main()
