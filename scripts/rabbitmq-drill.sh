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
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
REGION="${REGION:-us-west-2}"
PROFILE="${AWS_PROFILE:-rewind}"
DRILL="${1:?usage: rabbitmq-drill.sh node-loss|poison|wrong-key|unlisted|broker-down}"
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
  *)
    echo "unknown drill $DRILL" >&2; exit 2 ;;
esac
