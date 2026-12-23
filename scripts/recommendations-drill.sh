#!/usr/bin/env bash
# Recommendations drills, run by hand (docs/DESIGN.md §10.21). Each drives the rail with fortio at
# 20 requests a second from the monitoring namespace, breaks one thing, and samples answers from
# the frontend pod (the rail's real caller) to see what users would get. RabbitMQ isn't a
# dependency of the rail, so it has no drill here.
#
#   REGION=us-west-2 ./scripts/recommendations-drill.sh social-deny
#       Social refuses recommendations (a mesh DENY policy) for 5 minutes. Every answer must be a
#       200 marked degraded.
#   REGION=us-west-2 ./scripts/recommendations-drill.sh trending-deny
#       An inline IAM deny on the trending read, then a restart, so new pods never read it. Every
#       answer must be a 200 marked degraded. The deny is removed on exit.
#   REGION=us-west-2 ./scripts/recommendations-drill.sh catalog-delay
#   REGION=us-west-2 ./scripts/recommendations-drill.sh catalog-abort
#       Catalog delays recommendations' calls by 1 s, or answers them 503 (a fault in catalog's own
#       VirtualService, for recommendations only). Every answer must be a 503 "catalog unavailable"
#       within the deadline, while the watch page's own catalog calls are unaffected. Expect
#       recommendations-broken to fire.
#   REGION=us-west-2 ./scripts/recommendations-drill.sh pod-kill
#       Deletes one recommendations pod during the load. Under 1% of requests may fail.
#   REGION=us-west-2 ./scripts/recommendations-drill.sh overload
#       200 requests a second with catalog delayed 200 ms: past 32 in flight per pod, requests are
#       shed with 503 "overloaded" while /health keeps answering.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
REGION="${REGION:-us-west-2}"
PROFILE="${AWS_PROFILE:-rewind}"
DRILL="${1:?usage: recommendations-drill.sh social-deny|trending-deny|catalog-delay|catalog-abort|pod-kill|overload}"
TF_DIR="$ROOT/infra/environments/dev/$REGION"
TF_OUT=$(cd "$TF_DIR" && terraform output -json)
tf() { echo "$TF_OUT" | python3 -c "import sys,json; print(json.load(sys.stdin)$1)"; }

CLUSTER=$(tf "['cluster_name']['value']")
MON_NS=$(tf "['service_namespaces']['value']['canary']")
RECS_NS=$(tf "['service_namespaces']['value']['recommendations']")
CATALOG_NS=$(tf "['service_namespaces']['value']['video-catalog']")
SOCIAL_NS=$(tf "['service_namespaces']['value']['social']")
WEB_NS=$(tf "['service_namespaces']['value']['frontend']")
MESH_TAG=$(tf "['mesh_tag']['value']")
RECS_ROLE=$(tf "['service_role_arns']['value']['recommendations']" | sed 's|.*/||')
RECS_URL="http://recommendations.${RECS_NS}.svc.cluster.local:3000"
CATALOG_URL="http://video-catalog.${CATALOG_NS}.svc.cluster.local:3000"

KUBECONFIG=$(mktemp -t rewind-kubeconfig.XXXXXX)
export KUBECONFIG
CLEANUP=()
cleanup() {
  local c
  # The ${...+...} form keeps bash 3.2 (macOS) from calling an empty array unbound under set -u.
  for c in ${CLEANUP[@]+"${CLEANUP[@]}"}; do eval "$c" || true; done
  rm -f "$KUBECONFIG"
}
trap cleanup EXIT
aws eks update-kubeconfig --name "$CLUSTER" --region "$REGION" --profile "$PROFILE" --kubeconfig "$KUBECONFIG" >/dev/null

# A real anchor: the newest public video that isn't the canary's own.
ANCHOR=$(kubectl -n "$WEB_NS" exec -i deploy/frontend -c frontend -- node -e "
fetch('${CATALOG_URL}/videos/feed').then(r => r.json()).then(f => {
  const v = f.videos.find(v => v.genre !== 'canary');
  console.log('ANCHOR=' + (v ? v.video_id : ''));
})" 2>/dev/null | sed -n 's/^ANCHOR=//p')
[ -n "$ANCHOR" ] || { echo "✗ no public feed video to anchor on" >&2; exit 1; }
TARGET="${RECS_URL}/recommendations?video_id=${ANCHOR}&limit=12"

# load <seconds> <qps> [connections]: start fortio against the rail; prints the Job name.
load() {
  local name="recs-drill-load"
  kubectl -n "$MON_NS" get sa fortio >/dev/null 2>&1 || kubectl -n "$MON_NS" create sa fortio >/dev/null
  kubectl -n "$MON_NS" delete job "$name" --ignore-not-found >/dev/null
  kubectl -n "$MON_NS" apply -f - >/dev/null <<YAML
apiVersion: batch/v1
kind: Job
metadata: {name: $name}
spec:
  backoffLimit: 0
  ttlSecondsAfterFinished: 3600
  template:
    metadata:
      labels: {istio.io/rev: $MESH_TAG}
    spec:
      serviceAccountName: fortio
      restartPolicy: Never
      nodeSelector: {kubernetes.io/arch: arm64}
      containers:
        - name: fortio
          image: fortio/fortio:1.77.0
          args: ["load", "-qps", "$2", "-t", "$1s", "-c", "${3:-16}", "-allow-initial-errors", "-timeout", "3s", "-json", "/tmp/out.json", "$TARGET"]
YAML
  echo "$name"
}

# codes <job>: wait for fortio to finish (its sidecar keeps the pod running, so read its log) and
# print its return-code counts.
codes() {
  local _
  for _ in $(seq 1 180); do
    grep -q '^All done' <<<"$(kubectl -n "$MON_NS" logs "job/$1" -c fortio 2>/dev/null)" && break
    sleep 5
  done
  kubectl -n "$MON_NS" logs "job/$1" -c fortio 2>/dev/null | grep -E '^(Code +[0-9-]+|All done)' || true
  kubectl -n "$MON_NS" delete job "$1" --ignore-not-found >/dev/null
}

# promq <query>: one Prometheus instant query, through the API server.
promq() {
  local q
  q=$(python3 -c 'import sys,urllib.parse; print(urllib.parse.quote(sys.argv[1]))' "$1")
  kubectl get --raw "/api/v1/namespaces/${MON_NS}/services/kps-prometheus:9090/proxy/api/v1/query?query=$q" \
    | python3 -c 'import json,sys; [print(r["metric"], r["value"][1]) for r in json.load(sys.stdin)["data"]["result"]]'
}

# sample <n>: n answers as the frontend gets them, one line each: status, degraded flag, body head.
sample() {
  kubectl -n "$WEB_NS" exec -i deploy/frontend -c frontend -- node -e "
(async () => {
  for (let i = 0; i < $1; i++) {
    const t = Date.now();
    try {
      const r = await fetch('${TARGET}', { signal: AbortSignal.timeout(3000) });
      const body = await r.text();
      let degraded = '-';
      try { degraded = String(JSON.parse(body).degraded); } catch {}
      console.log('SAMPLE', r.status, degraded, Date.now() - t, JSON.stringify(body.slice(0, 40)));
    } catch (e) { console.log('SAMPLE error - -', e.name); }
    await new Promise(r => setTimeout(r, 1000));
  }
})()" 2>/dev/null | grep '^SAMPLE'
}

# fault_catalog <fault json>: add a fault for recommendations' calls to catalog's VirtualService, and
# on exit roll catalog back to the revision it had before. (A cleanup with --reuse-values and
# --set mesh.faults=null leaves the fault in the next revision's values.)
fault_catalog() {
  local before values
  before=$(helm -n "$CATALOG_NS" history video-catalog --max 1 -o json | python3 -c 'import json,sys; print(json.load(sys.stdin)[-1]["revision"])')
  values=$(mktemp -t recs-drill.XXXXXX)
  CLEANUP+=("helm rollback video-catalog '$before' -n '$CATALOG_NS' --wait >/dev/null; rm -f '$values'")
  python3 -c 'import json,sys; print(json.dumps({"mesh":{"faults":{"source":"recommendations","fault":json.loads(sys.argv[1])}}}))' "$1" > "$values"
  helm upgrade video-catalog "$ROOT/helm/rewind-service" -n "$CATALOG_NS" --reuse-values -f "$values" --wait >/dev/null
}

# wait_for <pattern>: sample once a second, up to 90 s, until an answer matches (a mesh policy or
# fault takes a while to reach every sidecar).
wait_for() {
  local _
  for _ in $(seq 1 90); do
    grep -qE "$1" <<<"$(sample 1)" && return 0
  done
  echo "✗ FAIL: no answer matched '$1' within 90 s"
  return 1
}

expect_all() { # expect_all <pattern> <samples>
  if grep -vqE "$1" <<<"$2"; then echo "✗ FAIL: a sample didn't match '$1'"; return 1; fi
  echo "✓ every sample matched '$1'"
}

case "$DRILL" in
  social-deny)
    kubectl -n "$SOCIAL_NS" apply -f - >/dev/null <<YAML
apiVersion: security.istio.io/v1
kind: AuthorizationPolicy
metadata: {name: recs-drill-deny}
spec:
  selector: {matchLabels: {app: social}}
  action: DENY
  rules:
    - from: [{source: {principals: ["cluster.local/ns/${RECS_NS}/sa/recommendations"]}}]
YAML
    CLEANUP+=("kubectl -n '$SOCIAL_NS' delete authorizationpolicy recs-drill-deny --ignore-not-found >/dev/null")
    wait_for '^SAMPLE 200 true '
    job=$(load 300 20)
    out=$(sample 20)
    echo "$out"
    codes "$job"
    expect_all '^SAMPLE 200 true ' "$out"
    ;;
  trending-deny)
    aws iam put-role-policy --profile "$PROFILE" --role-name "$RECS_ROLE" --policy-name recs-drill-deny \
      --policy-document '{"Version":"2012-10-17","Statement":[{"Effect":"Deny","Action":"dynamodb:GetItem","Resource":"*"}]}'
    CLEANUP+=("aws iam delete-role-policy --profile '$PROFILE' --role-name '$RECS_ROLE' --policy-name recs-drill-deny; kubectl -n '$RECS_NS' rollout restart deploy/recommendations >/dev/null")
    sleep 15
    kubectl -n "$RECS_NS" rollout restart deploy/recommendations >/dev/null
    kubectl -n "$RECS_NS" rollout status deploy/recommendations --timeout=300s >/dev/null
    job=$(load 120 20)
    out=$(sample 15)
    echo "$out"
    codes "$job"
    expect_all '^SAMPLE 200 true ' "$out"
    echo "trending refresh results (expect error rising):"
    promq 'sum by (result) (recommendations_trending_refresh_total)' || true
    ;;
  catalog-delay|catalog-abort)
    if [ "$DRILL" = catalog-delay ]; then
      FAULT='{"delay":{"fixedDelay":"1s","percentage":{"value":100}}}'
    else
      FAULT='{"abort":{"httpStatus":503,"percentage":{"value":100}}}'
    fi
    fault_catalog "$FAULT"
    wait_for '^SAMPLE 503 '
    job=$(load 180 20)
    out=$(sample 15)
    echo "$out"
    codes "$job"
    expect_all '^SAMPLE 503 - ([0-9]{1,3}|1[0-1][0-9]{2}) "catalog unavailable"' "$out"
    echo "watch page's own catalog call (must be 200):"
    kubectl -n "$WEB_NS" exec -i deploy/frontend -c frontend -- node -e "fetch('${CATALOG_URL}/videos/${ANCHOR}').then(r => console.log('CATALOG', r.status))" 2>/dev/null | grep '^CATALOG'
    ;;
  pod-kill)
    job=$(load 120 20)
    sleep 40
    kubectl -n "$RECS_NS" delete "$(kubectl -n "$RECS_NS" get pod -l app=recommendations -o name | head -1)" --wait=false
    codes "$job"
    echo "(pass: non-200 under 1% of the total)"
    ;;
  overload)
    # 200 ms keeps each answer under the 300 ms call timeout but holds requests in flight.
    fault_catalog '{"delay":{"fixedDelay":"200ms","percentage":{"value":100}}}'
    sleep 10
    # 128 connections: enough to hold more than 32 requests in flight on each pod.
    job=$(load 60 200 128)
    sleep 20
    out=$(sample 5)
    echo "$out"
    kubectl -n "$WEB_NS" exec -i deploy/frontend -c frontend -- node -e "fetch('${RECS_URL}/health').then(r => console.log('HEALTH', r.status))" 2>/dev/null | grep '^HEALTH'
    codes "$job"
    echo "shed answers (expect > 0):"
    promq 'sum(recommendations_responses_total{outcome="shed"})' || true
    ;;
  *)
    echo "unknown drill: $DRILL" >&2
    exit 2
    ;;
esac
