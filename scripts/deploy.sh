#!/bin/bash
# scripts/deploy.sh — Build, push to ECR, and deploy services to EKS
set -e

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
# Region is selected via the REGION env var (default us-west-2) so the same script deploys to either
# region's cluster: `REGION=us-east-2 ./scripts/deploy.sh [TAG]`. TAG stays the first positional arg.
REGION="${REGION:-us-west-2}"
TF_DIR="$ROOT/infra/environments/dev/${REGION}"
TAG="${1:-$(git -C "$ROOT" rev-parse --short HEAD)}"
PROFILE="rewind"

if [ ! -d "$TF_DIR" ]; then
  echo "✗ No environment directory for region '$REGION' (expected $TF_DIR)" >&2
  exit 1
fi
echo "▶ Target region: $REGION  ($TF_DIR)"

# Tee everything (stdout + stderr) to a timestamped /tmp log so a deploy can be followed live and
# shared/inspected afterward. Override the path with DEPLOY_LOG=... if desired.
LOG_FILE="${DEPLOY_LOG:-/tmp/rewind-deploy-${REGION}-$(date +%Y%m%d-%H%M%S).log}"
exec > >(tee -a "$LOG_FILE") 2>&1
echo "▶ Logging to $LOG_FILE"

SERVICES=(identity video-catalog recommendations upload transcode streaming social search delete-cleanup)

echo "▶ Reading Terraform outputs..."
TF_OUT=$(cd "$TF_DIR" && terraform output -json)

tf() { echo "$TF_OUT" | python3 -c "import sys,json; print(json.load(sys.stdin)$1)"; }

# Each workload runs in its owning team's namespace, set once in the env root's service_namespaces
# map. ns <workload> prints it; svc_url <service> is that Service's in-cluster address, which the
# frontend proxy and the canary call. The full name is needed because callers sit in other namespaces.
if ! echo "$TF_OUT" | python3 -c "import sys,json; sys.exit(0 if 'service_namespaces' in json.load(sys.stdin) else 1)"; then
  echo "✗ $TF_DIR has no service_namespaces output. Run terraform apply there first." >&2
  exit 1
fi
ns() { tf "['service_namespaces']['value']['$1']"; }
svc_url() { echo "http://$1.$(ns "$1").svc.cluster.local:3000"; }
NAMESPACES=$(echo "$TF_OUT" | python3 -c "import sys,json; print(' '.join(sorted(set(json.load(sys.stdin)['service_namespaces']['value'].values()))))")
# A missing entry would make ns print nothing and helm fall back to the default namespace, so check
# every workload this script deploys before building anything.
for w in "${SERVICES[@]}" transcode-reconcile delete-cleanup-reconcile frontend canary valkey analytics-ingest trending; do
  if [ -z "$(ns "$w" 2>/dev/null)" ]; then
    echo "✗ service_namespaces in $TF_DIR has no namespace for $w." >&2
    exit 1
  fi
done

# Istio (docs/DESIGN.md §10.18). The revision tag is empty in an env root without the mesh, and
# then every release renders without its mesh objects. MESH_MTLS=PERMISSIVE and
# MESH_AUTHZ_DRY_RUN=true are for a rollout only; the defaults are the finished state.
MESH_TAG=$(echo "$TF_OUT" | python3 -c "import sys,json; print(json.load(sys.stdin).get('mesh_tag', {}).get('value', ''))")
export MESH_MTLS="${MESH_MTLS:-STRICT}"
export MESH_AUTHZ_DRY_RUN="${MESH_AUTHZ_DRY_RUN:-false}"
export TF_OUT
[ -n "$MESH_TAG" ] && echo "▶ Mesh: tag $MESH_TAG, mTLS $MESH_MTLS, authorization dry-run $MESH_AUTHZ_DRY_RUN"

REGION=$(tf "['region']['value']")
CLUSTER=$(tf "['cluster_name']['value']")
SQS_URL=$(tf "['sqs_queue_url']['value']")
SEARCH_QUEUE_URL=$(tf "['search_index_queue_url']['value']")
OPENSEARCH=$(tf "['opensearch_endpoint']['value']")
TABLE_PREFIX=$(tf "['dynamodb_table_prefix']['value']")
BUCKET_RAW=$(tf "['s3_bucket_raw']['value']")
BUCKET_VIDEOS=$(tf "['s3_bucket_videos']['value']")
MEDIACONVERT_ROLE=$(tf "['mediaconvert_role_arn']['value']")
COMPLETION_QUEUE_URL=$(tf "['transcode_completions_queue_url']['value']")
CLEANUP_QUEUE_URL=$(tf "['delete_cleanup_queue_url']['value']")
REGISTRY=$(tf "['ecr_repository_urls']['value']['identity']" | sed 's|/[^/]*$||')
DOMAIN=$(tf "['domain']['value']")
# The analytics lake (docs/DESIGN.md §10.20), from infra/modules/analytics.
ANALYTICS_STREAM=$(tf "['analytics_stream_name']['value']")
ANALYTICS_WORKGROUP=$(tf "['analytics_workgroup']['value']")
ANALYTICS_DATABASE=$(tf "['analytics_database']['value']")
# The canary's private and unlisted fixtures (docs/DESIGN.md §10.21).
FIXTURE_PRIVATE=$(tf "['canary_fixtures']['value']['private']")
FIXTURE_UNLISTED=$(tf "['canary_fixtures']['value']['unlisted']")

# Content-CDN distribution id, read from the separate infra/cdn stack (a single global distribution).
# deploy.sh runs BEFORE the cdn stack on a fresh bootstrap, and the env can't read the cdn stack's
# state without an env<->cdn dependency cycle — so read it here directly, tolerating absence: empty
# until the cdn stack is applied, after which a re-deploy wires it into the delete-cleanup worker
# (which skips edge invalidation while it's empty). The id is global (region-independent).
CDN_DISTRIBUTION_ID=$( (cd "$ROOT/infra/cdn" && terraform output -raw distribution_id 2>/dev/null) || true )
if [ -z "$CDN_DISTRIBUTION_ID" ]; then
  echo "  ⚠ infra/cdn distribution_id not available — delete-cleanup CDN invalidation will be disabled until the cdn stack is applied and you re-deploy"
fi

# CDN signing comes from Terraform, not the caller's shell. When the CDN rejects unsigned requests,
# deploying streaming without the secret makes every video fail with 403, so stop before building.
CDN_SIGNING_SECRET_ID=$(echo "$TF_OUT" | python3 -c "import sys,json; print(json.load(sys.stdin).get('cdn_signing_secret_name', {}).get('value', ''))")
CDN_REQUIRE_SIGNED=$( (cd "$ROOT/infra/cdn" && terraform output -raw require_signed_access 2>/dev/null) || echo unknown )
if [ -z "$CDN_SIGNING_SECRET_ID" ] && [ "$CDN_REQUIRE_SIGNED" != "false" ]; then
  echo "✗ The CDN requires signed access (require_signed_access=$CDN_REQUIRE_SIGNED) but this env has no cdn_signing_secret_name output." >&2
  echo "  Set cdn_signing_secret_name in $TF_DIR/terraform.tfvars and terraform apply, or every video would fail to play." >&2
  exit 1
fi

echo "  Region: $REGION | Cluster: $CLUSTER | Tag: $TAG"

echo "▶ Logging in to ECR..."
aws ecr get-login-password --region "$REGION" --profile "$PROFILE" | \
  finch login --username AWS --password-stdin "$REGISTRY"

echo "▶ Building and pushing images..."
for svc in "${SERVICES[@]}"; do
  REPO=$(tf "['ecr_repository_urls']['value']['$svc']")
  echo "  → $svc"
  finch build \
    --build-arg SERVICE_NAME="$svc" \
    -t "${REPO}:${TAG}" \
    -f "$ROOT/docker/Dockerfile" \
    "$ROOT"
  finch push "${REPO}:${TAG}"
done

echo "▶ Updating kubeconfig..."
# This run's own kubeconfig, used by every helm and kubectl call below. The shared ~/.kube/config has
# one current context, so another script switching it to the other region mid-deploy would make this
# deploy install its settings into the wrong cluster.
KUBECONFIG=$(mktemp -t rewind-kubeconfig.XXXXXX)
export KUBECONFIG
# Each release's generated mesh values (scripts/lib/mesh_values.py).
MESH_DIR=$(mktemp -d -t rewind-mesh.XXXXXX)
trap 'rm -f "$KUBECONFIG"; rm -rf "$MESH_DIR"' EXIT
aws eks update-kubeconfig --name "$CLUSTER" --region "$REGION" --profile "$PROFILE" --kubeconfig "$KUBECONFIG" 2>/dev/null

role_arn() { tf "['service_role_arns']['value']['$1']"; }

# Calls between services. Every service but identity checks sessions with identity, which admits
# only the service accounts listed in scripts/lib/mesh_values.py (namespace/name; each release's
# account is named after it), the same list the mesh's policy for identity uses. It is
# comma-separated, so its commas are escaped for helm's --set.
# The cache is reached through the Valkey chart's HAProxy Service, which always points at the
# current primary.
IDENTITY_URL=$(svc_url identity)
SOCIAL_URL=$(svc_url social)
CATALOG_URL=$(svc_url video-catalog)
VALKEY_HOST="valkey-haproxy.$(ns valkey).svc.cluster.local"
# RabbitMQ (docs/DESIGN.md §10.19). Each publisher or consumer logs in as its own broker user; its
# password is in the Secret Terraform writes into its namespace (helm/values/<svc>.yaml).
AMQP_HOST=$(echo "$TF_OUT" | python3 -c "import sys,json; print(json.load(sys.stdin).get('amqp_host', {}).get('value', ''))")
INTROSPECT_ALLOWED_CALLERS=$(python3 "$ROOT/scripts/lib/mesh_values.py" --introspect-callers)

# mesh_args <workload>: helm args adding the workload's mesh values, or nothing without the mesh.
mesh_args() {
  [ -z "$MESH_TAG" ] && return 0
  python3 "$ROOT/scripts/lib/mesh_values.py" "$1" > "$MESH_DIR/$1.json"
  echo "-f" "$MESH_DIR/$1.json"
}

echo "▶ Deploying services via Helm..."
for svc in "${SERVICES[@]}"; do
  REPO=$(tf "['ecr_repository_urls']['value']['$svc']")
  ROLE=$(role_arn "$svc")

  # Build common --set args
  SETS=(
    --set image.repository="$REPO"
    --set image.tag="$TAG"
    --set serviceAccount.roleArn="$ROLE"
  )

  # Per-service env vars
  case $svc in
    identity)
      SETS+=(
        --set "env[0].name=TABLE_PREFIX,env[0].value=${TABLE_PREFIX}"
        --set "env[1].name=AWS_DEFAULT_REGION,env[1].value=${REGION}"
        --set "env[2].name=DISABLE_SES,env[2].value=1"
        --set "env[3].name=FROM_EMAIL,env[3].value=noreply@${DOMAIN}"
        --set "env[4].name=VALKEY_HOST,env[4].value=${VALKEY_HOST}"
        --set "env[5].name=VALKEY_USERNAME,env[5].value=identity"
        --set "env[6].name=INTROSPECT_ALLOWED_CALLERS,env[6].value=${INTROSPECT_ALLOWED_CALLERS//,/\\,}"
      ) ;;
    video-catalog)
      SETS+=(
        --set "env[0].name=TABLE_PREFIX,env[0].value=${TABLE_PREFIX}"
        --set "env[1].name=AWS_DEFAULT_REGION,env[1].value=${REGION}"
        --set "env[2].name=IDENTITY_URL,env[2].value=${IDENTITY_URL}"
        --set "env[3].name=SOCIAL_URL,env[3].value=${SOCIAL_URL}"
        --set "env[4].name=VALKEY_HOST,env[4].value=${VALKEY_HOST}"
        --set "env[5].name=VALKEY_USERNAME,env[5].value=video-catalog"
        --set "env[6].name=AMQP_HOST,env[6].value=${AMQP_HOST}"
        --set "env[7].name=AMQP_USERNAME,env[7].value=video-catalog"
      ) ;;
    recommendations)
      # Anonymous: it calls catalog and social without a token and reads only the trending table.
      SETS+=(
        --set "env[0].name=TABLE_PREFIX,env[0].value=${TABLE_PREFIX}"
        --set "env[1].name=AWS_DEFAULT_REGION,env[1].value=${REGION}"
        --set "env[2].name=CATALOG_URL,env[2].value=${CATALOG_URL}"
        --set "env[3].name=SOCIAL_URL,env[3].value=${SOCIAL_URL}"
      ) ;;
    upload)
      SETS+=(
        --set "env[0].name=TABLE_PREFIX,env[0].value=${TABLE_PREFIX}"
        --set "env[1].name=S3_BUCKET,env[1].value=${BUCKET_RAW}"
        --set "env[2].name=SQS_QUEUE_URL,env[2].value=${SQS_URL}"
        --set "env[3].name=AWS_DEFAULT_REGION,env[3].value=${REGION}"
        --set "env[4].name=IDENTITY_URL,env[4].value=${IDENTITY_URL}"
      ) ;;
    transcode)
      SETS+=(
        --set "env[0].name=TABLE_PREFIX,env[0].value=${TABLE_PREFIX}"
        --set "env[1].name=S3_BUCKET_RAW,env[1].value=${BUCKET_RAW}"
        --set "env[2].name=OUTPUT_BUCKET,env[2].value=${BUCKET_VIDEOS}"
        --set "env[3].name=SQS_QUEUE_URL,env[3].value=${SQS_URL}"
        --set "env[4].name=AWS_DEFAULT_REGION,env[4].value=${REGION}"
        --set "env[5].name=CDN_BASE_URL,env[5].value=https://cdn.${DOMAIN}"
        --set "env[6].name=MEDIACONVERT_ROLE,env[6].value=${MEDIACONVERT_ROLE}"
        --set "env[7].name=COMPLETION_QUEUE_URL,env[7].value=${COMPLETION_QUEUE_URL}"
        --set "env[8].name=AMQP_HOST,env[8].value=${AMQP_HOST}"
        --set "env[9].name=AMQP_USERNAME,env[9].value=transcode"
      )
      # MediaConvert is active: transcode submits HLS jobs and the completion consumer publishes the
      # video on the EventBridge COMPLETE event. To fall back to the ffmpeg path (e.g.
      # for a fast rollback), add: --set "env[10].name=DISABLE_MEDIACONVERT,env[10].value=1".
      # NOTE: no SEARCH_ENDPOINT here — in the cloud, OpenSearch is kept in sync by the videos
      # DynamoDB stream -> EventBridge Pipe -> SQS -> search consumer pipeline.
      # The transcode->search /index shim is retained only for local dev (see scripts/dev.sh).
      ;;
    streaming)
      # CDN_SIGNING_SECRET_ID + CDN_COOKIE_DOMAIN enable signed delivery: the service signs a policy
      # scoped to the video it just authorised and returns it as a cookie. The cookie domain is the
      # app's own host, which is a parent of the CDN host — a response can only set cookies for its
      # own host or a parent, never for a subdomain. The secret name comes from Terraform (see the
      # guard near the top); an env without one serves the CDN unsigned.
      SETS+=(
        --set "env[0].name=TABLE_PREFIX,env[0].value=${TABLE_PREFIX}"
        --set "env[1].name=VIDEO_BUCKET,env[1].value=${BUCKET_VIDEOS}"
        --set "env[2].name=AWS_DEFAULT_REGION,env[2].value=${REGION}"
        --set "env[3].name=CDN_SIGNING_SECRET_ID,env[3].value=${CDN_SIGNING_SECRET_ID}"
        --set "env[4].name=CDN_COOKIE_DOMAIN,env[4].value=${CDN_COOKIE_DOMAIN:-$DOMAIN}"
        --set "env[5].name=IDENTITY_URL,env[5].value=${IDENTITY_URL}"
      ) ;;
    social)
      SETS+=(
        --set "env[0].name=TABLE_PREFIX,env[0].value=${TABLE_PREFIX}"
        --set "env[1].name=AWS_DEFAULT_REGION,env[1].value=${REGION}"
        --set "env[2].name=IDENTITY_URL,env[2].value=${IDENTITY_URL}"
        --set "env[3].name=AMQP_HOST,env[3].value=${AMQP_HOST}"
        --set "env[4].name=AMQP_USERNAME,env[4].value=social"
      ) ;;
    search)
      SETS+=(
        --set "env[0].name=OPENSEARCH_ENDPOINT,env[0].value=https://${OPENSEARCH}"
        --set "env[1].name=AWS_DEFAULT_REGION,env[1].value=${REGION}"
        --set "env[2].name=STREAM_QUEUE_URL,env[2].value=${SEARCH_QUEUE_URL}"
      )
      # Index backfill/seeding is a one-off Kubernetes Job (scripts/reindex.sh), not an HTTP
      # endpoint — it runs `service reindex` under the search ServiceAccount's IRSA role.
      ;;
    delete-cleanup)
      # Cascade cleanup worker: drains the delete-cleanup FIFO queue fed by the videos-stream
      # Pipe (filtered to soft-deletes) and reclaims the deleted video's rows + S3 objects. The
      # consumer only runs because CLEANUP_QUEUE_URL is set (health-only otherwise).
      SETS+=(
        --set "env[0].name=TABLE_PREFIX,env[0].value=${TABLE_PREFIX}"
        --set "env[1].name=AWS_DEFAULT_REGION,env[1].value=${REGION}"
        --set "env[2].name=CLEANUP_QUEUE_URL,env[2].value=${CLEANUP_QUEUE_URL}"
        --set "env[3].name=VIDEO_BUCKET,env[3].value=${BUCKET_VIDEOS}"
        --set "env[4].name=RAW_BUCKET,env[4].value=${BUCKET_RAW}"
      )
      # Edge invalidation on cascade delete — only when the cdn stack's distribution id is available
      # (see the CDN_DISTRIBUTION_ID read above). The worker skips invalidation when it's unset.
      if [ -n "$CDN_DISTRIBUTION_ID" ]; then
        SETS+=(
          --set "env[5].name=CDN_DISTRIBUTION_ID,env[5].value=${CDN_DISTRIBUTION_ID}"
        )
      fi
      ;;
  esac

  echo "  → $svc"
  # shellcheck disable=SC2046 # mesh_args prints either nothing or "-f <file>" (no spaces in the path)
  helm upgrade --install "$svc" "$ROOT/helm/rewind-service" \
    -f "$ROOT/helm/values/${svc}.yaml" \
    $(mesh_args "$svc") \
    --namespace "$(ns "$svc")" \
    "${SETS[@]}" \
    --wait --timeout 300s
done

# --- Transcode reconcile CronJob ---
# Reuses the transcode image (built in the loop above) as a per-region CronJob (`transcode
# reconcile`) that detects + alarms on stuck `processing` videos. A separate release off the shared
# chart in CronJob mode (cronjob.enabled in helm/values/transcode-reconcile.yaml), under its own
# read-only IRSA role. No --wait: a CronJob has no pods to become ready. Tune the cadence/threshold
# in the values file / the RECONCILE_STUCK_THRESHOLD_MINS env below.
echo "  → transcode-reconcile (CronJob)"
TRANSCODE_REPO=$(tf "['ecr_repository_urls']['value']['transcode']")
helm upgrade --install transcode-reconcile "$ROOT/helm/rewind-service" \
  -f "$ROOT/helm/values/transcode-reconcile.yaml" \
  --namespace "$(ns transcode-reconcile)" \
  --set image.repository="$TRANSCODE_REPO" \
  --set image.tag="$TAG" \
  --set serviceAccount.roleArn="$(role_arn transcode-reconcile)" \
  --set "env[0].name=TABLE_PREFIX,env[0].value=${TABLE_PREFIX}" \
  --set "env[1].name=AWS_DEFAULT_REGION,env[1].value=${REGION}" \
  --set "env[2].name=RECONCILE_STUCK_THRESHOLD_MINS,env[2].value=60"

# --- Delete-cleanup reconcile CronJob ---
# Reuses the delete-cleanup image (built in the loop above) as a per-region CronJob (`delete-cleanup
# reconcile`) that deletes late replicas of deleted videos (CRR copies that landed after this Region's
# worker ran) and detects + alarms on `deleted` tombstones whose dependent data was never reclaimed
# (a failed videos-to-cleanup Pipe or a partial cleanup — neither caught by the cleanup DLQ alarm). A
# separate release off the shared chart in CronJob mode (cronjob.enabled in
# helm/values/delete-cleanup-reconcile.yaml), under its own IRSA role. It needs the bucket names and,
# for the CDN invalidation after a late-replica delete, the distribution id; no CLEANUP_QUEUE_URL (it
# never touches the queue). No --wait: a CronJob has no pods to become ready.
echo "  → delete-cleanup-reconcile (CronJob)"
CLEANUP_REPO=$(tf "['ecr_repository_urls']['value']['delete-cleanup']")
RECONCILE_SETS=(
  --set "env[0].name=TABLE_PREFIX,env[0].value=${TABLE_PREFIX}"
  --set "env[1].name=AWS_DEFAULT_REGION,env[1].value=${REGION}"
  --set "env[2].name=VIDEO_BUCKET,env[2].value=${BUCKET_VIDEOS}"
  --set "env[3].name=RAW_BUCKET,env[3].value=${BUCKET_RAW}"
  --set "env[4].name=DELETION_RECONCILE_THRESHOLD_MINS,env[4].value=30"
)
if [ -n "$CDN_DISTRIBUTION_ID" ]; then
  RECONCILE_SETS+=(--set "env[5].name=CDN_DISTRIBUTION_ID,env[5].value=${CDN_DISTRIBUTION_ID}")
fi
helm upgrade --install delete-cleanup-reconcile "$ROOT/helm/rewind-service" \
  -f "$ROOT/helm/values/delete-cleanup-reconcile.yaml" \
  --namespace "$(ns delete-cleanup-reconcile)" \
  --set image.repository="$CLEANUP_REPO" \
  --set image.tag="$TAG" \
  --set serviceAccount.roleArn="$(role_arn delete-cleanup-reconcile)" \
  "${RECONCILE_SETS[@]}"

# --- Frontend ---
echo "▶ Building and pushing frontend..."
FRONTEND_REPO=$(tf "['ecr_repository_urls']['value']['frontend']")
finch build \
  --build-arg "NEXT_PUBLIC_SITE_URL=https://${DOMAIN}" \
  --build-arg "NEXT_PUBLIC_CDN_URL=https://cdn.${DOMAIN}" \
  -t "${FRONTEND_REPO}:${TAG}" \
  -f "$ROOT/docker/Dockerfile.frontend" \
  "$ROOT"
finch push "${FRONTEND_REPO}:${TAG}"

echo "  → frontend"
# Service addresses are RUNTIME env, not build args, and are in-cluster Service DNS rather than public
# hostnames: the browser calls the frontend's own origin and `app/api/svc` forwards from here. That
# keeps service traffic inside the VPC, means one authenticated host instead of one per service, and
# keeps these addresses out of the client bundle.
# shellcheck disable=SC2046 # as above
helm upgrade --install frontend "$ROOT/helm/rewind-service" \
  -f "$ROOT/helm/values/frontend.yaml" \
  $(mesh_args frontend) \
  --namespace "$(ns frontend)" \
  --set image.repository="$FRONTEND_REPO" \
  --set image.tag="$TAG" \
  --set "env[0].name=IDENTITY_URL,env[0].value=$(svc_url identity)" \
  --set "env[1].name=CATALOG_URL,env[1].value=$(svc_url video-catalog)" \
  --set "env[2].name=UPLOAD_URL,env[2].value=$(svc_url upload)" \
  --set "env[3].name=STREAMING_URL,env[3].value=$(svc_url streaming)" \
  --set "env[4].name=SOCIAL_URL,env[4].value=$(svc_url social)" \
  --set "env[5].name=SEARCH_URL,env[5].value=$(svc_url search)" \
  --set "env[6].name=RECOMMENDATIONS_URL,env[6].value=$(svc_url recommendations)" \
  --wait --timeout 300s

# --- Canary ---
# Its own image + its own standalone chart (helm/canary): the scheduled CronJobs (shallow + deep)
# are unrelated to the long-running service Deployments, so they don't touch the shared chart.
# Owner/viewer credentials are NOT set here — they live in the `canary-credentials` Secret created
# by `scripts/canary.sh setup` (in-cluster only, never in git/TF state).
echo "▶ Building and pushing canary..."
CANARY_REPO=$(tf "['ecr_repository_urls']['value']['canary']")
finch build \
  --build-arg SERVICE_NAME=canary \
  -t "${CANARY_REPO}:${TAG}" \
  -f "$ROOT/docker/Dockerfile" \
  "$ROOT"
finch push "${CANARY_REPO}:${TAG}"

echo "  → canary (CronJobs)"
helm upgrade --install canary "$ROOT/helm/canary" \
  --namespace "$(ns canary)" \
  --set image.repository="$CANARY_REPO" \
  --set image.tag="$TAG" \
  --set serviceAccount.roleArn="$(role_arn canary)" \
  --set config.domain="$DOMAIN" \
  --set config.region="$REGION" \
  --set config.cdnBase="https://cdn.${DOMAIN}" \
  --set config.tablePrefix="$TABLE_PREFIX" \
  --set config.videoBucket="$BUCKET_VIDEOS" \
  --set config.rawBucket="$BUCKET_RAW" \
  --set endpoints.identity="$(svc_url identity)" \
  --set endpoints.catalog="$(svc_url video-catalog)" \
  --set endpoints.upload="$(svc_url upload)" \
  --set endpoints.streaming="$(svc_url streaming)" \
  --set endpoints.social="$(svc_url social)" \
  --set endpoints.search="$(svc_url search)" \
  --set endpoints.recommendations="$(svc_url recommendations)" \
  --set fixtures.private="$FIXTURE_PRIVATE" \
  --set fixtures.unlisted="$FIXTURE_UNLISTED" \
  --set mesh.revisionTag="$MESH_TAG" \
  --set events.host="$AMQP_HOST"

# --- Analytics (docs/DESIGN.md §10.20) ---
# analytics-ingest forwards events from its RabbitMQ queue to the lake's Firehose stream; trending
# is the same image run nightly as `service trending`, under its own service account and role.
# Deployed last, so nothing here can hold back the services above.
echo "▶ Building and pushing analytics-ingest..."
ANALYTICS_REPO=$(tf "['ecr_repository_urls']['value']['analytics-ingest']")
finch build \
  --build-arg SERVICE_NAME=analytics-ingest \
  -t "${ANALYTICS_REPO}:${TAG}" \
  -f "$ROOT/docker/Dockerfile" \
  "$ROOT"
finch push "${ANALYTICS_REPO}:${TAG}"

echo "  → analytics-ingest"
# shellcheck disable=SC2046 # as above
helm upgrade --install analytics-ingest "$ROOT/helm/rewind-service" \
  -f "$ROOT/helm/values/analytics-ingest.yaml" \
  $(mesh_args analytics-ingest) \
  --namespace "$(ns analytics-ingest)" \
  --set image.repository="$ANALYTICS_REPO" \
  --set image.tag="$TAG" \
  --set serviceAccount.roleArn="$(role_arn analytics-ingest)" \
  --set "env[0].name=AWS_DEFAULT_REGION,env[0].value=${REGION}" \
  --set "env[1].name=AMQP_HOST,env[1].value=${AMQP_HOST}" \
  --set "env[2].name=AMQP_USERNAME,env[2].value=analytics-ingest" \
  --set "env[3].name=FIREHOSE_STREAM,env[3].value=${ANALYTICS_STREAM}" \
  --wait --timeout 300s

echo "  → trending (CronJob)"
helm upgrade --install trending "$ROOT/helm/rewind-service" \
  -f "$ROOT/helm/values/trending.yaml" \
  --namespace "$(ns trending)" \
  --set image.repository="$ANALYTICS_REPO" \
  --set image.tag="$TAG" \
  --set serviceAccount.roleArn="$(role_arn trending)" \
  --set "env[0].name=AWS_DEFAULT_REGION,env[0].value=${REGION}" \
  --set "env[1].name=TABLE_PREFIX,env[1].value=${TABLE_PREFIX}" \
  --set "env[2].name=ATHENA_WORKGROUP,env[2].value=${ANALYTICS_WORKGROUP}" \
  --set "env[3].name=ANALYTICS_DATABASE,env[3].value=${ANALYTICS_DATABASE}"

echo ""
echo "✓ Deploy complete!"
for n in $NAMESPACES; do
  echo "--- $n"
  kubectl get pods -n "$n"
done
