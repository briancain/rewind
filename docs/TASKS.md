# Rewind — Tasks & Backlog

The living task list for Rewind. **`DESIGN.md` describes the system as-built (timeless); this file
tracks work that isn't done yet.**

**Conventions (keep this file bounded):**
- Only **open** work lives here. When a task ships, fold the design into `DESIGN.md` (present-tense,
  as-built) and **delete the task from this file** — git history is the record of what/when.
- Don't track completed milestones or dates here or in `DESIGN.md`; that's what `git log` is for.
- New work starts as a task here, not as a new section in `DESIGN.md`.

---

## This round

**The platform is behind SSO on a single hostname, and the content CDN requires a signed cookie.** See
`DESIGN.md` §10.13. What's left:

- [ ] **Signed-cookie ABR for private video.** Private video is still a presigned progressive MP4, so it
  has no adaptive bitrate. The signing machinery now exists (§10.13) and could be scoped per-viewer.

- [ ] **Manual on-demand canary runs page the on-call topic.** A one-off `scripts/canary.sh shallow`
  emits to the same metrics the alarms watch, so a failing manual run alarms as if it were scheduled.
  Worth separating if it becomes noisy.

---

## Next up (after this round)

- [ ] **Enforce Pod Security `restricted` in `discovery`.** It runs at warn and audit only, since
  catalog and search don't pass yet. Give them the security context recommendations and
  analytics-ingest use (non-root user, read-only root, no capabilities, `RuntimeDefault` seccomp,
  no service account token), then add `enforce`.
- [ ] **A visibility-change event.** Nothing is published when a video's visibility changes, so the
  feed's 30-second cache can still list a video made private until it expires. The rail is safe (it
  checks every answer with catalog); the feed isn't.
- [ ] **Social answers for private videos by id.** Anyone with a private video's id can read its
  comments and stats from social, and any signed-in user can comment on it (DESIGN §10.2). Social
  needs the same owner check catalog's `GET /videos/{id}` has.
- [ ] **A query-free Envoy access log for `discovery`.** The sidecars log the full path of every
  response of 400 or more, so a failed `GET /videos?ids=` writes candidate ids, private ones
  included, into the application log group. Check whether Istio's access log format can drop the
  query string.
- [ ] **Shallow canary `events` step flakes.** About once every 1 to 2 days per region the step
  fails with `PRECONDITION_FAILED - stream queue 'rewind.events.log' ... does not have a running
  replica on the local node` (or `INTERNAL_ERROR`). It never fails twice in a row, so the alarm
  doesn't fire. The stream reader connects to whichever broker node the Service picks; find why that
  node's stream replica isn't running and fix it, or have the reader retry on another node.
- [ ] **Fold the region-routing check into the deep canary tier.** The shallow tier already asserts
  in-region routing (the `region-routing` step); add the same check to `deep`.
- [ ] **Assert CDN edge invalidation in the deep canary tier.** The deep canary already deletes its
  seeded video through the real §10.6 cascade and verifies the *origin* (DDB rows + S3 objects) is
  reclaimed, but it does not check that the deleted video's paths were purged at the *edge* (the
  §10.6 `delete-cleanup` CloudFront invalidation). After the cascade-delete step, assert an
  invalidation covering the video's `hls/`, `mp4/`, `thumbnails/` prefixes was issued for the
  distribution — the light version is `cloudfront:ListInvalidations`/`GetInvalidation` (needs that
  read-only grant added to the canary IRSA role), confirming the worker issued it; a stronger version
  would prime an edge-cached object and poll a `cdn.<domain>` GET to 403/404 through invalidation
  propagation (slower, flake-prone — likely the heavier lifecycle canary below).
- [ ] **Phase 4 — multi-region resilience drills (NGRH analysis).** Regional fail-away (health-check
  → Route 53 shift), kill a region mid-transcode → confirm the survivor's stuck-`processing`
  reconciler alarms, observe CRR lag/RTC metrics, CloudFront origin-group failover under a regional
  S3 outage. Also validate the in-region resilience added after the node-rotation incident: drain a
  node → confirm PDBs + `/health` target draining keep it graceful (no ALB 5xx) and that
  `alb-elb-5xx` fires when targets are genuinely unhealthy; kill one AZ → confirm the zone
  anti-affinity (2-AZ spread) keeps the region serving without a cross-region failover.
- [ ] **CI/CD pipeline.** Automate build → test → push → deploy on git push. Today deploys run from a
  laptop via `deploy.sh` (CI runs on every push, but there's no automated CD).
- [ ] **Upload requests arrive twice.** In the July and August upload logs every `/uploads/initiate`
  and `/uploads/complete` shows up as a pair about 0.3 s apart on the two pods, and a second
  `/complete` after the first one finished returned 500 (now a 4xx). Find whether the browser, the
  frontend proxy or a retry sends the copy, and make the client send each call once.
- [ ] **Deletion protection on the us-east-2 table replicas.** The home-region tables have it, but
  the `replica` block in AWS provider 5.x has no `deletion_protection_enabled`, so a replica can still
  be deleted. Move `infra/data` to provider 6.x (which adds it) and set it on every replica.
- [ ] **Page the comments list.** `GET /videos/{id}/comments` returns every comment in one Query
  (up to DynamoDB's 1 MB page) and sorts them in social. Paging newest first needs a GSI on
  `video_id` + `created_at`; every comment already has `created_at`, so the index backfills itself.
- [ ] **Make email uniqueness atomic.** `/register` checks the `email-index` GSI and then writes, so
  two registrations of one email with two invite codes at about the same time both succeed, even in
  one Region (DESIGN §10.5). Add an email lock item (PK = normalized email) to the registration
  transaction, conditional on not existing.
- [ ] **`cargo test -p identity` doesn't compile on its own.** `identity/src/password.rs` uses
  `rand_core::OsRng`, whose `getrandom` feature only gets switched on when a crate that depends on
  `rand` (catalog, streaming, recommendations) is built in the same command. `cargo test --all`, CI
  and the image build (`--bin identity`) are fine; `-p identity` and `-p social` alone fail. Enable
  the feature in identity's own `Cargo.toml` (argon2 `std`, or `rand_core` with `getrandom`).
- [ ] **Seed more fair-use content.** Find 4–5 more free / fair-use / public-domain videos from the
  internet and upload them so the live platform feels more fully featured (better feed, search, and
  surf experience). Verify licensing (CC0 / CC-BY / public domain) and attribute where required.

## Deferred (intentional — with rationale)

- [ ] **Local development on AWS Emulator.** The integration tests run on AWS Emulator (DESIGN
  §10.22), but `scripts/dev.sh` and `docker-compose.yml` still use DynamoDB Local and LocalStack.
  Deferred because the emulator serves HTTPS only, with a self-signed certificate it makes anew on
  every start: the browser would have to trust a new certificate after each restart before a
  presigned upload goes straight to S3, and the certificate names only localhost, 127.0.0.1 and ::1,
  so compose containers that reach it by service name fail TLS. Its state is also in memory only,
  so seeded data goes with each restart. Revisit if the emulator gets a stable or configurable
  certificate.

- [ ] **Log-pipeline heartbeat for the CDN access log.** The `cdn-content-errors` alarm is a metric
  filter, so it fails *silent* — a broken CloudFront log delivery or a drifted field name makes it stop
  firing rather than alert. This is the same exposure the application log group's `IncomingLogEvents`
  heartbeat covers (DESIGN §10.8), and the fix is the same shape: alarm on `AWS/Logs
  IncomingLogEvents` for `rewind-dev-cdn-access-logs` hitting zero, with
  `treat_missing_data = breaching`. Deferred because the threshold needs a real baseline first — this
  distribution's traffic is a bot trickle plus occasional playback, so "zero events" is a plausible
  quiet period rather than a broken pipeline, and picking a window that doesn't flap needs a few days
  of observed volume. The metric-based `cdn-5xx-error-rate` alarm is log-independent and still covers
  the edge in the meantime.

- [ ] **A NAT gateway per AZ.** Each Region's private subnets share one NAT gateway in the first AZ
  (`infra/modules/vpc`), so losing that AZ cuts SQS, STS, Secrets Manager, MediaConvert, Firehose,
  CloudWatch and image pulls for the whole Region (DESIGN §10.1). The fix is a NAT gateway and a
  private route table per AZ: two more NAT gateways and Elastic IPs per Region, about $73/month per
  Region before data charges. Interface endpoints can't replace NAT here, since images also come from
  ghcr.io and public registries, and about ten of them cost more (about $22/month each per Region over
  3 AZs). Deferred: the other Region still serves, and the Phase 4 drills should show whether the
  AZ-loss case is worth the cost.

- [ ] **Automated, capped re-drive for stuck transcodes.** Build only *if* the stuck-`processing`
  alarm proves noisy. Additive on the existing detect+alarm sweep: SQS-send IRSA +
  `redrive_attempts`/`last_redrive_at` cap + re-enqueue, partitioned to the raw-owner region.
- [ ] **Signed-cookie private ABR ("the right way").** Adaptive HLS for *private* videos via
  CloudFront signed cookies (key group + cookie signing in streaming after the owner check).
  Deferred for the crypto + cross-origin-cookie + CORS-credentials complexity. Today private =
  presigned progressive MP4.
- [ ] **Heavier upload→transcode→play→delete lifecycle canary.** Exercises a real MediaConvert run
  end-to-end; slower + less frequent than the current `deep` tier (which seeds a published video).
  Nothing scheduled completes a real upload today: `deep` initiates one and lets the raw bucket abort
  it, so a broken `/uploads/complete` (an IAM grant, ListParts) is caught only by a person uploading.
- [ ] **Per-service cascade-cleanup fan-out.** Decompose the single `delete-cleanup` worker into
  per-service consumers (EventBridge bus → per-service FIFO queues + scoped IRSA). Only when real
  teams/scale justify it — multi-region does **not** require it.

- [ ] **Parameterize the Terraform state backend for forks.** Every root's `backend "s3"` block
  hardcodes `bucket = "rewind-terraform-state"` / `dynamodb_table = "rewind-terraform-locks"` /
  `profile = "rewind"` / `region = "us-west-2"`, and Terraform backend blocks **can't** take
  variables (they're resolved before vars exist). The state bucket name is globally unique in S3, so
  a fork can't reuse it. Fix with partial backend config: strip those to a bare `backend "s3" {}` and
  generate a per-fork (gitignored) `backend.hcl` from an `init.sh`, committing a `backend.hcl.example`
  — the pattern we've used in other projects. Deferred from the open-sourcing tfvars pass (which
  already moved `domain` / `admin_role_arn` / `alert_email` to per-root `terraform.tfvars`) because it
  changes `terraform init` ergonomics across all 7 roots and the `remote_state` data-source reads.
  Intentionally NOT changed by either pass: the `rewind` project-name prefix and the `rewind` AWS
  profile default are kept as-is.

- [ ] **Presigned multipart part-URL expiry hardening (large uploads).** Upload presigns every part
  URL with a fixed `expires_in` of 1h (`upload/repo.rs`) but signs with the pod's IRSA credentials,
  whose remaining lifetime is shorter — the AWS SDK logs `EXPIRATION_WARNING` at initiate time. A
  presigned URL is only valid for `min(expires_in, remaining-credential-life)`, so a genuinely large
  upload (the 5 GB max ≈ 1000 parts uploaded sequentially over many minutes) can have later part PUTs
  start returning `403 ExpiredToken` mid-upload once the signing credentials lapse, then `/complete`
  fails on the missing parts. Deferred because it did **not** cause the observed `/complete` failures
  (those were the swallowed-error bug, now fixed — uploads that finish inside the credential window
  are unaffected), and a correct fix is architectural rather than a one-liner: naively capping
  `expires_in` to the credential lifetime only *shortens* the valid window and can make large uploads
  fail sooner. The real fix is lazy/batched presigning (a "get URLs for parts N..M" endpoint the
  client calls as it advances) and/or a longer IRSA session, which needs its own design pass
  (batch size, session duration, resumable-upload UX) and a near-expiry-credential test. Only matters
  once real multi-GB uploads happen.

- [ ] **Stuck-draft reconciler + `Rewind/Upload StuckDrafts` alarm.** Nothing alarms on a video that
  is created (`status=draft`) but whose upload never completes — it just lingers as a draft (as the
  "Bunny Part 2" incident did, silently). Direct analogue of the existing per-region transcode
  (`StuckTranscodes`) and deletion (`UnreclaimedDeletions`) reconcilers: a CronJob scans the `videos`
  Global Table for `status=draft && created_at` older than a threshold, emits `Rewind/Upload
  StuckDrafts` (per Region, every run incl. 0 so it self-clears) + a `notBreaching` alarm. Deferred
  because it is net-new infra (new CronJob + scoped read-only IRSA + Helm wiring), and the real-time
  signal from surfacing the `/complete` error + the new `upload-failing` CX alarm already makes a
  failing-upload wave visible when it happens — the reconciler only adds the slower "abandoned draft"
  detection. Also needs a design decision first (detect-and-alarm only, mirroring the other two
  reconcilers, vs. auto-cleaning old drafts — which overlaps legitimate long-lived drafts and the raw
  bucket's abort-incomplete-MPU lifecycle).

- [ ] **ALB access logs to S3.** Request attribution is now covered twice (WAF request logs + the
  client IP on every service's request span — see DESIGN §10.8), so the ALB's own access log is
  additive rather than required: it would add response-side fields (`elb_status_code`,
  `target_processing_time`, TLS cipher, `trace_id`) that the application logs largely already carry
  keyed by `request_id`. Deferred because enabling it needs a new S3 bucket + the ELB log-delivery
  bucket policy **and** a change to the `alb.ingress.kubernetes.io/load-balancer-attributes`
  annotation on the Ingress that provisions the live ALB — the riskiest edit in the observability
  set for the smallest marginal gain. Worth doing when a question needs ALB-side timing (e.g.
  distinguishing target latency from ALB queueing during a flood).

## Future ideas

- [ ] **Content moderation + site admin.** No admin/moderation capability exists today — no way to
  take down an inappropriate video or comment, and no admin role. **Needs a design-iteration pass;
  open questions to resolve before building:**
  - **Admin model:** elevate ("grace") an existing user to admin via a role/flag on `users`, vs. a
    dedicated standalone admin account? How is the first admin bootstrapped?
  - **Authz:** how do services check admin (a claim in the session, a `role` attribute, a separate
    admin-only service/route)? How does it interact with the invite-only gate?
  - **Moderation actions:** takedown of a video (reuse the soft-delete cascade?) vs. comment removal;
    soft hide vs. hard delete; reversibility; audit trail of who actioned what.
  - **Surfacing:** is there an admin UI, or CLI/scripts only (matching the break-glass
    password-reset pattern)? Reporting/flagging flow for users, or admin-initiated only?
  - **Scope for the demo:** likely a minimal admin role + takedown, not a full trust-and-safety
    stack — define the MVP slice during the design pass.

- [ ] **ARC Region Switch (one-click regional failover).** AWS Application Recovery Controller
  routing controls + safety rules, in Terraform. **Needs a design-iteration pass with the team to
  align on what it actually does for us** — latency + health-check routing already auto-fails-away,
  so scope/value (operator-initiated failover, safety rules, the 5-endpoint cluster cost) must be
  defined before building.
- [ ] **Canary search-term tuning.** Set a stable `CANARY_SEARCH_TERM` and flip
  `searchExpectHit=true` once a known seed term reliably exists.
- [ ] **Real email flows (verification + forgot-password).** Requires SES production access or
  Amazon Cognito. Only worth it if Rewind ever goes public (it's an invite-only demo; the invite
  code is the real gate, and SES is in sandbox).
- [ ] **Dedicated fault-injection self-test for the stuck-transcode detector.** If ever wanted, build
  it as a separate component emitting under a non-paging metric dimension — *not* bolted into the
  blackbox canary (which can't trigger the CronJob / Scan videos / read CloudWatch).
