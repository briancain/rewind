# Rewind Service

Brian Cain 2026

Video streaming platform — YouTube/Netflix hybrid built with Rust microservices and Next.js.

## Architecture

- **Backend:** 9 Rust crates on EKS — 6 request-serving microservices (identity, video-catalog, upload, streaming, social, search), 2 queue-driven workers (`transcode`, which orchestrates MediaConvert, and `delete-cleanup`, the cascade-delete worker — both expose only `/health`), and a `canary` integration-test workload
- **Frontend:** Next.js + TypeScript + Tailwind CSS
- **Infrastructure:** AWS (EKS, DynamoDB, S3, SQS, EventBridge Pipes, MediaConvert, OpenSearch, CloudFront, CloudWatch)
- **Multi-region:** Active/active across us-west-2 + us-east-2 — **live** (DynamoDB Global Tables, bidirectional S3 CRR, CloudFront origin group, Route 53 latency + health-check failover)

See [docs/DESIGN.md](docs/DESIGN.md) for architecture decisions, and [docs/TASKS.md](docs/TASKS.md) for the backlog.
[docs/architecture.md](docs/architecture.md) has the system diagram, drawn with the official AWS
icons, and how to redraw it.

## Local Development

**Prerequisites:** Finch (or Docker), Rust, Node.js 22+, AWS CLI, ffmpeg

The Rust version is pinned in `services/rust-toolchain.toml` (CI and the image builds use the same
one). Install it once with `cd services && rustup toolchain install`.

```bash
# Start everything (infra, backend, frontend) in one command:
./scripts/dev.sh

# Open http://localhost:3000
# Press Ctrl+C to stop services (containers stay running for fast restart)

# Full teardown (including containers):
./scripts/local-stop.sh
```

`dev.sh` handles: Finch containers → readiness checks → DynamoDB tables/S3 buckets/SQS queues → Rust build → the 7 locally-run backend services → Next.js frontend. Logs are color-coded per service. (`delete-cleanup` and `canary` are cloud-only and aren't started locally.)

**Note:** Registration requires an invite code. Generate one locally:
```bash
./scripts/invite.sh
```

**Seed local content.** To exercise browse / surf / watch without uploading through the UI, seed the
local stack from the `testdata` catalog (uploads the source videos to LocalStack S3, generates
thumbnails via ffmpeg, and writes the catalog + channel rows):
```bash
./scripts/seed-local.sh
```
Source videos are git-ignored — see [`testdata/README.md`](testdata/README.md). `dev.sh` creates the
tables/buckets/queues for you, but `./scripts/local-setup.sh` does it standalone if you only want the
data plane up (`finch compose up -d dynamodb-local localstack`).

**Services (local ports):**

| Service | Port | Notes |
|---------|------|-------|
| identity | 8080 | SES disabled locally |
| video-catalog | 8081 | |
| upload | 8082 | Presigned URLs via LocalStack S3 |
| streaming | 8083 | Presigns video/thumbnail from LocalStack |
| social | 8084 | |
| search | 8085 | OpenSearch on :9200 |
| transcode | 8086 | Local: copies raw→videos bucket + ffmpeg thumbnail. Cloud: AWS MediaConvert |
| frontend | 3000 | Next.js dev server |

## Deployment

**Prerequisites:** Finch, Helm, kubectl, Terraform ≥ 1.5, AWS CLI with `rewind` profile configured

**Quick version (existing infra):**

```bash
./scripts/deploy.sh [TAG]
```

**Check platform health:**

```bash
./scripts/status.sh                 # us-west-2 (default)
REGION=us-east-2 ./scripts/status.sh
```

**Deploy a single service (fast iteration):**

```bash
# Read terraform outputs once
TF_OUT=$(cd infra/environments/dev/us-west-2 && terraform output -json)
tf() { echo "$TF_OUT" | python3 -c "import sys,json; print(json.load(sys.stdin)$1)"; }

# Build, push, and deploy one service (e.g. transcode)
SERVICE=transcode
TAG=$(git rev-parse --short HEAD)
REPO=$(tf "['ecr_repository_urls']['value']['$SERVICE']")
NAMESPACE=$(tf "['service_namespaces']['value']['$SERVICE']")   # each team has its own namespace

finch build --build-arg SERVICE_NAME=$SERVICE -t "${REPO}:${TAG}" -f docker/Dockerfile .
finch push "${REPO}:${TAG}"
helm upgrade $SERVICE helm/rewind-service -f helm/values/${SERVICE}.yaml \
  --namespace "$NAMESPACE" --set image.repository="$REPO" --set image.tag="$TAG" \
  --set serviceAccount.roleArn="$(tf "['service_role_arns']['value']['$SERVICE']")" \
  [--set "env[N].name=...,env[N].value=..." as needed] \
  --wait --timeout 120s
```

For frontend, use `docker/Dockerfile.frontend` with `--build-arg NEXT_PUBLIC_*` flags (see deploy.sh).

**Forking this project (first-time tfvars):**

Account/personal values are not committed — each Terraform root reads them from a gitignored
`terraform.tfvars`. Before the first apply, copy the example in each root and set your own values:

```bash
cp infra/global/terraform.tfvars.example                  infra/global/terraform.tfvars
cp infra/environments/dev/us-west-2/terraform.tfvars.example infra/environments/dev/us-west-2/terraform.tfvars
cp infra/environments/dev/us-east-2/terraform.tfvars.example infra/environments/dev/us-east-2/terraform.tfvars
# edit each: `domain` (global), `admin_role_arn` + `alert_email` (env roots)
```

> **Known gap (forks):** the Terraform `backend "s3"` blocks still hardcode the state bucket
> (`rewind-terraform-state`), lock table, and `rewind` AWS profile. Backend blocks can't take
> variables, and the bucket name is globally unique, so a fork must change those by hand for now —
> tracked in `docs/TASKS.md` (partial-backend-config cleanup). The `rewind` project-name prefix and
> profile default are intentionally kept.

**Fresh start (new account/from scratch):**

Terraform roots apply in dependency order — each reads the previous ones' state:

```bash
# 1. Bootstrap Terraform state backend
cd infra/bootstrap && terraform init && terraform apply

# 2. DNS + TLS certificate
cd infra/global && terraform init && terraform apply
# → Then add NS delegation in your parent account (see infra/global/README.md)

# 3. DynamoDB tables — the region-neutral stack that OWNS all 11 tables (the Global Table origin).
#    Only depends on bootstrap, but must precede BOTH regional envs: us-west-2 reads the table ARNs
#    from this stack's state, while us-east-2 derives its region-qualified replica ARNs by convention
#    and looks its local replica up live — so that region's EventBridge Pipes can't resolve their
#    stream until the replica exists. `replica_regions` defaults to [] (single-region) — set it for
#    active/active.
cd infra/data && terraform init && terraform apply -var 'replica_regions=["us-east-2"]'

# 4. Primary region (VPC, EKS, ECR, S3, SQS, OpenSearch, IRSA, WAF, alarms, Ingress + DNS)
cd infra/environments/dev/us-west-2 && terraform init && terraform apply
# → Fresh deploys are multi-pass: the k8s provider needs the cluster to exist, and the latency
#   DNS records need the ALB (created by the Ingress). End on a full `terraform apply` so that
#   ALL outputs are written before the deploy step (deploy.sh reads them; a -target apply won't
#   write them). See infra/environments/dev/us-west-2/README.md.

# 5. Build, push, deploy: all services + the two reconcile CronJobs + frontend + canary
./scripts/deploy.sh                    # REGION defaults to us-west-2
./scripts/reindex.sh                   # seed this region's OpenSearch index

# 6. Second region — same modules, same multi-pass shape as step 4
cd infra/environments/dev/us-east-2 && terraform init && terraform apply
REGION=us-east-2 ./scripts/deploy.sh
REGION=us-east-2 ./scripts/reindex.sh
# → Objects that predate the new region's CRR rule need a one-time backfill:
#   ./scripts/backfill-replication.sh

# 7. Content CDN — CloudFront over the videos buckets + cdn.<domain> DNS. `secondary_region`
#    defaults to "" (single origin); set it to add the failover origin group.
cd infra/cdn && terraform init && terraform apply -var 'secondary_region=us-east-2'

# 8. Global multi-region CloudWatch dashboard (account-global, so owned once here).
#    Applies last — it reads each region's env state for the ALB dimension.
cd infra/observability && terraform init && terraform apply
```

`deploy.sh` reads all resource values (ECR URLs, table names, bucket names, queue URLs, IAM role ARNs, domain) from Terraform outputs at runtime — nothing is hardcoded. Select the target region with the `REGION` env var (default `us-west-2`), e.g. `REGION=us-east-2 ./scripts/deploy.sh`.

**Detailed guides:**
- [`infra/global/README.md`](infra/global/README.md) — DNS hosted zone + ACM cert setup
- [`infra/environments/dev/us-west-2/README.md`](infra/environments/dev/us-west-2/README.md) — Full environment provisioning
- [`infra/observability/README.md`](infra/observability/README.md) — Why the dashboard is a global stack

**Infrastructure layout:**

```
infra/
├── bootstrap/              # S3 state bucket + DynamoDB lock table (apply first)
├── modules/
│   ├── vpc/                # VPC, subnets, NAT, VPC endpoints
│   ├── eks/                # EKS Auto Mode cluster, IAM roles, OIDC provider
│   ├── ecr/                # Container registries per service
│   ├── global-data/        # DynamoDB tables + Global Table replicas
│   ├── regional-data/      # S3, SQS, OpenSearch, MediaConvert, EventBridge Pipes (per region)
│   ├── irsa/               # Per-service IAM roles for pod-level AWS access
│   ├── waf/                # Regional WAFv2 web ACL for the ALB (rate limit + managed rules)
│   ├── observability/      # Regional CloudWatch alarms + SNS email alerts
│   └── monitoring/         # In-cluster Prometheus, Alertmanager and Grafana (kube-prometheus-stack)
├── data/                   # Region-neutral root: OWNS the DynamoDB tables (Global Table origin)
├── environments/
│   └── dev/                # Per-region roots: us-west-2 (primary) + us-east-2 (active/active)
├── cdn/                    # Global CloudFront origin group over both regions' videos buckets
├── observability/          # Global multi-region CloudWatch dashboard
└── global/                 # DNS hosted zone + ACM cert (region-agnostic)
```

**Naming convention:** DynamoDB tables + regional resources (EKS cluster, OpenSearch, SQS) use a
region-free prefix (`rewind-dev-*`) — tables because Global Table replicas share one name, regional
resources because they live in separate per-region namespaces. IAM roles (account-global) are
region-qualified (`rewind-dev-us-west-2-*`) so a second region's roles don't collide.

**Known gaps:**
- NS delegation from parent hosted zone is a manual step. See `infra/global/README.md`.
- No automated CD yet — deploys run from a laptop via `deploy.sh`. (CI does run on every push — see [Continuous Integration](#continuous-integration).)

## Operational scripts

| Script | Purpose |
|--------|---------|
| `scripts/status.sh` | Platform health snapshot (`REGION` selects the region) |
| `scripts/invite.sh` | Generate registration invite codes |
| `scripts/reindex.sh` | Seed/rebuild the OpenSearch index (in-cluster Job) |
| `scripts/canary.sh` | Integration canary: `setup` / `shallow` / `deep` / `enable` / `disable` (shallow runs hourly, deep daily) |
| `scripts/redrive-transcode.sh` | Manually re-drive a video stranded in `processing` — the operator response to the `transcode-stuck-processing` alarm (the reconciler is detect + alarm only). Run it from the region that owns the raw upload |
| `scripts/backfill-replication.sh` | One-time S3 Batch Replication job to seed objects that predate a new region's CRR rule |
| `scripts/admin-reset-password.sh` | Break-glass password reset |

## Observability

A global multi-region CloudWatch dashboard and per-region alarms (infra health, customer experience, search-index sync, cascade cleanup, replication, and the canary) route to an SNS email topic; container logs ship via the CloudWatch Observability addon. The [canary](docs/DESIGN.md) validates the live user journey end-to-end — the shallow tier runs on schedule in both regions (staggered), and the deep tier once a day.

### Prometheus and Grafana

Each cluster runs its own Prometheus (two replicas), Alertmanager and Grafana in the `monitoring` namespace. None of them is exposed outside the cluster; reach them with a port-forward, which listens on `127.0.0.1` only:

```bash
kubectl -n monitoring port-forward svc/kube-prometheus-stack-grafana 3001:80   # Grafana: http://127.0.0.1:3001
kubectl -n monitoring get secret kube-prometheus-stack-grafana \
  -o jsonpath='{.data.admin-password}' | base64 -d; echo                     # user: admin
kubectl -n monitoring port-forward svc/kps-prometheus 9090:9090               # Prometheus
kubectl -n monitoring port-forward svc/kps-alertmanager 9093:9093             # Alertmanager
```

The **Rewind services** dashboard shows request rate, 5xx ratio and latency per service and route, and queue processing per SQS consumer. Every service serves its metrics on port 9102, separate from its app port.

### Valkey (cache)

Each cluster runs Valkey in the `cache` namespace: one primary, two replicas and three Sentinels, one per zone, behind two HAProxy pods that always point at the current primary. The apps connect to `valkey-haproxy.cache.svc.cluster.local:6379`, each as its own user limited to its own key prefix. Passwords are generated by Terraform into Secrets Manager (`<name>-valkey-<user>`) and the Kubernetes Secrets the chart and apps read, never into Terraform state. To look inside:

```bash
kubectl -n cache exec valkey-sentinel-0 -- sh -c \
  'REDISCLI_AUTH="$(cat /sentinel-auth/password)" valkey-cli -p 26379 --user sentinel SENTINEL get-master-addr-by-name mymaster'
```

Locally, `scripts/dev.sh` starts Valkey on `127.0.0.1:6379` with a fresh password each run, written to the gitignored `.env`.

### Service mesh (Istio)

Pods in the app namespaces (`accounts`, `discovery`, `engagement`, `media`, `web`, `cache`) run an Istio sidecar (Istio 1.32, `infra/modules/mesh`). Calls between them use mutual TLS, and each service admits only the callers listed in `scripts/lib/mesh_values.py`; add a call there before a service starts making it, or the callee's sidecar answers 403 (`RBAC: access denied`). Pods elsewhere join with the label `istio.io/rev: prod-stable` (the canary does). While istiod is down, no pod can be created in those namespaces. To look inside:

```bash
kubectl -n istio-system get pods                      # istiod, istio-cni
kubectl -n accounts get pods                          # each pod shows 2/2: the app and istio-proxy
kubectl -n accounts logs deploy/identity -c istio-proxy   # access log of failed requests only
```

Grafana has Istio's mesh, service, workload and control plane dashboards next to the Rewind one.

### Events (RabbitMQ)

A three-node RabbitMQ cluster per region (`infra/modules/messaging`, namespace `messaging`) carries events between the services: `video.published`, `video.deleted`, `video.viewed` and `comment.created` (docs/DESIGN.md §10.19). Publishing is best effort, so the broker being down never fails a request; video-catalog consumes `video.published` and `video.deleted` to refresh its cached feed. Each app has its own broker user, listed in the `module "messaging"` block of each env root with the routing keys it may publish and the queues it may read. Exchanges, queues and policies are objects in `helm/messaging`. To look inside:

```bash
kubectl -n messaging get rabbitmqcluster,queues,users        # cluster and topology objects
kubectl -n messaging exec rewind-server-0 -c rabbitmq -- rabbitmqctl list_queues -p rewind name messages consumers
kubectl -n messaging port-forward svc/rewind 15672           # management UI; log in with the
# username and password in the rewind-default-user Secret
```

Locally, `./scripts/dev.sh` starts a RabbitMQ container with the same topology (`docker/rabbitmq/definitions.json`).

### Analytics lake

analytics-ingest (namespace `data`) sends view and delete events through Firehose to a per-region S3 lake as Parquet, with a Glue table and an Athena workgroup (`infra/modules/analytics`). The nightly `trending` CronJob ranks the last 7 days' views and writes each region's top 50 to the `trending` table (docs/DESIGN.md §10.20). To query the lake:

```bash
aws athena start-query-execution --work-group rewind-dev-analytics \
  --query-execution-context Database=rewind_dev_analytics \
  --query-string "SELECT event_type, count(DISTINCT id) FROM events WHERE dt = '$(date -u +%F)' GROUP BY 1"
kubectl -n data create job --from=cronjob/trending trending-manual   # run trending now
```

Locally, `./scripts/dev.sh` runs analytics-ingest against LocalStack's Firehose, which writes the raw records to `s3://rewind-lake` (no Parquet).

### Recommendations (up next)

The recommendations service (namespace `discovery`) builds the watch page's "Up next" rail from the video's channel, this region's trending item and the recent feed, and answers only what catalog's `GET /videos?ids=` confirms is published and public (docs/DESIGN.md §10.21). It is anonymous and its only hard dependency is catalog. To ask it from inside the cluster, and to run its drills:

```bash
kubectl -n web exec -i deploy/frontend -c frontend -- node -e \
  "fetch('http://recommendations.discovery.svc.cluster.local:3000/recommendations?video_id=<id>').then(r => r.text()).then(console.log)"
REGION=us-west-2 ./scripts/recommendations-drill.sh social-deny   # or trending-deny, catalog-delay, catalog-abort, pod-kill, overload
```

Locally, `./scripts/dev.sh` runs it on port 8088, and `./scripts/seed-local.sh` writes a trending item for the seeded videos.

## Continuous Integration

GitHub Actions (`.github/workflows/ci.yml`) runs on every push and PR:

- **Rust**: `cargo fmt --check`, `cargo clippy -D warnings`, `cargo test --all` (against AWS Emulator for DynamoDB, S3 and SQS, plus OpenSearch / Valkey / RabbitMQ containers)
- **Frontend** — lint, type-check, tests
- **Terraform** — `fmt -check` + `validate`
- **Helm** — `lint` + `template` (every chart, and each service rendered with its mesh values)

No automated deploy (CD) yet — see [Deployment](#deployment).

## Tests

The Rust integration suites need DynamoDB, S3, SQS, OpenSearch, Valkey and RabbitMQ. There are two
ways to give them those.

**AWS Emulator (what CI uses).** One script starts a pinned AWS Emulator and the other containers in
finch, on 127.0.0.1 only, runs the whole suite and removes the containers afterwards:

```bash
./scripts/test-emulator.sh                          # cargo test --all -- --test-threads=1
./scripts/test-emulator.sh -p identity -p video-catalog   # some crates only
```

The first run builds the emulator image from `docker/aws-emulator/Dockerfile`. The emulator writes
its certificate and per-run keys under `~/.aws/emulator` (set `REWIND_EMULATOR_DIR` to use another
folder) and deletes them when it stops.

**DynamoDB Local and LocalStack.** With no emulator environment set, the suites default to DynamoDB
Local on :8000 and LocalStack on :4566 with fake keys (`shared::testenv`). Start those, OpenSearch on
:9200, Valkey on :6379 and RabbitMQ on :5672, all published on 127.0.0.1, export `VALKEY_PASSWORD`
and `AMQP_HOST`, `AMQP_USERNAME`, `AMQP_PASSWORD`, `AMQP_VHOST=/`, then:

```bash
cd services && cargo test --all -- --test-threads=1
```

Frontend:

```bash
cd frontend && npm test
```
