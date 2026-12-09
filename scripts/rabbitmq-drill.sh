#!/usr/bin/env bash
# RabbitMQ drills, run by hand (docs/DESIGN.md §10.19). Each runs the canary image's `drill`
# subcommand as a Job in the canary's namespace, under the `rabbitmq-drill` service account and the
# `drill` broker user, and prints the Job's RESULT line.
#
#   REGION=us-west-2 ./scripts/rabbitmq-drill.sh node-loss [graceful|abrupt]
#       10,000 confirmed publishes while one RabbitMQ pod is deleted 30 s in (abrupt: no grace
#       period). Passes when every confirmed message is read back.
#   REGION=us-west-2 ./scripts/rabbitmq-drill.sh poison
#       One malformed message through video-catalog's feed-invalidation queue to its dead-letter
#       queue; waits for the RabbitMQDeadLetters alert, then removes only the drill's message.
#   REGION=us-west-2 ./scripts/rabbitmq-drill.sh wrong-key
#       Publishing a routing key the drill user doesn't own must be refused.
#   REGION=us-west-2 ./scripts/rabbitmq-drill.sh unlisted
#       A meshed pod whose service account isn't on the AMQP allow list must be refused on 5672.
#   REGION=us-west-2 ./scripts/rabbitmq-drill.sh broker-down
#       Blocks AMQP (a DENY policy, then the broker closes every connection) while a deep canary
#       runs: only its event steps may fail, and the publishers must count the lost events.
#   REGION=us-west-2 ./scripts/rabbitmq-drill.sh lake [count] [per-second]
#       Publishes drill.lake events (default 5,000 at 25 a second) to analytics-ingest's queue and
#       kills one analytics-ingest pod gracefully and the other abruptly while each holds a batch
#       (docs/DESIGN.md §10.20). Passes when Athena finds every confirmed event in the lake.
#   REGION=us-west-2 ./scripts/rabbitmq-drill.sh firehose-deny
#       Denies analytics-ingest PutRecordBatch for 3 minutes (an inline IAM policy, removed on exit)
#       while drill events flow: nothing may be dead-lettered, and Athena must find every
#       confirmed event once the deny is lifted.
#   REGION=us-west-2 ./scripts/rabbitmq-drill.sh analytics-publish
#       analytics-ingest's broker user may not publish at all.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
REGION="${REGION:-us-west-2}"
PROFILE="${AWS_PROFILE:-rewind}"
DRILL="${1:?usage: rabbitmq-drill.sh node-loss|poison|wrong-key|unlisted|broker-down|lake|firehose-deny|analytics-publish}"
TF_DIR="$ROOT/infra/environments/dev/$REGION"
TF_OUT=$(cd "$TF_DIR" && terraform output -json)
tf() { echo "$TF_OUT" | python3 -c "import sys,json; print(json.load(sys.stdin)$1)"; }

CLUSTER=$(tf "['cluster_name']['value']")
NS=$(tf "['service_namespaces']['value']['canary']")
MESH_TAG=$(tf "['mesh_tag']['value']")
AMQP_HOST=$(tf "['amqp_host']['value']")
MQ_NS=messaging

KUBECONFIG=$(mktemp -t rewind-kubeconfig.XXXXXX)
export KUBECONFIG
trap 'rm -f "$KUBECONFIG"' EXIT
aws eks update-kubeconfig --name "$CLUSTER" --region "$REGION" --profile "$PROFILE" --kubeconfig "$KUBECONFIG" >/dev/null

# The canary's current image has the drill subcommand.
IMAGE=$(kubectl -n "$NS" get cronjob canary-shallow -o jsonpath='{.spec.jobTemplate.spec.template.spec.containers[0].image}')

# run_job <name> <args...>: run the canary image as the drill client; prints the Job's RESULT line.
run_job() {
  local name=$1; shift
  local args
  args=$(python3 -c 'import json,sys; print(json.dumps(["service", "drill"] + sys.argv[1:]))' "$@")
  kubectl -n "$NS" delete job "$name" --ignore-not-found >/dev/null
  kubectl -n "$NS" apply -f - >/dev/null <<YAML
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
      serviceAccountName: rabbitmq-drill
      restartPolicy: Never
      nodeSelector: {kubernetes.io/arch: arm64}
      containers:
        - name: drill
          image: $IMAGE
          command: $args
          env:
            - {name: AMQP_HOST, value: "$AMQP_HOST"}
            - {name: AMQP_USERNAME, value: drill}
            - {name: AWS_DEFAULT_REGION, value: "$REGION"}
            - name: AMQP_PASSWORD
              valueFrom: {secretKeyRef: {name: drill-rabbitmq-credentials, key: password}}
          resources: {requests: {cpu: 100m, memory: 64Mi}, limits: {cpu: 500m, memory: 256Mi}}
YAML
}

wait_job() {
  local name=$1 timeout=${2:-300}
  kubectl -n "$NS" wait --for=condition=complete --timeout="${timeout}s" "job/$name" >/dev/null 2>&1 \
    || kubectl -n "$NS" wait --for=condition=failed --timeout=5s "job/$name" >/dev/null 2>&1 || true
  kubectl -n "$NS" logs "job/$name" -c drill | grep '^RESULT ' || { echo "no RESULT from $name" >&2; return 1; }
}

# promql <query>: instant query through the API server proxy.
promql() {
  local q
  q=$(python3 -c 'import sys,urllib.parse; print(urllib.parse.quote(sys.argv[1]))' "$1")
  kubectl get --raw "/api/v1/namespaces/$(tf "['service_namespaces']['value']['kube-prometheus-stack']")/services/kps-prometheus:9090/proxy/api/v1/query?query=$q"
}

# athena_ids <run>: the drill run's event ids in the lake, one per line (today's and yesterday's
# dt, since dt is the day Firehose received the object).
athena_ids() {
  local run=$1 wg db today yesterday id state
  wg=$(tf "['analytics_workgroup']['value']")
  db=$(tf "['analytics_database']['value']")
  today=$(date -u +%Y-%m-%d)
  yesterday=$(date -u -v-1d +%Y-%m-%d 2>/dev/null || date -u -d yesterday +%Y-%m-%d)
  id=$(aws athena start-query-execution --profile "$PROFILE" --region "$REGION" --work-group "$wg" \
    --query-execution-context "Database=$db" \
    --query-string "SELECT DISTINCT id FROM \"$db\".\"events\" WHERE dt IN ('$yesterday', '$today') AND event_type = 'drill.lake' AND id LIKE 'drill-$run-%'" \
    --query QueryExecutionId --output text)
  for _ in $(seq 1 120); do
    state=$(aws athena get-query-execution --profile "$PROFILE" --region "$REGION" --query-execution-id "$id" --query QueryExecution.Status.State --output text)
    case $state in SUCCEEDED) break ;; FAILED|CANCELLED) echo "athena query $id $state" >&2; return 1 ;; esac
    sleep 2
  done
  aws athena get-query-results --profile "$PROFILE" --region "$REGION" --query-execution-id "$id" \
    --query 'ResultSet.Rows[].Data[0].VarCharValue' --output text | tr '\t' '\n' | grep "^drill-$run-" || true
}

# lake_drill <count> <per-second> <kill|none>: publish drill.lake events, optionally kill both
# analytics-ingest pods while each holds a batch, then wait until Athena holds every confirmed event
# (or 15 minutes after the last publish).
lake_drill() {
  local count=$1 rate=$2 kill=$3 ans result run unconfirmed found deadline
  ans=$(tf "['service_namespaces']['value']['analytics-ingest']")
  run_job drill-lake lake "$count" "$rate"
  if [ "$kill" = kill ]; then
    local pods=() mode
    while IFS= read -r p; do pods+=("$p"); done < <(kubectl -n "$ans" get pods -l app=analytics-ingest -o name)
    for i in 0 1; do
      sleep $((i == 0 ? 40 : 60))
      mode=$([ $i -eq 0 ] && echo graceful || echo abrupt)
      echo "unacked in analytics-ingest.events: $(promql 'sum(rabbitmq_detailed_queue_messages_unacked{queue="analytics-ingest.events"})' | python3 -c 'import sys,json; r=json.load(sys.stdin)["data"]["result"]; print(r[0]["value"][1] if r else "none")')"
      echo "deleting ${pods[$i]} ($mode) at $(date +%H:%M:%S)"
      if [ "$mode" = abrupt ]; then
        kubectl -n "$ans" delete "${pods[$i]}" --grace-period=1 --wait=false >/dev/null
      else
        kubectl -n "$ans" delete "${pods[$i]}" --wait=false >/dev/null
      fi
    done
  fi
  if [ -n "${LIFT_DENY_AFTER:-}" ]; then
    sleep "$LIFT_DENY_AFTER"
    echo "dead-lettered so far: $(kubectl -n "$MQ_NS" exec rewind-server-0 -c rabbitmq -- rabbitmqctl -q list_queues -p rewind name messages --formatter json | python3 -c 'import sys,json; print([q["messages"] for q in json.load(sys.stdin) if q["name"]=="analytics-ingest.events.dlq"])')"
    aws iam delete-role-policy --profile "$PROFILE" --role-name "$ROLE" --policy-name drill-firehose-deny
    echo "deny lifted at $(date +%H:%M:%S)"
  fi
  result=$(wait_job drill-lake 1200)
  echo "$result"
  run=$(echo "${result#RESULT }" | python3 -c 'import sys,json; print(json.load(sys.stdin)["run"])')
  unconfirmed=$(echo "${result#RESULT }" | python3 -c 'import sys,json; print(" ".join(str(n) for n in json.load(sys.stdin)["unconfirmed"]))')
  deadline=$(( $(date +%s) + 900 ))
  local prev=-1
  while :; do
    found=$(athena_ids "$run" | sort -u)
    local n
    n=$(echo -n "$found" | grep -c . || true)
    echo "$(date +%H:%M:%S) lake holds $n of $count"
    if [ "$n" -eq "$prev" ] && [ "$n" -ge $((count - $(echo $unconfirmed | wc -w))) ]; then break; fi
    [ "$(date +%s)" -ge "$deadline" ] && break
    prev=$n
    sleep 60
  done
  echo "$found" | COUNT=$count RUN=$run UNCONFIRMED="$unconfirmed" DLQ="$(kubectl -n "$MQ_NS" exec rewind-server-0 -c rabbitmq -- rabbitmqctl -q list_queues -p rewind name messages --formatter json)" python3 -c '
import json, os, sys
run, count = os.environ["RUN"], int(os.environ["COUNT"])
unconfirmed = {int(n) for n in os.environ["UNCONFIRMED"].split()}
found = {int(l.rsplit("-", 1)[1]) for l in sys.stdin.read().split() if l}
missing = sorted(n for n in range(count) if n not in unconfirmed and n not in found)
extra_unknown = sorted(n for n in found if n >= count)
dlq = [q["messages"] for q in json.loads(os.environ["DLQ"]) if q["name"] == "analytics-ingest.events.dlq"]
ok = not missing and not extra_unknown and dlq == [0]
print("RESULT", json.dumps({"drill": "lake-check", "ok": ok, "run": run, "confirmed": count - len(unconfirmed),
      "found": len(found), "missing_confirmed": missing[:20], "unconfirmed_found": len(found & unconfirmed), "dlq": dlq}))
sys.exit(0 if ok else 1)'
}

case "$DRILL" in
  node-loss)
    MODE="${2:-graceful}"
    run_job drill-node-loss node-loss
    sleep 30
    POD=rewind-server-$((RANDOM % 3))
    echo "deleting $POD ($MODE) at $(date +%H:%M:%S)"
    if [ "$MODE" = abrupt ]; then
      kubectl -n "$MQ_NS" delete pod "$POD" --grace-period=1 --wait=false >/dev/null
    else
      kubectl -n "$MQ_NS" delete pod "$POD" --wait=false >/dev/null
    fi
    wait_job drill-node-loss 600
    kubectl -n "$MQ_NS" wait --for=condition=Ready "pod/$POD" --timeout=300s >/dev/null && echo "$POD back at $(date +%H:%M:%S)"
    ;;
  poison)
    run_job drill-poison-send poison-send
    wait_job drill-poison-send 120
    echo "waiting for RabbitMQDeadLetters to fire..."
    for _ in $(seq 1 40); do
      if promql 'ALERTS{alertname="RabbitMQDeadLetters",alertstate="firing"}' | grep -q '"alertstate":"firing"'; then
        echo "RabbitMQDeadLetters firing at $(date +%H:%M:%S)"; break
      fi
      sleep 15
    done
    run_job drill-poison-clear poison-clear
    wait_job drill-poison-clear 120
    ;;
  wrong-key)
    run_job drill-wrong-key wrong-key
    wait_job drill-wrong-key 120
    ;;
  unlisted)
    # A meshed pod as monitoring/fortio, which no messaging policy lists.
    kubectl -n "$NS" get sa fortio >/dev/null 2>&1 || kubectl -n "$NS" create sa fortio >/dev/null
    kubectl -n "$NS" delete job drill-unlisted --ignore-not-found >/dev/null
    kubectl -n "$NS" apply -f - >/dev/null <<YAML
apiVersion: batch/v1
kind: Job
metadata: {name: drill-unlisted}
spec:
  backoffLimit: 0
  ttlSecondsAfterFinished: 3600
  template:
    metadata:
      labels: {istio.io/rev: $MESH_TAG}
    spec:
      serviceAccountName: fortio
      restartPolicy: Never
      automountServiceAccountToken: false
      nodeSelector: {kubernetes.io/arch: arm64}
      containers:
        - name: drill
          image: $IMAGE
          command: ["service", "drill", "refused"]
          env:
            - {name: AMQP_HOST, value: "$AMQP_HOST"}
            - {name: AMQP_USERNAME, value: nobody}
            - {name: AMQP_PASSWORD, value: nothing}
          resources: {requests: {cpu: 50m, memory: 32Mi}, limits: {cpu: 200m, memory: 128Mi}}
YAML
    wait_job drill-unlisted 120
    ;;
  broker-down)
    kubectl -n "$MQ_NS" apply -f - >/dev/null <<YAML
apiVersion: security.istio.io/v1
kind: AuthorizationPolicy
metadata: {name: drill-broker-down}
spec:
  selector: {matchLabels: {app.kubernetes.io/name: rewind}}
  action: DENY
  rules:
    - to: [{operation: {ports: ["5672"]}}]
YAML
    sleep 5
    # A policy change may not cut connections that are already open, so the broker closes them.
    kubectl -n "$MQ_NS" exec rewind-server-0 -c rabbitmq -- rabbitmqctl -q close_all_connections "rabbitmq-drill broker-down" >/dev/null
    echo "AMQP blocked at $(date +%H:%M:%S); running the deep canary (writes: publish, comment, view, delete)"
    LOG=$(mktemp -t rewind-drill-broker-down.XXXXXX)
    REGION="$REGION" "$ROOT/scripts/canary.sh" deep > "$LOG" 2>&1 || true
    # Only the event steps may fail: every request must still succeed.
    grep -o '\[FAIL\][^\\]*' "$LOG" || true
    grep -o 'deep tier: [^"]*' "$LOG" || true
    rm -f "$LOG"
    sleep 20
    kubectl -n "$MQ_NS" delete authorizationpolicy drill-broker-down >/dev/null
    echo "AMQP open again at $(date +%H:%M:%S)"
    promql 'sum by (namespace, outcome) (increase(events_published_total{outcome!="confirmed"}[5m]))' | python3 -c 'import sys,json; print("RESULT", [(r["metric"], r["value"][1]) for r in json.load(sys.stdin)["data"]["result"]])'
    ;;
  lake)
    lake_drill "${2:-5000}" "${3:-25}" kill
    ;;
  firehose-deny)
    ROLE="$(tf "['service_role_arns']['value']['analytics-ingest']" | sed 's|.*/||')"
    # Removed however the script ends. IAM takes a few seconds to apply and to lift.
    trap 'aws iam delete-role-policy --profile "$PROFILE" --role-name "$ROLE" --policy-name drill-firehose-deny 2>/dev/null && echo "deny removed at $(date +%H:%M:%S)"; rm -f "$KUBECONFIG"' EXIT
    aws iam put-role-policy --profile "$PROFILE" --role-name "$ROLE" --policy-name drill-firehose-deny \
      --policy-document '{"Version":"2012-10-17","Statement":[{"Effect":"Deny","Action":"firehose:PutRecordBatch","Resource":"*"}]}'
    echo "PutRecordBatch denied for $ROLE at $(date +%H:%M:%S)"
    # 1,800 events over 3 minutes while the deny holds; the drill lifts it before checking.
    LIFT_DENY_AFTER=180 lake_drill 1800 10 none
    ;;
  analytics-publish)
    # As analytics-ingest itself: its service account, its broker user and its namespace's rules.
    ANS=$(tf "['service_namespaces']['value']['analytics-ingest']")
    kubectl -n "$ANS" delete job drill-analytics-publish --ignore-not-found >/dev/null
    kubectl -n "$ANS" apply -f - >/dev/null <<YAML
apiVersion: batch/v1
kind: Job
metadata: {name: drill-analytics-publish}
spec:
  backoffLimit: 0
  ttlSecondsAfterFinished: 3600
  template:
    metadata:
      labels: {istio.io/rev: $MESH_TAG}
      annotations:
        instrumentation.opentelemetry.io/inject-java: "false"
        instrumentation.opentelemetry.io/inject-nodejs: "false"
        instrumentation.opentelemetry.io/inject-python: "false"
        instrumentation.opentelemetry.io/inject-dotnet: "false"
    spec:
      serviceAccountName: analytics-ingest
      restartPolicy: Never
      nodeSelector: {kubernetes.io/arch: arm64}
      securityContext:
        runAsNonRoot: true
        runAsUser: 65532
        runAsGroup: 65532
        seccompProfile: {type: RuntimeDefault}
      containers:
        - name: drill
          image: $IMAGE
          command: ["service", "drill", "wrong-key"]
          securityContext:
            allowPrivilegeEscalation: false
            readOnlyRootFilesystem: true
            capabilities: {drop: [ALL]}
          env:
            - {name: AMQP_HOST, value: "$AMQP_HOST"}
            - {name: AMQP_USERNAME, value: analytics-ingest}
            - name: AMQP_PASSWORD
              valueFrom: {secretKeyRef: {name: analytics-ingest-rabbitmq-credentials, key: password}}
          resources: {requests: {cpu: 50m, memory: 32Mi}, limits: {cpu: 200m, memory: 128Mi}}
YAML
    kubectl -n "$ANS" wait --for=condition=complete --timeout=120s job/drill-analytics-publish >/dev/null 2>&1 || true
    kubectl -n "$ANS" logs job/drill-analytics-publish -c drill | grep '^RESULT '
    ;;
  *)
    echo "unknown drill $DRILL" >&2; exit 2 ;;
esac
