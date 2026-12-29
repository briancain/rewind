#!/bin/bash
# scripts/test-emulator.sh: run the Rust integration tests against AWS Emulator, the way CI does.
#
# Starts, in finch, a pinned AWS Emulator (DynamoDB, S3, SQS) plus the OpenSearch, Valkey and
# RabbitMQ the suites need, every port published on 127.0.0.1 only, then runs
# `cargo test --all -- --test-threads=1` from services/ and always stops and removes the containers
# it started. Arguments replace `--all` before the `--`, for example `-p identity -p video-catalog`.
#
# Environment:
#   REWIND_EMULATOR_DIR  where the emulator writes its certificate and per-run keys
#                        (default ~/.aws/emulator; the container mounts it)
#
# A plain `cargo test --all` (no emulator env) still uses DynamoDB Local and LocalStack.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
EMULATOR_VERSION=1.0.1506
EMULATOR_IMAGE="rewind-aws-emulator:$EMULATOR_VERSION"
EMULATOR_PORT=9297
EMULATOR_DIR="${REWIND_EMULATOR_DIR:-$HOME/.aws/emulator}"
EMULATOR_FILES="$EMULATOR_DIR/$EMULATOR_PORT"

EMULATOR_NAME=rewind-test-emulator
OPENSEARCH_NAME=rewind-test-opensearch
VALKEY_NAME=rewind-test-valkey
RABBITMQ_NAME=rewind-test-rabbitmq

STARTED=()

cleanup() {
  local status=$?
  for name in "${STARTED[@]+"${STARTED[@]}"}"; do
    # Stopping with SIGTERM lets the emulator delete its keys and certificate.
    finch stop "$name" > /dev/null 2>&1 || true
    finch rm -f "$name" > /dev/null 2>&1 || true
  done
  exit "$status"
}
trap cleanup EXIT
trap 'exit 130' INT TERM

fail() { echo "test-emulator: $*" >&2; exit 1; }

command -v finch > /dev/null || fail "finch is not installed"
command -v openssl > /dev/null || fail "openssl is not installed"

# Refuse to run over containers or ports something else owns; nothing here removes them.
for name in "$EMULATOR_NAME" "$OPENSEARCH_NAME" "$VALKEY_NAME" "$RABBITMQ_NAME"; do
  if finch container inspect "$name" > /dev/null 2>&1; then
    fail "a container named $name already exists; remove it first"
  fi
done
for port in "$EMULATOR_PORT" 9200 6379 5672; do
  if (exec 3<> "/dev/tcp/127.0.0.1/$port") 2> /dev/null; then
    fail "port 127.0.0.1:$port is already in use"
  fi
done

if ! finch image inspect "$EMULATOR_IMAGE" > /dev/null 2>&1; then
  echo "Building $EMULATOR_IMAGE..."
  finch build -q -t "$EMULATOR_IMAGE" --build-arg "EMULATOR_VERSION=$EMULATOR_VERSION" \
    "$ROOT/docker/aws-emulator" > /dev/null
fi

# Made up per run and passed to the containers by name, so they never show on a command line.
VALKEY_PASSWORD=$(openssl rand -hex 24)
AMQP_PASSWORD=$(openssl rand -hex 24)
RABBITMQ_DEFAULT_PASS="$AMQP_PASSWORD"
export VALKEY_PASSWORD AMQP_PASSWORD RABBITMQ_DEFAULT_PASS

echo "Starting containers..."
mkdir -p "$EMULATOR_DIR"
chmod 700 "$EMULATOR_DIR"
# A crashed run leaves its certificate and keys behind; remove them so the readiness check below
# can only pass on this run's files.
rm -f "$EMULATOR_FILES/ca.pem" "$EMULATOR_FILES/emulator_credentials"
# Inside the container the emulator binds every address so the port can be published; the
# publish is loopback only. The idle timeout stops a forgotten emulator; it counts from launch,
# so it is far longer than a test run.
STARTED+=("$EMULATOR_NAME")
finch run -d --name "$EMULATOR_NAME" --memory=2g --memory-swap=2g \
  -p "127.0.0.1:$EMULATOR_PORT:$EMULATOR_PORT" \
  -v "$EMULATOR_DIR:/home/emulator/.aws/emulator" \
  "$EMULATOR_IMAGE" -b 0.0.0.0 -p "$EMULATOR_PORT" -a on -t off --idle-timeout 3600 > /dev/null

STARTED+=("$OPENSEARCH_NAME")
finch run -d --name "$OPENSEARCH_NAME" -p 127.0.0.1:9200:9200 \
  -e discovery.type=single-node -e DISABLE_SECURITY_PLUGIN=true \
  -e OPENSEARCH_JAVA_OPTS="-Xms512m -Xmx512m" opensearchproject/opensearch:2 > /dev/null

STARTED+=("$VALKEY_NAME")
finch run -d --name "$VALKEY_NAME" -p 127.0.0.1:6379:6379 -e VALKEY_PASSWORD \
  --entrypoint sh valkey/valkey:9.2.1 -c 'exec valkey-server --requirepass "$VALKEY_PASSWORD"' > /dev/null

STARTED+=("$RABBITMQ_NAME")
finch run -d --name "$RABBITMQ_NAME" -p 127.0.0.1:5672:5672 \
  -e RABBITMQ_DEFAULT_USER=rewind -e RABBITMQ_DEFAULT_PASS rabbitmq:4.4.1-management > /dev/null

echo "Waiting for the emulator..."
ready=false
for _ in $(seq 1 60); do
  if [ -f "$EMULATOR_FILES/ca.pem" ] && [ -f "$EMULATOR_FILES/emulator_credentials" ] \
    && curl -sf --cacert "$EMULATOR_FILES/ca.pem" "https://127.0.0.1:$EMULATOR_PORT/__admin/health" > /dev/null; then
    ready=true; break
  fi
  sleep 1
done
$ready || { finch logs "$EMULATOR_NAME" 2>&1 | tail -n 20; fail "the emulator did not become healthy"; }

echo "Waiting for OpenSearch..."
ready=false
for _ in $(seq 1 90); do
  curl -sf http://127.0.0.1:9200 > /dev/null 2>&1 && { ready=true; break; }
  sleep 1
done
$ready || fail "OpenSearch did not start"

echo "Waiting for Valkey..."
ready=false
for _ in $(seq 1 30); do
  (exec 3<> /dev/tcp/127.0.0.1/6379) 2> /dev/null && { ready=true; break; }
  sleep 1
done
$ready || fail "Valkey did not start"

# As the rabbitmq user: run as root before the broker has booted, the check writes the Erlang
# cookie as root and the broker exits unable to read it.
echo "Waiting for RabbitMQ..."
ready=false
for _ in $(seq 1 60); do
  if finch exec -u rabbitmq "$RABBITMQ_NAME" rabbitmq-diagnostics -q check_port_listener 5672 > /dev/null 2>&1; then
    ready=true; break
  fi
  sleep 2
done
$ready || { finch logs "$RABBITMQ_NAME" 2>&1 | tail -n 50; fail "RabbitMQ did not start"; }

# The suites read these through shared::testenv. Environment keys would beat the emulator's
# credentials file, so any are dropped; the empty config file keeps a personal AWS config (profiles,
# credential processes) out of the run. AWS_ENDPOINT_URL catches any client built without an
# explicit endpoint, so nothing a test does reaches AWS.
unset AWS_ACCESS_KEY_ID AWS_SECRET_ACCESS_KEY AWS_SESSION_TOKEN AWS_PROFILE AWS_REGION
export AWS_ENDPOINT_URL="https://127.0.0.1:$EMULATOR_PORT"
export DYNAMODB_ENDPOINT="$AWS_ENDPOINT_URL"
export S3_ENDPOINT="$AWS_ENDPOINT_URL"
export SQS_ENDPOINT="$AWS_ENDPOINT_URL"
export SSL_CERT_FILE="$EMULATOR_FILES/ca.pem"
export AWS_SHARED_CREDENTIALS_FILE="$EMULATOR_FILES/emulator_credentials"
export AWS_CONFIG_FILE=/dev/null
export AWS_EC2_METADATA_DISABLED=true
export AWS_DEFAULT_REGION=us-west-2
export OPENSEARCH_ENDPOINT=http://127.0.0.1:9200
export AMQP_HOST=127.0.0.1
export AMQP_USERNAME=rewind
export AMQP_VHOST=/
unset RABBITMQ_DEFAULT_PASS

echo "Running cargo test..."
cd "$ROOT/services"
if [ "$#" -gt 0 ]; then
  cargo test "$@" -- --test-threads=1
else
  cargo test --all -- --test-threads=1
fi
