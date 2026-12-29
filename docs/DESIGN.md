# Rewind

## Developer Directives (for AI assistants)

When working on this project, follow these rules:

**Build & Quality:**
- Always run `cargo fmt --all` and `cargo clippy --all-targets --all-features -- -D warnings` after Rust changes
- Rust is pinned in `services/rust-toolchain.toml`, and CI and `docker/Dockerfile` use the same version, so local clippy matches CI. Bump all three together
- Always run `npm run lint` after frontend changes
- Run tests after changes: `cargo test --all -- --test-threads=1`
- Pipe command outputs to `/tmp` with `tee`, then grep results separately

**Tools & Environment:**
- Use `finch` instead of Docker locally
- Never use `sed` for file editing — use proper file write tools only
- GitHub Actions runs **CI** on every push/PR (cargo fmt/clippy/test, frontend lint/test, terraform validate, helm lint) — but there is **no automated CD**; deploys run from a laptop via `scripts/deploy.sh`
- Everything in Terraform — no manual console configurations

**Workflow:**
- Before starting tasks: assess scope, discuss plan, get alignment, then execute
- **Work in committable units; never commit or push yourself.** At the end of each
  logically-complete unit of work — one task, one functional section, or one cohesive fix that
  builds and passes its checks — STOP and hand the human a ready-to-paste commit message; let them
  commit. Don't run `git commit` / `git push`, and don't start the next unit or deploy until it's
  committed — unless the human says to batch.
- **Commit-message shape:** Conventional Commits subject, imperative, ≤ ~70 chars —
  `type(scope): summary`, type ∈ `feat` / `fix` / `refactor` / `docs` / `chore` / `test` / `perf` /
  `ci`. Scope is optional: either parenthesized (`fix(social):`) or a path-style prefix when it
  reads better (`services/social:`, `infra/observability:`). Body covers *what changed and why*
  (root cause / rationale) and *what was verified* (the checks you ran); note any deferred
  follow-ups. Don't invent ticket numbers.
- **No "god" functions.** Keep functions small and single-responsibility; compose features from
  independently-testable pieces. Follow the codebase's split — thin I/O at the edges
  (`handlers` = HTTP, `repo` = data access) with pure logic pulled into its own functions that
  unit-test without AWS (see `delete-cleanup/decider.rs`, `transcode/reconcile.rs`,
  `transcode/completion.rs`). If one function mixes orchestration, I/O, and business rules, split it.
- Write unit/integration tests for new features and bug fixes
- All new DynamoDB tables must be added to `scripts/local-setup.sh`
- Use `TABLE_PREFIX=test_` in integration tests to isolate from dev data
- When deploying a single service one-off, ensure any env var changes are also reflected in `scripts/deploy.sh`

**Documentation (keep these roles distinct so this doc stays bounded):**
- `docs/DESIGN.md` is the **as-built design** (timeless: architecture + rationale). Keep progress, dates, and status out of it. Sections 1–9 are the original build-with-Kiro design — do not rewrite them.
- Track open / in-progress / deferred work in `docs/TASKS.md`; **delete** a task when it ships (git history is the record of what shipped, and when).
- New work starts as a task in `docs/TASKS.md`, not as a new section here. When it ships, fold the *design* into the as-built section — in the **same commit**, so code, message, and docs agree.
- When a change alters what `docs/diagrams/architecture.png` shows (a service, a namespace, a call between services, or an AWS resource and what feeds it), update the labels in `docs/diagrams/make.py`, redraw the PNG as `docs/architecture.md` says, and update its commit table, in the same commit.

**Accepted trade-offs:**
- Email uniqueness can race: the check is a GSI read, not a conditional write, so in one Region as well as across Global Table replicas (§10.5)
- No deep health checks (shallow liveness only)
- An Istio sidecar mesh for calls between services (§10.18): mTLS and per-caller policies at the cost of a sidecar per pod

---

## The Pitch

Rewind is an online video streaming platform, similar to YouTube or Netflix, that enables
users to share, upload, and watch videos. Users can upload short or long form video
on their "channel", and once published, other users can watch the video, like or dislike
the video, comment on the video, etc. Movie studios (commercial or independant) can
also upload DRM-protected movies like Netflix that allows users to watch movies.

Users who want to watch videos can interact with the platform in a couple of ways:

- Scroll through a grid or list of videos to select and watch
- Search the platform for videos by key words, or filter by genre, etc
- Use the "Surfing" feature, where they just hit "next" or "back" to go through
a shuffled list of videos and movies from the entire platform, similar to flipping
through TV channels.

Channel owners should be able to upload videos to their account to be published
to the website.

## The technical stuff

This is still to be decided, but, the tech stack should try to use the following
technologies:

- Rust container microservices for the backend
- Typescript for the frontend client
- EKS to run the backend platform microservices. It should be configured with EKS Auto
- Runs entirely on AWS.

This platform has a hard requirement: It _must_ be an Active/Active multi-region
architecture.

We will write our infrastructure as code with Terraform.

## Design Notes with Kiro

### 1. Service Architecture

**Decisions:**

- No custom API gateway service. We use ALB (via AWS Load Balancer Controller) in front
  of EKS with path-based routing. WAF attached for rate limiting and bot protection.
- All application logic lives in EKS as Rust microservices. No Lambdas for core workflows.
- Transcoding uses AWS Elemental MediaConvert for the heavy lifting, but is orchestrated
  by a Rust service in the cluster (not Lambda).
- Social features (likes, dislikes, comments, view counts) grouped into one service for MVP.
  Can split later.
- "Surfing" feature lives as an endpoint in video-catalog for MVP. Can extract later if
  it gains personalization logic.

> ⚠️ **As-built (2026-06-19): WAF is now attached.** Each regional ALB has a WAFv2 web ACL — a
> per-source-IP rate-based rule + an auth-scoped rate-based rule (POSTs to `/login`+`/register`) + the
> AWS managed IP-reputation, common, and known-bad-inputs rule
> groups (default allow). The dedicated paid Bot Control rule set was intentionally omitted. See §10.1.

**Request flow:** Route 53 → CloudFront → ALB → EKS pods
> ⚠️ **Correction (2026-06-17, see §10.1):** the as-built path is **Route 53 → ALB → EKS** direct.
> No CloudFront fronts the ALBs; the only CloudFront is the `cdn.` content CDN over the videos S3
> bucket.
>
> ⚠️ **Correction (2026-09-16, see §10.13):** the per-service subdomains this originally described are
> **gone**. The platform is served from a **single hostname that authenticates every request at the
> edge**; the browser reaches the services through a same-origin proxy in the frontend, and the
> services are no longer publicly resolvable at all.

**Services (7 for MVP):**

| Service | Responsibility |
|---------|---------------|
| **identity** | Auth, user accounts, channel ownership |
| **video-catalog** | Video metadata CRUD, browse/list, surfing endpoint |
| **upload** | Accept video files, store raw in S3, enqueue transcode job via SQS |
| **transcode** | Orchestrator — consumes SQS jobs, copies video to serving bucket, extracts thumbnail + duration via ffmpeg |
| **streaming** | Serve HLS manifests, DRM license proxy, playback session tracking |
| **social** | Likes, dislikes, comments, view counts |
| **search** | Full-text and filtered search over video catalog |

### 2. Multi-Region Active/Active Strategy

> ⚠️ **Superseded in part (2026-06-17): see §10.7.** A full end-to-end review found the implementation
> plan below describes a routing layer (CloudFront → ALB origin group) that was never built and is
> active/passive, and it understates the data-layer and IAM-naming work. **§10.7 is the authoritative
> as-built multi-region design.** The strategic intent below (two regions serving
> equally, Global Tables, S3 CRR, per-region OpenSearch, no cross-region service calls) still holds.

**Decisions:**

- **Regions:** us-west-2 (home) + us-east-2. Both serve traffic equally.
- **Home region (us-west-2):** Terraform state, CI/CD pipelines, Global Table origin.
  Does not affect traffic routing — purely operational convention.
- **Routing:** Route 53 latency-based routing → CloudFront → regional ALB → regional EKS cluster.
- **EKS:** Two independent clusters, one per region. Same Terraform modules, same images,
  deployed independently. No cross-region K8s networking.
- **Consistency model:** Eventually consistent across regions. Acceptable for all MVP use cases.

**Data replication by type:**

| Data Type | Strategy |
|-----------|----------|
| User accounts / auth | DynamoDB Global Tables (last-writer-wins) |
| Video metadata | DynamoDB Global Tables (single-owner write pattern) |
| Video files (S3) | S3 Cross-Region Replication (write-once, no conflicts) |
| Comments / likes / views | DynamoDB Global Tables (append-only / idempotent / atomic counters) |
| Search index | OpenSearch per region, fed from DynamoDB Streams |
| Transcode jobs | Regional only — runs where the upload landed |

**Accepted trade-offs for MVP:**

- Video uploaded in one region may take ~1-2s to appear in the other.
- Password change has a brief window (~<1s) where old credential works in the other region.
- No strong consistency requirements identified for a video platform.
- Email uniqueness can race across regions — two simultaneous registrations with the same
  email in different regions could both succeed (DynamoDB Global Tables conditional writes
  are region-local). Extremely unlikely in practice; mitigations for post-MVP include
  home-region routing for registration or post-hoc reconciliation.

**Multi-region implementation plan (execute in order):**

Step 1: CloudFront + ACM (global module)
- Create ACM certificate in **us-east-1** (required by CloudFront) for `*.watch.example.com`
- Create CloudFront distribution with origin group (us-west-2 ALB + us-east-2 ALB)
- Origin failover: if primary returns 404/5xx, CloudFront tries secondary origin
- Update Route 53 to point at CloudFront distribution (not directly at ALBs)
- CloudFront handles all TLS termination; ALBs become HTTP-only internal

Step 2: DynamoDB Global Tables
- Enable Global Tables on all 11 DynamoDB tables (adds us-east-2 replica)
- Zero downtime — existing us-west-2 data automatically replicates
- No application code changes needed

Step 3: S3 Cross-Region Replication
- Enable bi-directional CRR on `videos` and `thumbnails` buckets
- Raw bucket stays regional (transcode runs where upload lands)
- Video availability during replication delay: CloudFront origin failover handles transparently

Step 4: Deploy us-east-2 environment
- Create `infra/environments/dev/us-east-2/` (same modules, different region variable)
- Creates: VPC, EKS, ECR, SQS queue, OpenSearch domain, IRSA roles
- Regional ACM cert for the ALB (separate from CloudFront cert)
- Deploy all services via `deploy.sh` pointed at us-east-2

Step 5: Search indexing pipeline (both regions) — **search consumer IMPLEMENTED 2026-06-11 (Section 13)**
- [x] Build DynamoDB Streams consumer in search service (replaces `SEARCH_ENDPOINT` from transcode)
- [x] Remove `SEARCH_ENDPOINT` env var from transcode cloud deploy (no longer needed; local shim kept)
- Each region's search service subscribes to its local DynamoDB Streams replica (via per-region Pipe + queue)
- Both OpenSearch domains converge to same indexed state independently
- Per region bring-up: run the `scripts/reindex.sh` Job to seed that region's OpenSearch

Step 6: Validate
- Upload video in us-west-2 → verify playable in us-east-2 (via CloudFront failover)
- Upload video in us-east-2 → verify playable in us-west-2
- Search works in both regions independently
- Simulate region failure → traffic shifts to surviving region

**Key design principle:** No cross-region service calls. No custom fallback logic in
application code. All multi-region concerns handled at the infrastructure layer
(CloudFront, Global Tables, CRR, DDB Streams).

**No application code changes required** except:
- Search service: add DynamoDB Streams consumer (new feature)
- Streaming service: return CloudFront URLs instead of direct S3 presigned URLs
- Remove `SEARCH_ENDPOINT` from transcode once Streams consumer is live

### 3. Storage, CDN, and Video Pipeline

**Video lifecycle:**

```
User upload → upload service → raw S3 bucket → SQS → transcode service → ffmpeg (thumbnail + duration)
→ video copied to processed S3 bucket → CloudFront → viewer
```

**Future enhancement:** Replace ffmpeg copy with AWS MediaConvert for HLS adaptive bitrate
ladder (360p/720p/1080p/4K segments) and DRM support when volume or viewer experience demands it.

**S3 buckets (per region):**

| Bucket | Purpose | Lifecycle |
|--------|---------|-----------|
| `rewind-raw-{region}` | Raw uploaded files | Delete 30 days after successful transcode |
| `rewind-video-{region}` | HLS segments + manifests | Permanent, served via CloudFront. CRR to other region. |
| `rewind-thumbnails-{region}` | Generated + custom thumbnails | Permanent, served via CloudFront. CRR to other region. |

- S3 CRR on processed and thumbnail buckets only. Raw files stay regional.
- **Known gap:** Raw bucket lifecycle deletes after 30 days from upload, not from successful
  transcode. If a job fails and is never retried, the source file is lost after 30 days.
  Future improvement: delete raw files explicitly after successful transcode, or tag objects
  with transcode status and scope the lifecycle rule to only delete tagged/completed files.

**Upload:**

- 5GB max file size.
- S3 multipart upload via presigned URLs — large files go directly to S3, not through pods.
- Upload service initiates multipart, returns presigned URLs to client, then completes upload.

**Transcoding (MediaConvert):**

- Output format: HLS (widest device compatibility).
- Bitrate ladder: 360p, 720p, 1080p (4K post-MVP).
- Segment duration: 6 seconds.
- Thumbnail auto-generated from frame at ~25% of video duration.

**Thumbnails:**

- Default: auto-generated by MediaConvert during transcode.
- Users can upload a custom thumbnail to override (stored in thumbnails bucket, metadata updated in catalog).

**CloudFront:**

- Single distribution, two S3 origins (one per region) in an origin failover group.
- Long TTL for video segments (immutable). Short TTL for manifests.
- Signed URLs for access control (logged-in users only).

**DRM:** Deferred to post-MVP. Signed CloudFront URLs provide access control for now.

### 4. Data Layer

**Decisions:**

- DynamoDB Global Tables for all persistent data.
- Table-per-service (not single-table design) — clearer ownership, easier capacity management.
- Users and channels are the same entity. Every user has a channel.
- Flat comments for MVP. Threading can be added later via `parent_comment_id` + GSI.
- Surfing uses deterministic shuffle over video IDs (seed + offset) — no extra table.

**Tables:**

| Table | Service | PK | SK | GSIs |
|-------|---------|----|----|------|
| `users` | identity | `user_id` | — | `email` (login lookup) |
| `sessions` | identity | `session_token` | — | — (TTL for expiry) |
| `videos` | video-catalog | `video_id` | — | `channel_id+created_at`, `status+created_at`, `genre+created_at` |
| `comments` | social | `video_id` | `created_at#comment_id` | — |
| `reactions` | social | `video_id#user_id` | — | — |
| `view_counts` | social | `video_id` | — | — (atomic counter) |
| `transcode_jobs` | transcode | `job_id` | — | `video_id` |

> ⚠️ **As-built correction (see §10):** there are **11** tables, not 7. `view_counts` is actually
> **`video_stats`**, and `reactions` is **PK `video_id` + SK `user_id`** (not a single composite hash).
> The full set: `users`, `sessions`, `verification_tokens`, `videos`, `comments`, `reactions`,
> `video_stats`, `comment_reactions` (PK `video_id`, SK `{comment_id}#{user_id}`), `view_history`
> (PK `user_id`, GSI `video-id-index`), `invite_codes`, `transcode_jobs`. See §10.6 for the
> cascade-delete schema choices.
> `comments` is PK `video_id` + SK `comment_id` (a random UUID), not `created_at#comment_id`, so
> social sorts a video's comments newest first by `created_at` after the Query. The list isn't
> paginated; paging would need a `video_id` + `created_at` GSI (TASKS.md).

**MVP access patterns:**

- Get video by ID (PK lookup)
- List videos by channel (GSI, sorted by created_at)
- List latest published videos — global feed (GSI on status+created_at)
- Get user by ID / by email
- List comments for a video (sorted by time, paginated)
- Get like/dislike status for user+video
- Get view/like/dislike counts
- Search — handled by OpenSearch, not DynamoDB
- Surfing — deterministic shuffle, no extra storage

**Deferred to post-MVP:** Subscriptions/follows. (Watch history, trending (§10.20) and recommendations (§10.21) came later.)

### 5. Search and Discovery

**Decisions:**

- OpenSearch (managed) per region. No cross-region replication — each region indexes
  independently from DynamoDB Streams.
- Indexing pipeline lives in EKS: search service consumes DynamoDB Streams (via Kinesis
  Data Streams adapter) and writes to OpenSearch.
- Ranking: BM25 text relevance + boost by view count.
- Autocomplete/typeahead via OpenSearch completion suggesters (stretch goal for MVP).

> ⚠️ **As-built correction (see §10.4):** indexing is **EventBridge Pipes → SQS FIFO → consumer**
> off the `videos` DynamoDB stream — **not** a Kinesis Data Streams adapter. Ranking is **plain BM25**;
> the view-count boost was not implemented. Autocomplete was not built.

**Indexed fields:** title, description, tags, genre, channel name, upload date, view count.

**MVP query capabilities:**

- Full-text search across title + description + tags
- Filter by genre, filter by channel
- Sort by relevance or recency
- Autocomplete on title + tags (stretch goal)

**Data flow:**

```
DynamoDB videos table → DynamoDB Streams → Kinesis adapter → search service (EKS) → OpenSearch
```

Each region's search service indexes from its local DynamoDB Streams replica, so both
OpenSearch domains converge to the same data.

### 6. Project Structure and Repo Layout

**Decisions:**

- Monorepo.
- Rust workspace for all backend services — shared `Cargo.lock`, common `shared` crate.
- Frontend: Next.js (App Router) with TypeScript. SSR for SEO on video/channel pages,
  image optimization for thumbnails, HLS.js for client-side video playback.
- Terraform with per-region directories under each environment. Global resources separate.
- Helm for Kubernetes manifests — one chart template, per-service values files.

**Layout:**

```
rewind-service/
├── docs/
│   └── DESIGN.md
├── services/                    # Rust workspace
│   ├── Cargo.toml               # Workspace root
│   ├── shared/                  # Shared crate (DDB client, auth middleware, errors, tracing)
│   ├── identity/
│   ├── video-catalog/
│   ├── upload/
│   ├── transcode/
│   ├── streaming/
│   ├── social/
│   └── search/
├── frontend/                    # Next.js + TypeScript
│   ├── package.json
│   └── src/
├── infra/                       # Terraform
│   ├── modules/                 # Reusable (eks-cluster, dynamodb-table, s3-bucket, etc.)
│   ├── environments/
│   │   ├── dev/
│   │   ├── staging/
│   │   └── prod/
│   │       ├── us-west-2/
│   │       └── us-east-2/
│   └── global/                  # Route 53, CloudFront, IAM
├── helm/                        # Helm chart
│   ├── rewind-service/          # Shared chart template
│   └── values/                  # Per-service values (identity.yaml, upload.yaml, etc.)
├── docker/                      # Dockerfiles per service
└── scripts/                     # Dev tooling, CI helpers
```

> ⚠️ **As-built correction:** only **`infra/environments/dev/{us-west-2,us-east-2}`** exists — there
> is **no `staging`/`prod`** (this is a single-account demo). *A real service would carry
> `dev`/`staging`/`prod` stages.* Also as-built: the service list includes **`delete-cleanup`** and
> **`canary`** crates; `infra/` also has `bootstrap/`, `cdn/` (where CloudFront lives, not `global/`),
> `data/` (the region-neutral Global Tables), and `observability/`; `helm/` also has a `canary/`
> chart; and the frontend uses `app/` (App Router), not `src/`.

### 7. Local Development

**Note:** We use `finch` locally instead of Docker. Commands are interchangeable
(`finch compose up` instead of `docker compose up`, etc.).

**Approach:** Docker Compose for local dependencies, Rust services run natively.
Single command startup via `./scripts/dev.sh`.

```bash
./scripts/dev.sh        # Start everything, see combined color-coded logs
                        # Ctrl+C stops services, containers stay running for fast restart
./scripts/local-stop.sh # Full teardown including containers
```

`dev.sh` handles:
1. Starts Finch containers (DynamoDB Local, LocalStack, OpenSearch)
2. Waits for readiness (health polling, not sleep)
3. Creates DynamoDB tables, S3 buckets, SQS queues (idempotent)
4. Builds the Rust workspace
5. Starts all 7 backend services + Next.js frontend
6. Traps Ctrl+C for clean shutdown

**Local mode behavior (gated by env vars, no prod impact):**

- `DISABLE_MEDIACONVERT` — transcode service copies raw file to videos bucket,
  extracts thumbnail via ffmpeg, sets status to `published`. Video plays as native mp4.
- `SEARCH_ENDPOINT` — transcode service indexes video in OpenSearch after publishing
  (prod uses DDB Streams instead).
- `S3_ENDPOINT` + `force_path_style` — streaming service generates path-style presigned
  URLs for LocalStack compatibility.

**Data:** DynamoDB Local is ephemeral — data is lost on container teardown.

**Test isolation:** Integration tests set `TABLE_PREFIX=test_` so they create/delete
`test_videos`, `test_sessions`, etc. without touching dev data.

### 8. Testing

**Requirement:** All services must include unit and integration tests.

- **Unit tests:** Per-service, run with `cargo test`. Mock external dependencies (DDB, S3, SQS).
  Test business logic, data transformations, error handling.
- **Integration tests:** Run against Docker Compose stack (DynamoDB Local, OpenSearch, LocalStack).
  Test real API calls, database operations, queue interactions.
- **Frontend:** Jest/Vitest for unit tests, Playwright or Cypress for E2E.
- **CI:** All tests run on every PR. Integration tests use Docker Compose in CI.

### 9. Domain and DNS

**Domain:** `watch.example.com`

- The parent domain `example.com` is managed in a separate AWS account.
- Rewind infrastructure lives in its own AWS account.
- Cross-account delegation: the parent account adds an NS record for `watch.example.com`
  pointing to the Rewind account's Route 53 hosted zone nameservers.
- All routing (latency-based, CloudFront, ALB) managed in the Rewind account.

### 10. As-Built System (post-initial-design)

> Sections 1–9 are the **initial design** (the build-with-Kiro record), preserved as written. The
> platform has since been built out and extended; this section is the **as-built** design — what the
> system actually is today where it differs from or adds to the above. Where §1–9 and this section
> disagree, this section wins. Open/remaining work lives in `docs/TASKS.md`; the dated build history
> is in `git log`.

#### 10.1 Request flow & routing (as-built)

> ⚠️ **Superseded in part (2026-09-16) — see §10.13.** The per-service subdomains, the `*.` wildcard
> record, and the Kubernetes-Ingress-provisioned ALB described below no longer exist. What still holds
> is the shape of the edge: Route 53 latency records with per-region health checks, a region-pinned
> host, one internet-facing ALB per region, and the WAF posture and rate-limiting rationale — all of
> which carried over to the authenticating ALB that replaced it.

Browser → **Route 53 (latency record + per-region health check) → regional ALB → EKS pod**. There is **no CloudFront in front of the services** (the §2 "CloudFront → ALB origin group" routing layer was never built; it would have been active/passive). Each backend is a public subdomain (`identity.`, `catalog.`, `upload.`, `streaming.`, `social.`, `search.`), plus the apex `watch.` (frontend) and a `*.` wildcard — all latency-routed A-aliases to the region's ALB with `set_identifier = <region>`. A region's health check failing auto-removes it from the latency set (automatic fail-away; **AWS ARC not used**). A region-pinned host `<region>.watch.<domain>` aliases directly to that region's ALB (drives the health check, and the canary's region-routing assertion). The only CloudFront is the content CDN at `cdn.<domain>` over the videos bucket (§10.3). Each region's ALB sits behind a **regional WAFv2 web ACL** (default allow) carrying **two rate-based rules plus** the AWS managed IP-reputation, common, and known-bad-inputs rule groups, and a **COUNT-only `scanner-signature` rule** evaluated *first* (a regex set of paths only a scanner would request here — CMS/PHP/Livewire stacks we don't run, dotfiles, backups, config/log files — so a match is definitionally hostile). It counts rather than blocks so authorized DAST scans aren't broken, and it must precede the blocking rules because BLOCK terminates evaluation. Generic auth/admin paths are deliberately left out of it: the same sweeps also probe the real `/login`, `/register` and `/account`. The rate limiting is deliberately two-tier: a **global** per-source-IP limit (2000 req / 5 min) sized for volumetric abuse, and a much tighter **auth-scoped** limit (100 / 5 min per IP) whose scope-down statement matches only **POSTs** to `/login` + `/register`. The global limit alone is roughly an order of magnitude above what one IP needs to run an effective credential / invite-code guessing loop, and lowering *it* would rate-limit ordinary read traffic arriving from behind a shared NAT or corporate egress — hence a separate, narrower rule rather than a lower global number. The POST requirement is load-bearing: the frontend serves `GET /login` as a page, so matching the path alone would count ordinary page views toward the budget. The paid Bot Control rule set is intentionally omitted. Every service exposes `/health` (200) and the ALB target groups health-check that path, so target health is real and a node drain deregisters targets gracefully. Each Deployment runs with a PodDisruptionBudget (`maxUnavailable: 1`) and **required zone pod anti-affinity** (two replicas of a service never share an AZ), so replicas deterministically span two AZs and a Karpenter node rotation or a single-AZ loss stays graceful rather than dropping the region. The exception is egress: each Region has one NAT gateway, in its first AZ, behind one private route table, and only S3 and DynamoDB have gateway endpoints. Losing that AZ cuts every call that leaves through NAT (SQS, STS for IRSA, Secrets Manager, MediaConvert, Firehose, CloudWatch, image pulls) for the whole Region, so that one AZ is a single point of failure for the Region. A NAT gateway per AZ is the documented option (docs/TASKS.md). The NodePool caps voluntary disruption to one node at a time.

#### 10.2 Video visibility

`videos.visibility` ∈ {`public` (default), `unlisted`, `private`}, independent of `status` (the transcode lifecycle). public = feed + search + direct link; unlisted = direct link only (hidden from feed/search); private = owner-only. Enforced in **catalog** (feed/list filter to `visibility = public`, except that the channel owner also sees their own `unlisted` + `private` videos — `Visibility::is_listable_to`, so an unlisted video stays findable by its owner without being discoverable to anyone who opens the channel page), **streaming** (private requires `caller == channel_id` before issuing a URL), and **search** (indexes only public). A soft-deleted video (`status = deleted`) is treated as not-found everywhere.

Catalog `GET /videos/{id}` answers a private video only to its owner; everyone else gets the same 404 body as a missing or deleted video, so its title, description and manifest never leave catalog. Identity is asked only when the video is private. When identity is down the caller is treated as anonymous, so an owner briefly gets a 404 on their own private video rather than a 5xx. The watch page shows one "This video isn't available" screen for that 404, and starts its social and streaming calls only after catalog's 200; it also keeps its own private check, so a catalog rollback can't show a private video. What is left, on purpose or for later: streaming still answers 403 "this video is private", and catalog's owner-only writes answer 403 "not the video owner", so a caller can tell a private id from a missing one (no metadata leaks). Social still serves a private video's comments and stats to anyone who calls it by id, and lets any signed-in user comment on one.

#### 10.3 Transcode & delivery (MediaConvert + CloudFront)

One MediaConvert job per upload emits three output groups: **HLS (Automated ABR)** → `videos/hls/{id}/`, a **progressive MP4** → `videos/mp4/{id}/`, and a **frame-capture thumbnail** (~25% via the MediaConvert `Probe` API) → `videos/thumbnails/{id}/` (thumbnails live under the **videos** bucket and are served by streaming as short-lived presigned URLs — there is **no dedicated thumbnails bucket**; the §3 design's separate bucket was never wired up and has been removed). Completion is event-driven, **no Lambda**: MediaConvert → EventBridge rule (`detail.status ∈ {COMPLETE, ERROR}`) → SQS completions queue → a second transcode consumer that reads the authoritative master `.m3u8`, MP4, thumbnail, and duration from the event and publishes (`status = published`, `manifest_url = cdn…`), or marks `failed`. Delivery: **public/unlisted → HLS via CloudFront `cdn.<domain>`** (OAC, us-east-1 viewer cert, CORS for hls.js), now **gated by a signed cookie** — see §10.13; **private → short-lived presigned MP4**, issued only after streaming's owner check. Local dev keeps the ffmpeg fallback (`DISABLE_MEDIACONVERT=1`). DLQs on the transcode-jobs queue, the completions queue, and the EventBridge completions target. Frontend playback is a Media Chrome `<hls-video>` player with an ABR quality menu (`frontend/components/VideoPlayer.tsx`), loaded via `next/dynamic({ ssr: false })`. *Signed-cookie delivery is now built for public/unlisted content (§10.13). Private video is still a presigned MP4 rather than ABR — see TASKS.md.*

#### 10.4 Search index sync

OpenSearch is kept in sync per region off the `videos` DynamoDB stream, with no synchronous cross-service calls: stream (`NEW_AND_OLD_IMAGES`) → **EventBridge Pipe** (filtered to the videos table) → **SQS FIFO** (`MessageGroupId = video_id`, + DLQ) → search consumer → OpenSearch. Indexing rule (`search/src/indexer.rs`): upsert iff `status = published && visibility = public`, else delete — idempotent by `video_id`, so at-least-once delivery is safe. Each region consumes its **local** replica stream, so both domains converge independently. Seeding/rebuild is an in-cluster Job (`scripts/reindex.sh` → `service reindex`) under the search IRSA role — not a public route. (This replaced the old transcode `SEARCH_ENDPOINT` HTTP shim, which is kept only for local dev. Pipes were chosen over a hand-rolled Streams consumer to offload shard coordination/checkpointing, and over Lambda per the no-Lambda directive.) The service talks to OpenSearch through the **official `opensearch-rs` client**, SigV4-signed via its `aws-auth` feature using the search IRSA role (one `videos` index); the query path and the consumer's index/delete writes share it. The client carries a bounded request timeout + a single transport-error retry (env-tunable) so a stalled OpenSearch call fails fast and recovers rather than hanging.

#### 10.5 Account & auth additions

`POST /change-password` (authenticated; verifies the current password, enforces length, and invalidates the user's *other* sessions via a `user_id` GSI on `sessions`); `/logout` deletes the server session row; a `hash-password` CLI + `scripts/admin-reset-password.sh` provide break-glass reset. Email verification + forgot-password were intentionally dropped (SES sandbox + invite-only demo — the invite code is the real gate). The sessions table TTL is keyed on the `ttl` attribute. Registration writes the user row and uses up the invite code (`used`, `used_at`, `used_by`) in **one DynamoDB transaction**, the invite update conditional on the code being unused, so two registrations racing for one code get one account between them; the other gets a 400 (or a 409 if the race outlasts three retries of a `TransactionConflict`). A transaction is Region-local, so the same code used in both Regions within the replication window can still make two accounts. Email uniqueness is weaker: it is checked by a read of the `email-index` GSI before the transaction, so the same email registered twice at about the same time, with two invite codes, can make two accounts even in one Region (§10.9).

#### 10.6 Cascade deletion of a video's dependent data

`DELETE /videos/{id}` **soft-deletes** (`status = deleted`, `deleted_at`, numeric `purge_at`) instead of hard-deleting: a soft-delete is a MODIFY that replicates safely under Global Tables, whereas a hard `DeleteItem` can be **resurrected** by a concurrent cross-region write (last-writer-wins). The publish path is **conditional** (`status <> deleted`) so a late MediaConvert completion can't un-delete a video. The owner's `PATCH /videos/{id}/status` is conditional too: it moves a video only between `draft` and `published`, so it can't overwrite a processing, failed or deleted row, and publishing needs playable output (`manifest_url`, or the `s3_key` the local ffmpeg path sets); anything else is a 409. The soft-delete flows `videos` stream → a second **filtered** EventBridge Pipe → SQS FIFO → the **`delete-cleanup` worker**, which reclaims all dependent data: social rows (`comments`, `reactions`, `comment_reactions`, `video_stats`, `view_history`), S3 objects (`hls/`, `mp4/`, `thumbnails/`, `raw/`), and the `transcode_jobs` record. Search self-cleans (a soft-deleted video fails the index-eligibility rule). A TTL finalizer on `purge_at` hard-deletes the tombstone after a grace period. The worker runs **per-region** (CRR does not replicate deletes). The videos bucket is versioned for CRR, so those deletes only add delete markers: a lifecycle rule on each Region's bucket expires noncurrent versions 7 days after they stop being current (a short undo window) and then clears the delete markers left with nothing behind them, so a deleted video's bytes are gone about a week later. The reconciler's probe lists current objects only, which is what the worker controls. Schema enabling a single `Query(video_id) → batch delete` per table: `comment_reactions` re-keyed to PK `video_id` / SK `{comment_id}#{user_id}`; `view_history` gained a `video-id-index` GSI. A per-region **`reconcile` CronJob** (the delete-cleanup image run as `delete-cleanup reconcile`, every 15 minutes) closes the cleanup-side observability gap: it scans the `videos` Global Table for `deleted` tombstones older than a grace threshold (`DELETION_RECONCILE_THRESHOLD_MINS`, default 30 min — beyond the cleanup queue's redrive window and RTC's 15 minutes, so in-flight cleanup and replication are never raced) and **probes** each for any dependent row or S3 object the worker should have reclaimed, emitting `Rewind/Deletion UnreclaimedDeletions` (+ an alarm). This catches the two silent failures no DLQ sees: a `videos-to-cleanup` Pipe that never enqueued the event, and a partial cleanup that deleted its message on an incomplete "success". Detection is necessarily two-stage — the worker never writes the `videos` row (a `deleted → deleted` MODIFY would loop back through the Pipe filter), so a tombstone alone can't reveal whether cleanup ran: a pure candidate filter (`status = deleted` + age), then the dependent-store probe. It repairs one case itself, **late replicas**: CRR copies a video's `hls/`, `mp4/` and `thumbnails/` objects to the peer Region within RTC's 15 minutes, so a video deleted soon after it publishes can have its copies land in the peer after that Region's worker ran, as current objects nothing would delete (and the worker's CDN invalidation already ran). Before probing, the sweep deletes whatever sits under those three prefixes for each candidate (ids that aren't UUIDs are skipped), invalidates the paths on the CDN, and counts it in `Rewind/Deletion LateReplicasReclaimed`; its IRSA role can delete only under those prefixes, plus `cloudfront:CreateInvalidation`. A late replica therefore lives at most about the threshold plus one tick (~45 min). The invalidation is retried three times in the sweep; if all fail, the tombstone counts as unreclaimed for that tick (the alarm fires), but a later tick finds the prefixes empty and doesn't invalidate again, so that rare case needs a manual invalidation. Rows and `raw/` objects stay **detect + alarm only** (Global Tables and a regional bucket have no late arrivals, so a leftover there is a real cleanup failure; automated re-cleanup of those is deferred, mirroring the transcode reconciler's deferred re-drive), and an error on one tombstone counts it as unreclaimed without stopping the sweep. Because a Region whose Pipe or worker silently stops would leave only these replicas behind (its rows are cleaned by the other Region, its `raw/` exists only where the upload landed), 3 or more late-replica repairs in a day is a ticket alarm of its own. A replica that lands after the tombstone's TTL purge (~24 h) is never reclaimed; RTC makes that moot. After deleting the origin S3 objects the worker also **invalidates** the video's `hls/`, `mp4/`, and `thumbnails/` prefixes on the content CDN (`cdn.<domain>`), so a deleted video is gone at the edge too — not just at origin (HLS segments are immutable + long-TTL, so without this they could keep playing from edge cache for hours). Invalidation runs only where a distribution id is configured (`CDN_DISTRIBUTION_ID`, absent locally / before the `cdn` stack exists) and is ordered after the S3 deletes (invalidating earlier would let a request in the gap re-cache the live object); a failure redrives the (idempotent) cleanup message, and a persistent failure dead-letters into the existing cleanup DLQ alarm, so "gone at the edge" is guaranteed rather than best-effort. The grant is `cloudfront:CreateInvalidation` on `*` (the distribution id is random and the env can't read the `cdn` stack without a dependency cycle). *Deferred: per-service fan-out — see TASKS.md.*

#### 10.7 Multi-region active/active (as-built — supersedes the §2 plan)

Live across **us-west-2 + us-east-2**, both serving traffic. Resource naming: DynamoDB table names are region-free (a Global Table shares one name); regional resources live in per-region namespaces; **IAM roles are region-qualified** (account-global, so they can't collide across regions).

- **Data:** all 12 DynamoDB tables are **Global Tables** (owned once in the region-neutral `infra/data` stack; replicas added per region). Streams are enabled on all of them for the Pipes above. Point-in-time recovery (35 days) is on for every table in every Region, since a restore is per replica, and the home-region tables have deletion protection, so `terraform destroy` or a change that would replace a table fails instead of dropping its data.
- **Object storage:** **bidirectional S3 CRR with Replication Time Control (15-min SLA)** on the `videos` bucket — which holds the HLS, MP4, *and* thumbnail outputs, since there is no separate thumbnails bucket (§10.3); the raw bucket stays regional (auto-expires 30 days). Seeding a new region is a one-time **S3 Batch Replication** job (`scripts/backfill-replication.sh`). The CRR **peer is derived in code** from a region→peer topology map; replication is gated by an explicit `enable_replication` flag defaulting to `true`, so a bare `terraform apply` never silently disables CRR.
- **Content delivery:** a **single global CloudFront distribution with an origin group** (primary = us-west-2 videos bucket, failover = us-east-2) + Origin Shield. `manifest_url` stays one global `cdn.<domain>`; per-object 404-failover serves content present in only one region, so publish is immediate (no replication-gated publish). MRAP was rejected as the origin (it mandates Lambda@Edge for SigV4A and doesn't solve per-object freshness).
- **Routing / failover:** Route 53 latency records + per-region health checks → automatic fail-away (§10.1). ARC remains a documented future option, not built.
- **Per-region transcode + the region-failure gap:** an upload is transcoded where it landed. A region dying mid-transcode (or a lost completion event) strands a video in `processing` with no *failed* message to redrive. A per-region **`reconcile` CronJob** (the transcode image) scans the `videos` **Global Table** — so a *surviving* region can see a *dead* region's stranded rows — and emits `Rewind/Transcode StuckTranscodes` + an alarm. Recovery is currently a manual redrive (`scripts/redrive-transcode.sh`); automated capped re-drive is deferred (TASKS.md). The EventBridge completions target also has a delivery DLQ.
- **Per-region OpenSearch (single-node, VPC-attached — deferred Multi-AZ):** each region runs a **single-node `t3.medium.search`** domain (no Multi-AZ, no dedicated master), **attached to the VPC** — its ENI lives in one private subnet behind a security group that admits HTTPS only from within the VPC, so the search pods reach it on the AWS private network (no NAT/public-internet hop). It is reached via the official `opensearch-rs` client, SigV4-signed with the search IRSA role. The index is rebuildable per region from the `videos` Global Table (`scripts/reindex.sh`), so a lost domain is recoverable, but today a node/AZ loss takes that region's search read/sync down until the node is replaced. (The node was bumped from `t3.small` to `t3.medium`: the small's ~1 GB heap ran chronically at 65–74% JVM memory pressure — grazing the GC threshold, so the single node periodically stalled for tens of seconds and hung `/search` until the search client's timeout → 500 → shallow-canary flap; `t3.medium` doubles the heap to ~35% steady pressure and drops the burstable-CPU variability. It stays single-node / single-AZ by design — the redundancy gap is intentionally retained for the resilience analysis.) (The domain was originally a public endpoint; that path's *new-connection* TLS handshakes intermittently stalled 12–24s — invisible in OpenSearch's own metrics since query execution stayed <100ms — and, because the hourly canary was the only search caller, every run built a cold connection and periodically blew the search client's 12s×2 timeout → 500 → shallow-canary alarm. The VPC ENI path removed that.) **Deferred:** move to a multi-AZ, right-sized domain — sequenced behind the Phase-4 resilience drills (TASKS.md), which are expected to surface single-AZ search as the concrete trigger.
- **No cross-region service calls;** all region-awareness is infra/env-driven (region from the SDK default; buckets via env; tables via `TABLE_PREFIX`).

#### 10.8 Observability & canary

A **global** multi-region CloudWatch dashboard (owned once in `infra/observability` — dashboards are account-global) + **per-region** alarms routed by severity to two SNS email topics (`infra/modules/observability`) — an outage-class **page** topic (region/edge down via ALB 503s, OpenSearch cluster RED, and the end-to-end canary journeys) and a lower-severity **ticket** topic for everything else, so a routine scanner-driven WAF spike no longer pages at the same urgency as an outage (both default to the same recipient until a pager is wired up); container logs ship via the CloudWatch Observability addon. In-cluster metrics (Prometheus, Alertmanager and Grafana) are §10.16; calls between services and the cache are §10.17.

**Request attribution.** Alarms tell you *that* traffic is abnormal; attributing it to a source is a separate capability, and it is deliberately provided three times because each has a blind spot. **(1) Every regional WAF web ACL logs every evaluated request** to a `aws-waf-logs-<name>-alb` CloudWatch log group (14-day retention) — client IP, method, URI, headers, country, matched rules. All requests are logged, not just blocked ones: under a default-allow ACL the traffic worth attributing is precisely what was *allowed*. `wafv2:GetSampledRequests` is not a substitute — it returns a sample and retains only 3 hours, so an investigation opened the next morning has nothing to work from. The `authorization` and `cookie` headers are **redacted** so a session bearer token can't be replayed out of the log group. WAF's `logging_filter` can only match on action or rule label, so health-check noise (the bulk of steady-state volume) can't be filtered out; retention is kept short to bound cost instead of sampling and losing the signal. **(2) Every service's own request log carries the client IP** — `shared::middleware` puts it on the request span (so it is attached to the response line *and* to any error logged inside the request), which is what joins an application 4xx/5xx to a source address for the full log-group retention. It is read as the **last** `X-Forwarded-For` entry, because the ALB *appends* the peer address it observed (`xff_header_processing.mode = append`) and every earlier entry is caller-supplied — taking the leftmost would let an attacker forge its own source. Nothing fronts the ALBs (§10.1), so the ALB-observed peer is the real client. **(3) The content CDN logs every request** — CloudFront standard logging (v2) to a us-east-1 `rewind-dev-cdn-access-logs` group (14-day retention), the same stance as the WAF log applied to the one path the other two can't see: video bytes go viewer → CloudFront → S3 and never touch the ALB or a pod, so `AWS/CloudFront` metrics were the only record of them and they name no URL and no IP. CloudWatch Logs (not S3) because a metric filter can read it — that is what the content-error alarm below is built on. `cs(Cookie)` is excluded for the same reason the WAF log redacts `cookie`, and `cs-uri-query` is excluded so a future signed-URL scheme can't leak `Signature`/`Key-Pair-Id` into the group. ALB access logs are intentionally not enabled: they would mostly duplicate these, and turning them on means changing the Ingress annotations that provision the live ALB (tracked in `docs/TASKS.md`).

Log-based metric filters key on the application JSON as parsed by the CloudWatch Observability addon (Fluent Bit), which nests each service's structured log line under `$.log_processed` — so response status is matched at `$.log_processed.fields.status`, request path at `$.log_processed.span.path`, and log messages at `$.log_processed.fields.message`; the frontend emits its own flat structured error line (a Next.js `instrumentation.ts` `onRequestError` hook) whose top-level `status` lands at `$.log_processed.status`, so it is observable alongside the Rust services. A Next 16 `proxy.ts` emits that same flat shape with `status: 404` for any request matching no route — `onRequestError` fires only for *thrown* errors, and `app/not-found.tsx` is an RSC boundary fallback that also renders on successful pages, so neither can count 404s; without the proxy line the frontend's 404s — the common case for path probing — were invisible to CloudWatch entirely. Alarms cover infra + customer-experience: **ALB 5xx** (both ALB-generated `HTTPCode_ELB_5XX` — the no-healthy-host/503 signal — and target 5xx) **+ p95 latency** (the `LoadBalancer` dimension is passed in dynamically from the env root, never hardcoded); a **per-service 5xx alarm for every request-serving service** (identity, video-catalog, upload, streaming, social, search) **and the frontend**, plus an **upload customer-experience alarm** on any 4xx/5xx on `/uploads/*` (distinct from upload's 5xx alarm — it also catches the client-caused 4xx that `from_aws` now returns for a stale/unassemblable multipart upload, which the 5xx alarm no longer sees); the search-index DLQ/Pipe and the **cascade-cleanup DLQ + `videos-to-cleanup` Pipe + the unreclaimed-deletion reconciler** (`Rewind/Deletion`, the cleanup-side analogue of the stuck-transcode reconciler); the **transcode-jobs DLQ** and the stuck-transcode reconciler; **S3 CRR and DynamoDB Global Table** replication-latency + throttle (both gated on a peer region); a **WAF** quartet — a *scanner-sweep* alarm (the positive "someone is hammering us" signal, and the only one of the four that needs no interpretation: it counts **matches** of the COUNT-only `scanner-signature` rule rather than blocks, and since those patterns are paths the platform never serves, a sustained wave of them is hostile by definition; sized an order of magnitude above routine background probing, which sits in the single digits per 5-min window against the 1800–2000 a real sweep holds for many consecutive windows), a *global rate-limit-rule* alarm (deliberately **high**, and explicitly *not* the scanner detector — the rate-based rule is evaluated before the ALB's OIDC action so it cannot tell an authenticated user from an anonymous scanner, and a low threshold just duplicates scanner-sweep with worse precision; what is left for it is the edge-403 blind spot no 5xx or latency alarm can see, i.e. a limit set too low for real users behind one shared NAT/corporate egress, who request real routes and so match no signature), an *auth-rate-limit-rule* alarm (a single source throttled while guessing credentials / invite codes — the control working, so it records an attempt rather than reporting breakage), and a high, sustained *aggregate* blocked-requests alarm (a blocking flood, tuned well above the routine scanner-blocking baseline so ordinary internet background-radiation scans don't fire it); an **L7-attack detection set** designed to fire on *harm and signature*, not raw request volume — volume alone can't separate an attack from a flash crowd / launch / viral video (all spike `RequestCount` identically), and on a near-idle baseline (~150 req/5min, mostly Route 53 health checks) even a couple of chatty real browser sessions cross a trained band. So: the raw `RequestCount` anomaly alarm is a **silent input to a composite** (`request-flood-harmful`) that fires only when the volume anomaly coincides with actual harm — target/ELB 5xx or high p95 latency — i.e. a flood degrading the platform, not a busy day. Edge rate-limiting is deliberately **not** a harm input: a rate-limit block is the edge working, and since a scanner is the traffic most likely to cross a per-IP volume limit, counting it as corroboration reported an authorized scan as a flood while 5xx and latency were measurably clean; and a **baseline-independent 5xx error-*ratio* alarm** (target + ELB 5xx as a percent of total requests, guarded by a volume floor so a few errors against idle traffic can't read as 100%) that means the same thing at 150 or 1.5M req/5min. Its denominator is `RequestCount` **+ ELB-generated 5xx**, not `RequestCount` alone: that metric excludes requests "rejected before a target is chosen", which is exactly what a no-healthy-host 503 is, so it deflates precisely when the ALB is failing requests itself — numerator up, denominator down, volume floor gating the alarm to zero. There is deliberately **no app-wide 4xx alarm in either shape** — neither an absolute 404 count nor a 4xx ratio. A path-probing scan is constant internet background radiation that costs the platform nothing (the scan that retired both: 873 probes from one IP in 12 minutes, zero 5xx, p95 flat at 4–6 ms), so an absolute count fires on the scanner's size rather than on our health; and a 4xx *ratio* is the worse of the two here, because against a ~150 req/5min health-check baseline one scanner is instantly "most of traffic" (measured 65% and 56% against a 40% threshold) — the same trap documented below for CloudFront `TotalErrorRate`. Both metrics are retained as **dashboard diagnostics**; the harm an attack would actually do is covered by the 5xx, latency, composite and canary alarms, and credential guessing by the auth-4xx alarm, which stays because it is scoped to `/login`+`/register` and is actionable. The raw volume anomaly is retained as a **dashboard diagnostic** (an L7-volume-vs-band widget plus an edge-errors/WAF-blocks widget) — the "why" you consult when the composite fires; **OpenSearch JVM-memory-pressure + CPU** saturation alarms (the documented single-node read-path degradation that precedes cluster-RED — see §10.7); **auth (`/login`+`/register`) and feed 4xx spikes** (the 4xx blind spot the per-service 5xx alarms miss), **per-service p95 request latency** (from the middleware's `latency_ms`, catching a single slow journey the aggregate ALB p95 averages out), and a **client-side playback-error** signal (VideoPlayer beacons media element errors and fatal hls.js errors to `/api/playback-error`, catching "won't play in the browser" when the server returned 200s; hls.js reports a refused playlist or segment on its own instance, not as a media element error, so both are hooked); and the canary. Two alarm types are **global** (their metrics are published only in us-east-1) so they live in the `infra/cdn` stack on a dedicated us-east-1 SNS topic: the **content CDN** (the content-delivery path viewers actually hit, invisible to the ALB/per-service alarms) and **Route 53 health-check status** per region (a region silently failing away). The CDN pair is deliberately asymmetric. **CloudFront `5xxErrorRate`** stays a metric-math alarm, volume-gated on `Requests` — fast, and independent of log delivery, so it still fires if the access log breaks. Its 4xx counterpart is **not** a rate: `TotalErrorRate` is unusable on this distribution because `cdn.<domain>` is discoverable from its ACM cert in Certificate Transparency and so absorbs constant internet scanning, every probe for a key that never existed is a 4xx, and a demo platform has no steady viewer base to dilute them — the measured 4xx rate sat at 97–99% for weeks on ~150–200 req/day while real playback served 200s throughout. A request-volume gate only *suppressed* that; any sweep putting 50+ requests in one window un-suppressed a rate already pinned near 100%, which fired "broad content-delivery failure" twice with every video playing normally. No pure-metric gate fixes it (the metric cannot separate a probe for a never-existent key from a failing request for a real video), and gating on *successful* traffic would be worse — a total origin/OAC break drives successes to zero, suppressing the outage the alarm exists for. So the 4xx signal is an **absolute count of errors on content paths only** (`/hls/`, `/mp4/`, `/thumbnails/`), from a metric filter over the CDN access log → `Rewind/CDN ContentPathErrors`: baseline-independent, and still the broad-failure detector, since a broken OAC/bucket policy or a missing-output transcode regression turns every content request into a 4xx. Making that count readable is also why the videos-bucket policies grant the CloudFront principal **`s3:ListBucket` alongside `s3:GetObject`** — without it S3 answers a missing key with `403 AccessDenied` rather than `404 NoSuchKey`, collapsing "object isn't there" and "the OAC grant is broken" into one status code. It is not a viewer-reachable enumeration primitive: the behavior's `CachingOptimized` cache policy and `CORS-S3Origin` origin request policy both set `QueryStringBehavior = none`, so CloudFront strips `?list-type=2` before signing the origin request.

**Alerting stance (symptom-based).** Alarms are scoped to *customer-facing breakage* and *silent correctness breakage* — an alert should mean something is actually broken for a user (or a data path is silently diverging and will be), not merely that a resource is warm. Saturation and leading signals — node/pod CPU + memory, per-service running-pod counts, pod restarts, ALB unhealthy-host count, DynamoDB `SystemErrors`, and transcode completions-queue age — are therefore **dashboard diagnostics, not alarms** (a per-region "diagnostics" widget row), since on their own they don't imply customer impact: a crash-looping pod with a healthy peer, a node near its CPU limit, or lost redundancy is not an outage. They are the context you consult *once a symptom alarm fires*. The OpenSearch JVM-memory-pressure/CPU alarms are the one retained leading-indicator exception — kept as low-severity early-warnings because they precede a *documented* hard-down of the single-node domain (§10.7). Two symptom/silent-breakage additions round out the set: a **log-pipeline heartbeat** — alarms when `AWS/Logs IncomingLogEvents` on the application log group drops to zero, with `treat_missing_data = breaching`, because ~half the customer-experience alarms are log-metric-filters that fail *silent* (a broken Fluent Bit / addon or a drifted log-JSON shape makes them stop firing), so the absence of logs must itself alarm; and a **transcode-completions SQS DLQ** alarm — the consumer-side counterpart to the existing EventBridge-delivery DLQ alarm, catching a completion event the publish consumer repeatedly fails to apply (which strands a video in `processing`). Outage-class alarms (region/edge down via ALB 503s, OpenSearch cluster RED, the end-to-end canary journeys, and the log-pipeline heartbeat) route to the **page** SNS topic; everything else to the **ticket** topic.

The **canary** (`services/canary`) is a blackbox binary that hits the public `*.<domain>` endpoints, run in-cluster as CronJobs (dedicated `helm/canary` chart, scoped IRSA role):
- **`shallow`** (hourly, read-only): health of every service + public feed + the **batch reads** the list pages use (§10.14: every feed channel resolves to a name with only public fields, and one stats entry comes back per feed video, in order) + **one public video played through the content CDN** (its anonymous `stream-url` must set the three CloudFront cookies, and its playlist must load with them and be refused without them; health checks and `stream-url` 200s cannot see a CDN that refuses every video, and with few viewers the CDN error alarm may see no traffic at all) + the **feed's enrichment** (§10.17: not degraded, a view count on every video, and every channel name matching identity) + a search query + an **error-contract probe** (a blank JSON body field, a blank query param and a batch read over the 100-id limit must all return 4xx — never 5xx; identity's introspection endpoint must refuse the canary, which isn't a listed caller (403 from the mesh, §10.18, or 401 from identity without it); the blackbox guard on §10.10's classification, which unit tests can't provide since they can't catch a handler that stopped calling its validator) + a **region-routing DNS check** — it resolves a latency-routed host and this region's region-pinned host and asserts they hit the same ALB, proving Route 53 kept this region's traffic in-region.
- **`deep`** (full multi-actor journey): seeds an unlisted video, exercises auth/social/streaming (another service accepts the new session, and refuses it right after logout), checks **upload ownership** (the viewer gets 403 from both upload endpoints on the owner's video; the owner's initiate succeeds, and the raw bucket aborts that never-completed upload after 7 days), then deletes it via the **real §10.6 cascade and verifies every dependent resource is reclaimed** — so it doubles as the cascade's continuous validator.

It emits `Rewind/Canary` metrics (per-step + overall `CanarySuccess`); alarms cover overall failure, region-routing failure, and freshness (a *stopped* canary). Schedules are staggered per region; `shallow` runs hourly and `deep` daily (§10.21). On-demand runs via `scripts/canary.sh`.

#### 10.9 Accepted trade-offs (active/active)

Eventually consistent across regions; email-uniqueness can race (it is a GSI read before the write, so within one Region too, and conditional writes are region-local; §10.5); a login may not be visible in the other region for ~1–2s (a request routed there in that window can get a spurious 401); metadata edits are last-writer-wins. So are the view, like and dislike counters: `video_stats` takes an atomic `ADD` in each Region, but Global Tables resolve concurrent updates to one item in two Regions by last writer wins on the whole item, so when the same video's counter is bumped in both Regions within the replication window (about a second), one Region's increment is lost. Counts can read low by a few under cross-Region load, never high; per-Region counter attributes summed on read would fix it if exact counts ever matter. All acceptable for a video platform. (Plus the §3 raw-bucket lifecycle gap: raw is deleted 30 days from upload, not from successful transcode.)

#### 10.10 Cross-cutting decisions

**No Lambdas for core workflows** — all event-driven work is **EventBridge/Pipes → SQS → EKS Rust consumers** (search sync, cascade cleanup, transcode completion). Table-per-service ownership. Soft-delete for resurrection-safety under Global Tables. Calls between services (cache-backed enrichment, §10.17; recommendations, §10.21) run through an Istio sidecar mesh with mTLS and per-caller policies (§10.18); most work still goes from each service to AWS managed services. **One shared error type** — `shared::error::AppError` (a `thiserror` enum) is the platform error vocabulary: request-serving handlers return it (it is `IntoResponse`, mapping `NotFound`/`BadRequest`/`Unauthorized`/`Forbidden`/`Conflict` → the matching 4xx and only `Internal` → 500), and the SQS-worker services use the same type. Expected/business failures map to 4xx, so a 5xx genuinely means an *unexpected* fault — which keeps the per-service 5xx alarms meaningful. Client-caused AWS-SDK errors are classified by service code via `AppError::from_aws` (which also logs the underlying code — an `SdkError`'s bare `Display` is only the opaque `"service error"`): e.g. upload `/complete` on a stale/invalid `upload_id` or mismatched parts returns S3 `NoSuchUpload`/`InvalidPart`, mapped to 4xx, so only genuine infra faults (throttle, network, permissions, timeouts) remain 500. The DynamoDB side has the same shape in two layers, because DynamoDB rejects an *empty string in a key attribute* with a `ValidationException` — so any caller-supplied value that lands in a table key or a GSI key condition (`{"email": ""}`, `?channel_id=`, `?watched_at=`) would otherwise turn a client mistake into a 500 that any unauthenticated caller could use to drive the per-service 5xx alarms at will. **(1) Guard at the edge:** `shared::validate` (`non_empty` / `max_len` / `key_field`) is applied in the handler before the repo call, so the 400 names the offending field; identity's `register`/`login` rules live in a pure, unit-tested `identity::validate` (which also owns the single password-length rule shared with `/change-password`). **(2) Classify at the SDK boundary:** `From<aws_sdk_dynamodb::Error>` routes through `AppError::from_dynamo_code`, mapping `ValidationException` → 400 and logging the service code (an `aws_sdk_dynamodb::Error`'s bare `Display` is only `"unhandled error (ValidationException)"` — no operation, no table). This is safe as a blanket rule because everything reaching that `From` goes through the `shared::dynamo` helpers, which build requests purely from a caller-supplied key/item map and a fixed key-condition expression; the repos' *server-assembled* dynamic `update_item` expressions use `.map_err(AppError::internal)` instead, so a genuine expression bug still surfaces as a 500. Throttling, permissions, network and timeouts stay 500 in both layers. **Bounded AWS calls** — every AWS SDK client is built from one shared config (`shared::aws::base_config`) that sets a default operation timeout (per-attempt + overall) so a stalled call can't hang a request handler or an SQS worker indefinitely; the SQS clients override this with a longer, long-poll-safe timeout because the consumers receive with 20s long-polling (a per-attempt timeout shorter than the long-poll would cut every idle poll short).

#### 10.11 Link previews (Open Graph social unfurls)

> ⚠️ **No longer functions as described (2026-09-16, see §10.13).** Previews need an anonymous crawler to
> fetch the page and read its `<meta>` tags; every page now requires a login, and the `og:image` pointed
> at an unsigned CDN URL that now needs a signature. Below is the design as built, not current
> behaviour. Accepted deliberately: the audience is internal, so a public preview is worth less than not
> exposing the app.

Watch-page links unfurl as a rich card (title + description + large thumbnail + `Rewind` site name) in Slack/Discord/Twitter, instead of the site-wide default. Crawlers fetch raw HTML and read `<meta>` tags without running JavaScript, so the metadata must be **server-rendered** — but the rest of the app is client-rendered. The watch route is therefore the app's one server-rendered data path: `app/watch/[id]/page.tsx` is a thin **Server Component** that exports `generateMetadata` and renders the interactive UI in `WatchClient.tsx` (`"use client"`). Next.js resolves `generateMetadata` **synchronously into `<head>` for detected crawlers** (Slackbot, Twitterbot, etc.), so the dynamically-rendered page still unfurls correctly.

`generateMetadata` fetches catalog `GET /videos/{id}` **anonymously** (a crawler has no session, so catalog answers a private video with 404) with `no-store` + a short timeout; any failure resolves to the generic card. The tag-building logic is a pure, unit-tested function (`frontend/lib/metadata.ts`), split from the fetch I/O at the page edge. Visibility gating: **public/unlisted → rich card** (unlisted is included because it's shareable by direct link — unfurling a deliberately-shared link matches intent, as YouTube does); **private / deleted / not-found → the generic `Rewind` card**, so an owner-only title or thumbnail never leaks to a channel. The card is `summary_large_image` when a thumbnail exists, else `summary`; `og:type` is `video.other`.

The `og:image` is the **public content-CDN thumbnail URL** — `https://cdn.<domain>/{thumbnail_key}`, built from the bare S3 key stored in `videos.thumbnail_url`. This reuses the existing CloudFront delivery path (the `videos` bucket is the CDN origin and public/unlisted objects are served unsigned), so it needs **no new infrastructure** and is a stable, cacheable, auth-free URL — unlike the short-lived presigned URL the player uses. **The player's stream/thumbnail fetching is unchanged**; link previews only *add* a public image URL for public/unlisted videos. `og:url` uses the frontend's apex origin. Both origins are supplied as build-time env (`NEXT_PUBLIC_SITE_URL`, `NEXT_PUBLIC_CDN_URL`) wired in `docker/Dockerfile.frontend` + `scripts/deploy.sh`. Scope is the rich summary card only; in-Slack *playback* (a `twitter:player`/`og:video` embed) was intentionally not built.

#### 10.13 Endpoint authentication (single gated host)

Every endpoint sits behind SSO on **one hostname**; the six per-service subdomains and the `*.` wildcard
are gone, superseding §10.1.

**Why one host.** The session cookie is host-scoped, so nine gated hostnames would mean nine logins —
and a cross-origin `fetch` **cannot follow an identity-provider redirect**, so API calls would just fail.

**Proxy.** `frontend/app/api/svc/[service]/[...path]` forwards to the in-cluster Services; `lib/api.ts`
holds relative prefixes. Upstreams are server-side env, not `NEXT_PUBLIC_*`. The service name is
allowlisted (else it's an SSRF primitive); `cookie` is not forwarded upstream, `Set-Cookie` is returned.
Local dev uses the same path. Transport only — services still authorize the bearer token.

**Load balancer.** Terraform owns an authenticating ALB per region, not the Ingress, because **Auto Mode's
controller doesn't support the OIDC annotation**; it does support `TargetGroupBinding`. So the module must
also open the cluster security group (IP-mode targets are health-checked directly), and the ALB must stay
**internet-facing** to reach the provider's token endpoint. `/health` + `/api/health` are exempt so the
DNS check proves the app serves, not just that the ALB redirects.

**The old ALBs were deleted, not just un-pointed** (`create_ingress = false`): they kept a rule per
hostname, so a spoofed `Host` header on their AWS-assigned address still served everything
unauthenticated. Alarms and the web ACL now follow whichever ALB is public.

**Content CDN.** Streaming signs a policy scoped to the video's prefix and returns it as a cookie
(`services/streaming/src/signing.rs`), so a leaked URL expires and unlocks nothing else. Cookies not
signed URLs, because segments come from relative paths. Private video still never touches the CDN.
Non-obvious: CloudFront **rejects wildcard `Access-Control-Allow-Headers` with credentials**; hls.js needs
credentials configured on its own loader **before** `src` is assigned (config is read once, on the load
`src` triggers). Cookies aren't in the cache key, so caching is unaffected. Key registration and
enforcement are separate switches — reversing that order breaks playback. The signing secret's name
comes from the env root's Terraform output, and `deploy.sh` refuses to run when the CDN requires
signed access but no secret is configured; streaming logs a warning at startup whenever signing is
off, so a deploy can't turn it off unnoticed.

**Canaries** call the Services directly (a scheduled job can't log in); the routing assertion moved to the
apex and stays DNS-only.

**Trade-offs.** Link previews stop working (§10.11). A signing key lives in a replicated secret (read
failure is non-fatal — the CDN decides). The edge is now a dependency of every page load.

#### 10.14 Batched reads for list pages

A page that lists many videos or comments resolves names and stats in one request per kind, not one
per card: identity `GET /users?ids=` returns public profiles (`user_id` + `display_name` only), and
social `GET /stats?ids=` returns stats for each requested video (zeros when it has no activity yet).
Both are unauthenticated, like their single-item versions, take up to 100 ids (one `BatchGetItem`;
more is a 400 rather than a silent truncation), and answer in request order. `shared::dynamo::batch_get`
retries `UnprocessedKeys` and fails instead of returning a partial answer. The frontend side is
`lib/batch.ts`, used by search results and the watch page's comment authors; the home feed gets names
and view counts from the catalog instead (§10.17). Each role's
`BatchGetItem` grant is scoped to the one table it reads.

#### 10.15 Namespaces per team

Each workload runs in the namespace of the team that owns it, the way a company with several teams
splits one cluster: `accounts` (identity), `discovery` (video-catalog, search and its reindex Job),
`engagement` (social), `media` (upload, transcode, streaming, delete-cleanup and both reconcile
CronJobs), `web` (frontend) and `monitoring` (canary). A namespace exists only once something runs
in it.

**One map.** The `service_namespaces` local in each env root is the only place a workload's
namespace is set. Terraform creates the namespaces from it and the IRSA module binds each role to
`system:serviceaccount:<namespace>:<workload>` from it (and refuses a role with no entry). It is an
output, and `deploy.sh`, `canary.sh`, `reindex.sh` and `status.sh` read it, so no script names a
namespace. Moving a workload trusts the old and new namespace together for the length of the move
(the module's `legacy_namespace`), so pods still running in the old one keep their AWS access.

**Calls across namespaces.** The frontend proxy and the canary reach each service by its full
Service name, `http://<service>.<namespace>.svc.cluster.local:3000`. `deploy.sh` builds both lists
from the map; the canary reads its addresses from `CANARY_<SERVICE>_URL` and refuses to start
in-cluster if one is missing, so it can't silently call a Service that no longer exists.

**Edge.** The authenticating ALB's `TargetGroupBinding` lives in `web`, next to the frontend Service
it registers. Secrets don't cross namespaces: `canary-credentials` lives in `monitoring`.

**Gaps kept on purpose.** Namespaces here separate ownership, not traffic: there is no NetworkPolicy,
so any pod can still call any Service, and there are no ResourceQuotas or LimitRanges, so one team's
workload can starve another's on a shared node.

#### 10.16 Metrics (Prometheus and Grafana)

Each regional cluster runs kube-prometheus-stack in `monitoring`, installed by Terraform (`infra/modules/monitoring`, chart version pinned), so the in-cluster view of every service and node lives next to the CloudWatch view of the AWS side. Each region monitors only itself, the same way each region alarms only on itself (§10.8).

**What runs.** Two Prometheus replicas with required zone anti-affinity, each on its own encrypted 10 GiB gp3 volume (15 days, capped at 8 GB); the volumes use a `gp3-encrypted` StorageClass with `WaitForFirstConsumer`, because Auto Mode ships the EBS driver but no StorageClass, and a volume must be created in the zone its replica was scheduled to. Both replicas scrape everything and evaluate every rule; the two Alertmanager replicas gossip so a notification goes out once. Grafana is stateless: datasources and dashboards come from ConfigMaps. Prometheus selects ServiceMonitors in every namespace, so each team's service ships its own (`helm/rewind-service`).

**What is scraped.** Every service, plus the API server, kubelet and cAdvisor, kube-state-metrics, node-exporter, and the scheduler and controller manager through the API server's `metrics.eks.amazonaws.com` group (scraped under the job names the chart's rules expect). etcd, kube-proxy and CoreDNS are not: on Auto Mode etcd is AWS-managed and the other two run on the node, so there is nothing to scrape and their rules are off. node-exporter uses the host network, so its port is on the node's address; it listens on loopback only and kube-rbac-proxy serves that port over HTTPS, admitting only callers whose token may read the node-exporter Service. Bottlerocket's SELinux keeps a non-root node-exporter from reading volumes under the kubelet directory; volume usage comes from the kubelet's `kubelet_volume_stats_*` instead.

**Service metrics.** `shared::metrics` (on `prometheus-client`) records `http_server_request_duration_seconds` for every request, labelled by method, matched route template and status code, and `messaging_process_duration_seconds` for every message the SQS consumers handle, labelled by queue and error class. The names and buckets follow the OpenTelemetry semantic conventions. Labels are bounded on purpose: a request that matches no route is recorded as `unmatched` and unknown methods as `_OTHER`, so a scanner cannot create series. The frontend records the same histogram for the `/api/svc` proxy (`lib/metrics.ts`); page renders are not timed, because the only hook that sees every request runs before routing and cannot see the status. Metrics are served on a second listener (port 9102), never on the app port, so they are never reachable through the load balancer, which targets only the app port. Every listener binds `BIND_ADDR`, which defaults to `127.0.0.1`; the chart sets `0.0.0.0` inside pods (pod network, ClusterIP), and the metrics listener only starts when `METRICS_PORT` is set. CronJobs are not scraped (no Pushgateway): kube-state-metrics reports their success and failure, and the reconcilers keep their CloudWatch metrics.

**Alerting.** Alertmanager sends only `severity=critical` alerts, to the page topic, through its SNS integration with SigV4 and an IRSA role allowed `sns:Publish` on that topic alone. Warnings stay in Alertmanager and Grafana: the customer-facing symptoms already alarm in CloudWatch (§10.8), and the chart's capacity warnings would fire all day on a cluster sized this tightly. Because nothing inside the cluster can report that Prometheus or Alertmanager is gone, two CloudWatch alarms do: fewer than one running pod behind either Service for 15 minutes, missing data breaching.

**Access.** Prometheus, Alertmanager and Grafana are ClusterIP only, reached with `kubectl port-forward` (loopback). Grafana keeps its login (the chart generates the admin password into its Secret and keeps it across upgrades), with anonymous access, sign-up and usage reporting off.

**Gaps kept on purpose.** There is no NetworkPolicy (§10.15), so any pod in the cluster can query Prometheus or create a silence in Alertmanager. The scrapes of kubelet and node-exporter skip certificate verification, as the chart does by default, because both serve self-signed certificates. CRDs are installed by the chart on first install; a chart major version that changes them needs the CRD step in the chart's `UPGRADE.md` first.

#### 10.17 Cache and calls between services

Until this point the only call between services was the frontend proxy reaching each backend. Now the services call each other, and two of them share a cache.

**Sessions belong to identity.** Only identity reads the `sessions` table. Every other service checks a bearer token by calling identity's `POST /internal/introspect`, shaped after RFC 7662: a form field `token`, answered with `{"active": true, "sub": <user id>, "exp": <unix seconds>}` or `{"active": false}` with no reason given. The other services' IAM roles no longer read `sessions` at all. Identity's own endpoints (`/me`, logout, password change) still read the table directly.

**Who may ask.** RFC 7662 requires the endpoint to authenticate its callers. Each calling service presents a projected Kubernetes service account token minted for the audience `identity` (mounted by the chart, rotated by the kubelet). Identity verifies it with the Kubernetes TokenReview API (its service account is bound to `system:auth-delegator`, which allows exactly that) and accepts only the service accounts listed in `INTROSPECT_ALLOWED_CALLERS`, which `deploy.sh` builds from the namespace map: video-catalog, social, upload and streaming. A verdict is reused for a minute. A caller identity refuses gets 401; a bad end-user token gets 200 with `active: false`. Outside a cluster identity refuses every caller unless started with `INTROSPECT_ALLOW_UNAUTHENTICATED_CALLERS=1`, which only local development sets. The frontend proxy refuses any `/internal/` path, and any `.` or `..` segment that could reach one, so a browser never gets to introspection.

**Failure behaviour.** Introspection has a 300 ms timeout and no retries: retrying in more than one layer multiplies the load on a dependency that is already struggling. If identity doesn't answer, an endpoint that requires a login returns 503 (`AppError::Unavailable`), and an endpoint that also serves anonymous callers (the catalog's channel listing, streaming's public playback) serves the caller as anonymous, which can only show less. Calls between services are recorded as `http_client_request_duration_seconds`, labelled by the called service. Timeouts come from measured latency, following the advice to set them from the dependency's p99.9 (10,000 calls at 50 per second inside the cluster): introspection 28 ms from the caller, `GET /users?ids=` 49 ms, `GET /stats?ids=` 73 ms. They are set above that because a caller's timeout must also cover what its dependency does when its own dependency fails: while Valkey fails over, every identity cache read waits out its 50 ms timeout before the DynamoDB read, so introspection gets 300 ms. The feed's lookups get 300 ms because a lookup that runs out only degrades the feed. Cache writes on the request path are made in the background, so a failing cache never adds to a request.

**Valkey.** Each regional cluster runs Valkey in the `cache` namespace with the official chart (`infra/modules/cache`, pinned) in Sentinel mode: one primary and two replicas, three Sentinels, and two HAProxy pods, each spread one per zone with PodDisruptionBudgets. The spread sets `minDomains`, so the third Valkey and Sentinel pods wait for a node in a third zone rather than doubling up in one: with two of three Sentinels in one zone, losing that zone stops any failover. Sentinel mode requires persistence (a primary restarting empty would be copied by its replicas), so each data pod has a 1 GiB encrypted volume. Memory is capped below the container limit with `allkeys-lru` eviction, which suits a cache.

**How apps connect.** The apps connect to the chart's HAProxy Service, not to Sentinel. HAProxy asks Sentinel which pod is the primary, forwards every connection there, and drops its connections when the primary changes; the client's connection manager reconnects on the next command. So the apps hold only their own Valkey credential, never the Sentinel login (which can reconfigure Sentinel), and need no Sentinel-aware client. Every cache command has a 50 ms timeout (Valkey answers in about a millisecond), and any error is a miss (`cache_requests_total`), so Valkey is a soft dependency: with it gone, identity reads DynamoDB as it did before the cache existed, and the catalog rebuilds its feed on every request.

**Credentials.** Each app logs in as its own ACL user that may only touch its own key prefix (identity `session:*`, video-catalog `feed:*`) with get, set and delete. The chart's own users (`default`, `haproxy`, `sentinel`) are never given to an app. Terraform asks Secrets Manager to generate every password at apply time and writes it with write-only arguments into Secrets Manager (the record) and into the Kubernetes Secrets the chart and each app read (an app's Secret lives in its own namespace), so no password is in Terraform state. Rotation is manual: bump `password_version`, apply, and restart Valkey and its clients.

**What is cached.** Identity caches introspection answers under `session:<sha256 of the token>`, so the cache never holds a usable token: an active answer for at most 60 seconds and never past the session's expiry, an inactive one for 5 seconds (short because a session created a moment ago in the other region may not have replicated yet). Logout and password change delete the entries they invalidate in the same request. The catalog caches the public feed, already joined with each video's channel name (identity's `GET /users?ids=`) and view count (social's `GET /stats?ids=`), for 30 seconds; one request per pod rebuilds it at a time. If either lookup fails, the feed is served without those fields, marked `degraded`, and not cached. The home page reads names and view counts from the feed; search results and comments still use the batch reads of §10.14 from the browser.

**Alerts.** The chart's PrometheusRules raise warnings only (no primary, fewer than two connected replicas, memory above 90% of `maxmemory`), because losing the cache slows pages but breaks none.

**Gaps kept on purpose.** The cache is regional, so after a logout in one region the other region may accept the token for up to a minute (the trade-off RFC 7662 §4 describes). The `default` Valkey user, which the chart's probes and exporter use, has full rights. Encryption and caller identity inside the cluster come from the mesh (§10.18).

#### 10.18 Service mesh (Istio)

Every pod in the app namespaces (`accounts`, `discovery`, `engagement`, `media`, `web`, `cache`) runs an Istio sidecar, so calls between them are mutually authenticated and encrypted, each service admits only the callers it names, and retries, timeouts and outlier detection live in the callers' proxies instead of the app code.

**Install.** `infra/modules/mesh` installs Istio's Helm charts (pinned) in sidecar mode: `base` (CRDs and the validating webhook, pointed at this revision), `cni` (the node agent that redirects each pod's traffic, so app pods need no `NET_ADMIN` init container) and `istiod` as a versioned revision (`1-32-1`) with two replicas in different zones and no autoscaler. Namespaces and pods select the control plane through the revision tag `prod-stable` (`istio.io/rev`), a small release of its own (`helm/mesh-tag`): a minor upgrade installs the next revision beside this one, moves a few workloads to it, then moves the tag and removes the old revision. A patch upgrade within a minor (1.32.1 to 1.32.2) is in place: the version changes and the revision name (`1-32-1`) stays, since the module holds one revision and renaming it would remove istiod before its replacement exists, and the fail-closed injection webhook would then block every new pod. Workloads pick up the new sidecar when they restart; Istio supports a control plane one patch ahead of its sidecars. Sidecars are Kubernetes sidecar containers, so the proxy is up before the app and before later init containers start, and Jobs finish on their own. New nodes start with the taint `cni.istio.io/not-ready`, which istiod removes once istio-cni runs there, so no pod starts before its traffic can be redirected. The injection webhook fails closed: while both istiod replicas are down, no pod can be created in a meshed namespace (alert `IstiodDown`, critical).

**Mutual TLS.** A mesh-wide PeerAuthentication (`helm/mesh-policy`) is STRICT, and each service's release carries its own, which wins for that workload. The one plaintext port is the frontend's app port, which the load balancer (outside the mesh) targets by pod IP; it stays PERMISSIVE, and the frontend's authorization admits plaintext there only from the public subnets the load balancer lives in. Outbound traffic to anything outside the mesh (AWS APIs, OpenSearch, the CDN) is allowed (`ALLOW_ANY`): Istio describes `REGISTRY_ONLY` as a way to find missing ServiceEntries rather than a security control.

**Who may call whom.** Each meshed namespace has an allow-nothing policy, and each service's release adds an ALLOW policy naming its callers by workload identity (`<namespace>/<service account>` in their certificate) on its container port. The calls are listed once, in `scripts/lib/mesh_values.py`, which also produces identity's `INTROSPECT_ALLOWED_CALLERS`, so the mesh and identity's own TokenReview check (§10.17), kept as a second layer, can't drift apart: only video-catalog, social, upload and streaming may call `POST /internal/introspect`; the frontend and the canary may call every backend except identity's `/internal/` paths; video-catalog may call identity's `GET /users` and social's `GET /stats`; the load-test Job (`monitoring/fortio`) only the routes it measures; Prometheus only `/metrics` on the metrics port. In `cache`, Valkey, Sentinel and HAProxy share one service account, so they may reach each other freely; identity and video-catalog reach only HAProxy's client port, and Prometheus only the exporter (`helm/cache-mesh`). Kubelet probes go through the sidecar's agent and aren't subject to these policies. Every policy shipped first in dry-run, and was enforced only after an hour with no would-be denials.

**Prometheus.** Prometheus (in `monitoring`, outside the mesh) runs Istio's certificate-only sidecar: it captures no traffic and writes a workload certificate that the ServiceMonitors of meshed workloads use for mutual TLS scrapes, so their metrics ports stay STRICT and admit only Prometheus. It also scrapes every sidecar's Envoy and agent stats (port 15020, outside the traffic capture) and istiod, and Grafana carries Istio's mesh, service, workload and control plane dashboards. The Rewind dashboard shows mesh retries, ejected replicas and 503s by Envoy response flag. Stats Istio leaves out by default (retries, outlier detection, connection-pool overflow, authorization decisions) are turned on with `proxyStatsMatcher`. Each Service port declares `appProtocol: http`: on an undeclared port Istio guesses the protocol per connection and passes Prometheus's HTTP/2 (negotiated over TLS) straight through, which an HTTP/1.1-only server such as the frontend's metrics endpoint can't read. The Valkey chart's exporter port can't be declared, so its ServiceMonitor turns HTTP/2 off.

**Retries and timeouts.** Retries happen in one layer, the mesh; the apps never retry. Only the read calls between services retry: `POST /internal/introspect` (it only reads), identity's `GET /users` and social's `GET /stats` get one retry on connect failures and gateway errors, within 290 ms in all, inside the callers' own 300 ms timeout (p99.9 latencies are 28, 49 and 73 ms, §10.17). Each try may use the whole 290 ms, so the retry only covers fast failures such as a refused or reset connection. A 140 ms per-try limit was tried first: the hourly canary in us-east-2 then saw a feed served degraded, because a first call from video-catalog to identity and social took more than 140 ms and both tries were cut. Every other route keeps Istio's default, which retries only when no request was sent. Each service's DestinationRule caps retries at 20% of the requests in flight (`retryBudget`) and ejects a replica after 3 failures its callers see themselves (connect failures, resets, timeouts) for 15 seconds, at most one of two replicas. HTTP answers don't count: a healthy replica answers 503 when one of its own dependencies is down, and ejecting it would only shrink the pool. Istio's default `maxEjectionPercent` of 10% would never eject one of two replicas. Zone-local routing, which outlier detection otherwise turns on, is off: with one replica per zone it would send each caller and its retries to the same pod. Measured with 40 calls a second to identity's `GET /users` and one identity pod's sidecar refusing connections (it stayed Ready): callers ejected it within seconds, and 9 of 6,000 calls failed (503, retries exhausted) before the third failure triggered the ejection. With Valkey's primary deleted under STRICT, a new primary took over in 3 seconds and 14,400 of 14,400 logged-in and feed calls succeeded.

**Warm-up.** A pod that serves calls between services opens its DynamoDB connection (and fetches its AWS credentials) before it takes traffic: identity since §10.17, social since the mesh rollout showed a new social pod's first `GET /stats` outlasting the 290 ms route timeout, which served the feed degraded.

**Gaps kept on purpose.** No NetworkPolicy, so a pod outside the mesh can still open a connection to any pod; the sidecar refuses it (STRICT, and no identity to allow). The frontend's app port takes plaintext from the load balancer's subnets rather than going through an ingress gateway, so the frontend can't require a gateway identity. Egress is open (`ALLOW_ANY`). Valkey's three components share one identity. Prometheus checks the CA of the certificates it scrapes but not their SPIFFE name (Istio's documented setup).

#### 10.19 Events (RabbitMQ)

The services tell each other what happened through RabbitMQ: transcode and video-catalog publish `video.published`, video-catalog publishes `video.deleted`, and social publishes `video.viewed` and `comment.created`. The first consumer is video-catalog itself, which drops its cached public feed when a video is published or deleted, so the change shows within a second or two instead of after the feed's 30-second cache expires. The SQS queues and EventBridge Pipes (§10.4, §10.6) stay as they are.

**Why the Pipes stay.** Each region runs its own broker and its services publish only their own writes, so a broker sees only its region's changes. The DynamoDB stream behind the Pipes sees every change in both regions (the tables are Global Tables), and the stream can't lose a write the table kept. So anything that must see every change, the search index and the cascade delete, keeps reading the stream, and RabbitMQ carries only events whose loss is cheap: a cache dropped a little late, and later an analytics count.

**Install.** `infra/modules/messaging` installs cert-manager (pinned, outside the mesh), then the RabbitMQ Cluster Operator and Messaging Topology Operator in `rabbitmq-system`. Neither operator ships a Helm chart, so `helm/rabbitmq-operators` carries their pinned release manifests, regenerated by `scripts/vendor-rabbitmq-operators.sh`, which drops the namespace (Terraform owns it), keeps the CRDs on uninstall, pins the images by digest and puts the operators on the arm64 nodes. Both operators' admission webhooks reject every RabbitMQ object until cert-manager has injected their CA bundle, so the release ends with a hook Job that waits for it. The cluster and everything in it are a second release (`helm/messaging`) in `messaging`: one RabbitMQ 4.4 cluster of three nodes, one per zone (topology spread with `minDomains`, as for Valkey), each with a 10 GiB encrypted volume and our own PodDisruptionBudget (the operator makes none). Nodes request 500m CPU and 1.5 GiB, below the operator's production minimum, because Rewind sends a few messages a second; the quorum queue write-ahead log is shrunk to fit (`raft.wal_max_size_bytes`). The cluster, its queues and its vhost carry `helm.sh/resource-policy: keep` and `deletionPolicy: retain`, so removing a release or an object never deletes queued messages. Both operators run one replica: while one is rescheduled, changes to RabbitMQ objects fail and the apply has to be rerun.

**Topology.** One vhost, `rewind`. Publishers send to the topic exchange `rewind.events` with the event type as routing key. Each consumer has its own quorum queue (`video-catalog.feed-invalidation`, bound to `video.published` and `video.deleted`) and its own dead-letter queue (`<queue>.dlq`, through the direct exchange `rewind.dlx`). Queue settings are policies, because queue arguments can't change once a queue exists: a delivery limit of 5 with retries delayed 1 to 30 seconds, at-least-once dead-lettering (which needs `overflow: reject-publish`), and a length limit; dead-letter queues are bounded and drop their oldest. A stream, `rewind.events.log`, is bound to `#` and keeps every event for 7 days: it lets an event be replayed, lets the canary see what the services published without consuming anyone's messages, and makes every routing key reach a queue, so a returned publish always means a bug.

**Events.** Each event is a CloudEvents 1.0 JSON document (`application/cloudevents+json`) with `type` equal to the routing key, the schema version in `dataschema`, and the region as an extension attribute. Events carry ids only: `video_id`, plus `comment_id` for comments. No user id (a video's channel id is its uploader's user id), no comment text. An event is published only for a real change: the writes that publish return the item's old status, so a redelivered transcode completion, a repeated status call or a second delete emit nothing. Ids are fixed where the change has a natural key (`comment.created:<comment id>`, `video.deleted:<video id>`), so a consumer can drop duplicates by id.

**Publishing is best effort.** A handler hands the event to an in-process buffer and returns; it never waits for the broker. A background task publishes each event as persistent and `mandatory`, waits up to 15 seconds for the broker's confirm, never retries a negative confirm (one full queue rejects a message the other queues already took), and reconnects with a jittered backoff. A connection can die silently (the mesh closes idle connections when its policy changes or a node restarts, and events are rare), so the task checks the connection and channel before each publish, and an event whose publish call itself failed is retried once on a new connection; an event whose confirm went missing is never retried, because the broker may have it. Every outcome is counted in `events_published_total`. The DynamoDB write stands, and its event is lost, when: the pod dies between the write and the confirm; the buffer is full because the broker is down, blocked by a resource alarm or slow; the broker rejects it; the confirm doesn't come in time; or the pod stops with events still buffered after 10 seconds of draining. A transactional outbox would close this window, at the cost of a table and a relay per publisher; Rewind's outbox for changes that matter is already the DynamoDB stream.

**Consuming.** Consumers ack by hand with a prefetch of 20. A malformed event is rejected without requeue and goes to the dead-letter queue at once. A failure that may pass (Valkey down) is rejected with requeue, which counts toward the delivery limit; after 5 it is dead-lettered. `basic.nack` with requeue is never used: since RabbitMQ 4.3 it doesn't count toward the limit, so a poison message would loop forever. Feed invalidation deletes the cached feed, then again 2 seconds later, because the feed is rebuilt from an eventually consistent index and a rebuild right after the first delete can still miss the change; an event older than the 30-second cache is acknowledged without work. Deleting a key twice is harmless, so duplicates need no bookkeeping.

**Stopping.** Every service now stops on SIGTERM. The binary is PID 1 in its container, where the kernel ignores a signal that has no handler, so until now a pod served until the kubelet killed it at the end of the grace period. A stopping pod keeps serving for 5 seconds so callers' proxies stop sending to it, finishes its in-flight requests, stops its consumer after the event it is on, and drains its publisher; services with queue workers wait 12 more seconds for the job in hand. All of it fits in the default 30-second grace period.

**Users.** Each app logs in as its own RabbitMQ user with no tags (no management access) and `configure` on nothing: the Topology Operator declares every exchange, queue and binding. Its `write` permission names only `rewind.events`, a topic permission limits the routing keys it may publish (social only `video.viewed` and `comment.created`), and `read` names only its own queue. The users, permissions and topic permissions live in `messaging`, not in the apps' namespaces: the Topology Operator doesn't check tags, so whoever can create a User object can create an administrator. The users are one Terraform map (`module "messaging"` in each env root), which also admits their service accounts on the AMQP port. Passwords work as for Valkey (§10.17): Secrets Manager generates them, write-only arguments put them in Secrets Manager, in the labelled Secret the operator imports into RabbitMQ, and in the app's own namespace; rotation is bumping `password_version`, applying, and restarting the clients. The operator's own administrator, whose Secret stays in `messaging`, has full rights on `rewind`. There is no `guest` user and anonymous login is off; under a sidecar every client connects from 127.0.0.6, which RabbitMQ would treat as local.

**Mesh.** `messaging` and `rabbitmq-system` are meshed with their own mTLS and dry-run settings (`messaging_mtls_mode`, `messaging_authorization_dry_run`), so they join PERMISSIVE and in dry-run while the rest of the mesh stays enforced. In `messaging`, allow-nothing plus: the nodes' own service account between nodes (epmd 4369, distribution 25672, CLI tools 35672 to 35682, stream replication 6000 to 6009), both operators on the management port 15672, Prometheus on 15692, and the client map's service accounts on 5672; TCP rules can name only principals and ports. The operators run sidecars so their management calls carry an identity, except on the webhook port 9443, which the API server calls from outside the mesh. Istio sends traffic to a pod's own address with mutual TLS only on ports some Service declares; anything else leaves as plaintext, which STRICT refuses. The nodes reach each other's pod addresses for stream replication (narrowed to ports 6000 to 6009) and for the CLI tools' distribution ports, which the operator's headless Service doesn't list: under STRICT, `rabbitmqctl list_queues` timed out on queues led by other nodes until a second headless Service (`rewind-mesh-ports`) declared them. The Cluster Operator also calls each node by its own name on 15672, so a ServiceEntry and an `ISTIO_MUTUAL` DestinationRule per node send those calls with mutual TLS. The mesh is the only encryption: RabbitMQ's own TLS is off.

**Monitoring.** A ServiceMonitor scrapes each node's metrics over mutual TLS, plus per-queue depth and consumer counts from `/metrics/detailed`. The alerts are the operator project's (resource alarms, no majority of nodes ready, missing distribution links, disk predicted to run out, file descriptors, unroutable messages) plus Rewind's: a dead letter, a backlog, a queue with no consumers, events lost at publish, feed invalidation receiving nothing while video events are confirmed, and missing metrics. All are warnings: RabbitMQ is a soft dependency. Grafana carries RabbitMQ's overview, quorum queue and Erlang distribution dashboards (from the 4.4.1 release).

**Drills.** `scripts/rabbitmq-drill.sh` runs each drill from the canary image as its own broker user, with STRICT mTLS and enforced authorization. Measured in both regions (December 2026): losing a node while 10,000 messages are published to a quorum queue lost no confirmed message, whether the pod was deleted gracefully or killed (at most 1 publish ended in an error, and all 10,000 were read back). A poison message was dead-lettered within half a second and `RabbitMQDeadLetters` fired about 3 minutes later. A publish with a routing key outside the user's topic permission got `ACCESS_REFUSED`, and a pod whose service account isn't in the client map couldn't connect. With the broker unreachable, the deep canary failed only its events step: every request still succeeded, and the events published meanwhile were counted as `unavailable`.

**Gaps kept on purpose.** Events are regional, so a consumer in one region never hears about the other region's writes. Publishing is best effort (above). RabbitMQ's own TLS is off and Erlang distribution relies on the mesh, so the `messaging` allow list is what keeps anything but the nodes off the distribution ports, which give full control of the cluster to whoever reaches them with the Erlang cookie. Both operators can read every Secret in the cluster, and the Cluster Operator can exec into any pod (their release ClusterRoles). The operators share one administrator user. Each operator runs one replica.

#### 10.20 Analytics lake

**What it is.** A per-region data lake of view and delete events, and a nightly trending list built from it. analytics-ingest (namespace `data`) consumes its own quorum queue `analytics-ingest.events` and sends each event to Amazon Data Firehose, which converts it to Parquet with the Glue table's schema and writes it to the lake bucket under `events/dt=YYYY-MM-DD/`. Athena reads the table through partition projection, so no partitions are ever registered. The `trending` CronJob (the same image, `service trending`) queries the lake every night at 01:30 UTC and writes this region's item in the `trending` Global Table. Everything but the table is regional (`infra/modules/analytics`); the table is in `infra/data`.

**What goes in.** The queue is bound to `video.viewed`, `video.deleted`, `canary.ping` (the shallow canary's hourly ping, the lake's heartbeat) and `drill.lake` (drills only). analytics-ingest never forwards the raw event: it builds one flat record from an allowlist, `id`, `event_type`, `video_id`, `region` and `event_hour` (the event time cut to the hour). Exact times and comment ids are left out because they could be lined up with a user's view history or a comment's author. It also refuses any event whose id doesn't have the shape its type is published with (a random UUID, `video.deleted:<video_id>`, `canary.ping:<uuid>`), because `comment.created` and `video.published` ids carry a comment id and a millisecond time; such an event is dead-lettered. The columns are listed once, in `infra/modules/analytics/schema.json`, which Terraform turns into the Glue table and analytics-ingest's tests check its records against. Firehose drops fields the schema doesn't list, but records it can't convert land raw under `errors/`, so the allowlist has to hold in analytics-ingest; adding a column starts storing that field at once.

**Nothing that reached the queue is lost.** A batch is sent with `PutRecordBatch` at 500 records, 3.5 MB or 5 seconds, whichever comes first, with one call in flight. A call can succeed while failing some records, so each delivery is acked only when Firehose returns a record id for it, and only failed records are sent again, with capped, jittered backoff and no attempt limit. A pod killed at any point leaves its unacked deliveries to be delivered again; Firehose delivers at least once anyway, so every query deduplicates on `id`. If a batch still isn't accepted after 10 minutes, analytics-ingest cancels its consumer, hands everything it holds back with `basic.nack` and requeue (which, since RabbitMQ 4.3, doesn't count toward the delivery limit, so a Firehose outage can't dead-letter good events), and consumes again a minute later. The queue's policy pins the consumer timeout at 30 minutes so the broker never cancels a consumer first. On SIGTERM it stops consuming, gives the batch 8 seconds, and hands back what wasn't accepted. The queue holds up to 500,000 events; a multi-day Firehose outage fills it, and then every publisher's events are refused (overflow `reject-publish`, needed for at-least-once dead-lettering). Publishing stays best effort (§10.19): an event lost at publish never reaches the lake.

**When it lands.** Format conversion needs a buffer of at least 64 MiB, so at Rewind's volume the 300-second buffer interval decides: an event is in S3 about 5 to 6 minutes after it's published. `dt` is the UTC day Firehose received an object, not the event's day, so queries read one day more than they need and filter on `event_hour`.

**Trending.** A video's score is its views in the 7 days up to the run, each weighted by half for every 2 days of age. Videos with fewer than 5 views, and any video deleted in the last 30 days, are left out, and the top 50 are kept. The item (`region`, `as_of`, `computed_at`, `videos`) is written only if no newer day's result is there; a rerun the same day replaces it. A run that finds nothing qualifying leaves the item as it is. Views are recorded for every video, unlisted and private ones included, so the item holds ids only and a reader must show a video only after the catalog's public-only check.

**Access.** The lake bucket uses SSE-S3, blocks public access, enforces bucket-owner object ownership and refuses requests without TLS; objects expire after 30 days (`errors/` after 7, Athena results after 1). Firehose writes with its own role (the bucket's `events/` and `errors/`, the Glue table, its log stream). analytics-ingest may only call `PutRecordBatch` on its stream. The trending job may run queries only in the `rewind-dev-analytics` workgroup, which enforces its settings (engine version 3, a 1 GB scan cap per query, results in the lake bucket), and may write only its own region's item. analytics-ingest's broker user reads its queue and may not publish. The `data` namespace is meshed and runs at the restricted Pod Security level; its pods run as a non-root user with a read-only root file system and opt out of the CloudWatch add-on's language agents.

**Alerts.** Two hours without a Firehose delivery to S3 (the hourly heartbeat makes silence an outage) or data older than 15 minutes in the stream page; records that fail conversion and throttling open a ticket. `TrendingStale` (a warning, since the up next rail keeps its last copy) fires when the job hasn't succeeded for 26 hours, or never has; put failures, events held over a minute and pauses are warnings.

**Drills.** `scripts/rabbitmq-drill.sh lake` publishes drill events while killing one analytics-ingest pod gracefully and the other abruptly, then checks with Athena that every confirmed event is in the lake. `firehose-deny` denies analytics-ingest's `PutRecordBatch` for 3 minutes while events flow: nothing may be dead-lettered, and every confirmed event must arrive once the deny is lifted. `analytics-publish` checks analytics-ingest's broker user can't publish.

**Gaps kept on purpose.** SSE-S3 rather than a customer managed key, so there is no key policy as a second gate. No bucket versioning, object lock or access logging, and no CloudTrail data events, so reads of the lake aren't logged. No Lake Formation: access stops at IAM and the table. No VPC endpoints for Firehose or Athena; their calls leave through NAT over TLS. The account's `primary` workgroup stays uncapped for people with admin access. Athena results go to a prefix in the lake bucket rather than Athena-managed storage, which needs a newer AWS provider. View counts can be inflated, since `POST /videos/{id}/view` accepts any caller. Only the `data` namespace runs at the restricted Pod Security level.

#### 10.21 Recommendations (up next)

**What it is.** The watch page's "Up next" rail: up to 12 videos for the one being watched (the anchor). The recommendations service (namespace `discovery`, port 8088, two replicas in different zones) answers `GET /recommendations?video_id=&limit=` (1 to 20, default 12) with `{"videos": [...], "degraded": bool}`, each video a card (`video_id`, `channel_id`, `title`, `thumbnail_url`, `duration_seconds`, `created_at`, `views`) plus a `reason`. It is anonymous: the frontend proxy doesn't forward the caller's token to it, the handler reads no headers, and its calls to catalog and social carry none. Nothing is personalized and no user data is read.

**Where candidates come from.** Three sources, merged round robin and without repeats: the anchor's channel (catalog's anonymous channel listing, at most 4), this Region's trending result (§10.20, the first 20 entries) and the recent feed (the first 20). Search isn't a source. The trending item is held in memory and reread every 10 minutes (plus jitter) in the background, never on a request; an absent item or an old one just means fewer candidates.

**Only public videos.** Trending holds private and unlisted ids (anyone can push an id into it with anonymous views), so every answer is checked at request time: catalog's `GET /videos?ids=` returns only items whose raw `status` is exactly `published` and `visibility` exactly `public`, with strongly consistent reads, and ignores the caller. A video made private in this Region drops out at once; one made private in the other Region drops out once the change replicates. recommendations checks each card again and never answers the anchor. An anchor that isn't public answers exactly like a missing one, from the same anchor-free list and with nothing from its channel, so the rail doesn't reveal that a private id exists.

**Cache.** Each pod caches candidate ids (never cards) for 5 minutes, 30 seconds when a source failed, in up to 1,000 entries: one per anchor confirmed public, and one shared entry for every other anchor. One request per key per pod rebuilds it; the others wait for it. A cache hit still runs catalog's check, so a cached list can't serve a video that has since gone private.

**Failures.** Catalog's check is the one hard dependency: if it fails or misses the deadline, the answer is 503 `catalog unavailable` and the watch page shows no rail. The channel listing, the feed, social's view counts and the trending read are soft: their failure marks the answer `degraded`, and with all of them down the answer is 200 with no videos. Degraded means a source failed on this request, or the trending read has had no success for 26 hours (or none since start, after an error). The deadline is 400 ms on a cache hit and 1 s on a miss; each call to catalog or social has 300 ms. Over 32 requests in flight per pod are refused with 503 `overloaded`; `/health` isn't limited. Error bodies are fixed strings: an upstream error's text (which includes the URL, and so candidate ids) goes only to the log, with the URL stripped. The browser gives up on the rail after 2 s. The mesh gives recommendations one try (no retry on a 5xx) and catalog's `?ids=` route one retry within 290 ms.

**Alerts.** `recommendations-broken` (5xx above 3 in 5 minutes) opens a ticket, and the service is in the 5xx and p95 latency sets. Prometheus warnings: degraded answers, shedding, no successful trending read for 26 hours, and a trending result older than 27 hours (quiet weeks cause that too).

**Canary.** Each Region has two never-deleted fixtures owned by its canary user, one private and one unlisted, both published, with fixed ids set in the env root (`canary_fixtures`), which also limits the canary's direct reads to them. The deep tier (now daily) rewrites them and records 6 views on each, so the nightly job ranks them; it also makes its run's video public and then private again and checks catalog's batch read and the rail follow within 10 seconds. The shallow tier checks the rail on a real feed video (every answer public by catalog's own `GET /videos/{id}`), that `?ids=` returns none of the fixtures, that a rail anchored on a fixture answers without its channel, and, once a fixture is in trending, that the rail still leaves it out. A check whose fixtures are missing is skipped, not passed, and a step skipped in nearly every run for 3 days opens a ticket.

**Drills.** `scripts/recommendations-drill.sh` drives the rail at 20 requests a second while it denies social to recommendations in the mesh (answers stay 200, degraded), denies the trending read in IAM (the same), delays or fails catalog for recommendations only through a fault in catalog's own VirtualService (503 within the deadline; the watch page's own catalog calls are unaffected), deletes a pod (under 1% failed), or pushes it past its in-flight limit (shed with 503, `/health` fine). RabbitMQ isn't a dependency, so there is no broker drill.

**Gaps kept on purpose.** No visibility-change event: the feed's own 30-second cache can still list a video made private until it expires, though the rail's check drops it. Envoy logs every response of 400 or more with its full path, so a failed `?ids=` call puts candidate ids, private ones included, in the sidecar logs operators can read. `discovery` runs at the restricted Pod Security level in warn and audit only, since catalog and search don't pass it yet. Social still serves a private video's comments and stats by id (§10.2).

#### 10.22 Integration tests on AWS Emulator

The Rust integration suites (`cargo test --all -- --test-threads=1`) run in CI against AWS Emulator, a local emulator of the AWS APIs, for DynamoDB, S3 and SQS. OpenSearch, Valkey and RabbitMQ stay real containers. AWS Emulator was chosen over DynamoDB Local and LocalStack because it signs and checks requests like AWS, serves HTTPS, and creates and deletes tables asynchronously, so the suites exercise the same signing, TLS and table lifecycle the services see in the cloud.

**One test environment.** `shared::testenv` (feature `test-support`, enabled only from each crate's dev-dependencies) is the single place a suite gets its environment. `init()` always forces `TABLE_PREFIX=test_`, `DISABLE_SES=1` and `us-west-2`; it keeps any `DYNAMODB_ENDPOINT`, `S3_ENDPOINT` and `SQS_ENDPOINT` already set and otherwise defaults to DynamoDB Local on :8000 and LocalStack on :4566; and it sets fake static keys only when `AWS_SHARED_CREDENTIALS_FILE` is unset, because environment keys beat the credentials file and the emulator only accepts the per-run keys it writes there. So a plain `cargo test` still runs against DynamoDB Local and LocalStack, and the emulator is chosen by the environment alone.

**Tables wait, never sleep.** `create_table` waits until the table and its indexes are ACTIVE, treats "already exists" as fine and fails on anything else; `delete_table` waits until DescribeTable says the table is gone, and waits out a table still being created. Suites that need their own indexes delete and recreate side by side (`delete_tables`, `create_tables`), since each step takes about a second or two on the emulator.

**TLS.** The emulator makes a new certificate on every start. The AWS SDK trusts it through `SSL_CERT_FILE`, which the SDK reads once per process, so it is exported before `cargo test` starts and never set from a test. Requests a test sends itself (presigned S3 PUTs) use `testenv::http_client()`, a rustls client that adds the certificates in `SSL_CERT_FILE` as roots; the platform TLS stack on macOS ignores that file.

**Running it.** CI installs a pinned, signature-checked emulator package, compiles the tests first and only then starts the emulator (its idle timeout counts from launch and deletes its keys and certificate when it fires), on 127.0.0.1 with authentication on and telemetry off, and exports `AWS_ENDPOINT_URL`, the three service endpoints, `SSL_CERT_FILE`, `AWS_SHARED_CREDENTIALS_FILE` and `AWS_EC2_METADATA_DISABLED`, with no static keys. `scripts/test-emulator.sh` does the same on a laptop: there is no macOS build, so it runs the pinned release in a finch container built from `docker/aws-emulator/Dockerfile`, published on 127.0.0.1 only, with the emulator's file directory mounted so the host reads the certificate and keys. Local development (`scripts/dev.sh`) stays on DynamoDB Local and LocalStack; see `docs/TASKS.md`.

#### 10.12 Status

The MVP and all the post-MVP work above are built and live in both regions, now behind SSO on a single
hostname (§10.13). **Remaining and future work — CI/CD, Phase-4 resilience drills, and the deferred follow-ups — is tracked in `docs/TASKS.md`.**
