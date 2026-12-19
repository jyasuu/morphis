#!/usr/bin/env bash
set -euo pipefail

# Full backend integration check from zero: builds, starts services,
# sets up Keycloak, seeds ES, runs hurl test suite.
# Usage: ./scripts/integration-check.sh [--skip-build]

cd "$(dirname "$0")/.."
source scripts/common.sh

# On any failure, dump compose state + recent service logs so CI logs
# show why (container logs are otherwise invisible from the job log).
dump_diagnostics() {
  echo ""
  echo "=== FAILURE DIAGNOSTICS: docker compose ps -a ==="
  docker compose ps -a || true
  for svc in pgx-consume pgx-listen-rabbitmq rabbitmq app auth-proxy keycloak db es; do
    echo ""
    echo "=== FAILURE DIAGNOSTICS: logs $svc (last 100 lines) ==="
    docker compose logs --tail=100 --no-color "$svc" 2>&1 || true
  done
}
trap 'rc=$?; if [ $rc -ne 0 ]; then dump_diagnostics; fi; exit $rc' EXIT

SKIP_BUILD=false
for arg in "$@"; do
  [ "$arg" = "--skip-build" ] && SKIP_BUILD=true
done

if [ "$SKIP_BUILD" = false ]; then
  check_step "Build images" ./build-images.sh
  check_step "Build test image" docker compose build --no-cache tests
else
  echo "=== Skipping build ==="
fi

check_step "Start services" docker compose up -d db es keycloak app auth-proxy rabbitmq pgx-listen-rabbitmq pgx-consume

check_step "Wait for Keycloak" wait_for_http "Keycloak" "http://localhost:8180/realms/master" 200 60
check_step "Wait for Morphis" bash -c '
  for i in $(seq 1 60); do
    code=$(docker run --rm --network "$(docker compose ls -q 2>/dev/null || echo workspace)_default" curlimages/curl:latest -s -o /dev/null -w "%{http_code}" http://app:4000/health 2>/dev/null || echo "000")
    if [ "$code" = "200" ]; then
      echo "  Morphis ready (HTTP $code)"
      exit 0
    fi
    sleep 1
  done
  echo "  ERROR: Morphis not ready after 60s (last HTTP $code)" >&2
  exit 1
'

check_step "Wait for indexing pipeline" bash -c '
  # RabbitMQ management API reports the attached-consumer count as
  # "consumers" (consumer_count is the AMQP Queue.DeclareOk field and
  # never appears here; reading it made this wait always time out).
  for i in $(seq 1 30); do
    body=$(curl -s -u guest:guest http://localhost:15672/api/queues/%2F/pgx-events || true)
    consumers=$(printf %s "$body" | python3 -c "import json,sys; d=json.load(sys.stdin); print(d.get(\"consumers\", d.get(\"consumer_count\", 0)))" 2>/dev/null || echo 0)
    if [ "$consumers" -ge 1 ] 2>/dev/null; then
      echo "  pipeline consuming ($consumers consumer on pgx-events)"
      exit 0
    fi
    sleep 2
  done
  echo "  ERROR: indexing pipeline did not attach a consumer to pgx-events" >&2
  echo "  last management API response: $body" >&2
  exit 1
'

check_step "Keycloak setup" python3 scripts/keycloak-setup.py
check_step "Seed ES" bash seed_es.sh
check_step "Run hurl tests" docker compose run --rm tests

verify_relation_batch() {
  # Strip ANSI color codes: tracing emits them between field names and
  # values (queries<ESC>[0m=<ESC>[0m1), which breaks a plain grep.
  local logs
  logs=$(docker compose logs app 2>/dev/null | sed 's/\x1b\[[0-9;]*m//g' | grep "relation_batch" || true)
  if [ -z "$logs" ]; then
    echo "  ERROR: no relation_batch log lines found in app output" >&2
    return 1
  fi
  # No pipe into grep -q: with pipefail, grep closing the pipe early
  # SIGPIPEs echo and the check false-fails on large log output.
  if ! grep -q "queries=1" <<<"$logs"; then
    echo "  ERROR: expected queries=1 but found: $logs" >&2
    return 1
  fi
  echo "$logs"
  echo "  OK: relation resolvers batched (queries=1, not N)"
}
check_step "Verify N+1 is gone (relation_batch log)" verify_relation_batch

echo ""
echo "=== All backend checks passed ==="
