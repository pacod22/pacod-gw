#!/usr/bin/env bash
# Starts the PostgreSQL, ClickHouse and Valkey the tests use, on ports that do not collide with
# other stacks on a development machine (25433, 28123 and 26379). Safe to run again: running
# containers are left alone. The passwords are test values and the ports are bound to 127.0.0.1.
set -euo pipefail

start() {
  local name="$1"
  shift
  if docker ps --format '{{.Names}}' | grep -qx "$name"; then
    return
  fi
  if docker ps -a --format '{{.Names}}' | grep -qx "$name"; then
    docker start "$name" >/dev/null
  else
    docker run -d --name "$name" "$@" >/dev/null
  fi
}

# Parallel tests run many queries at once: Docker's 64 MB of shared memory runs out.
start pgw-test-pg --shm-size=256m -e POSTGRES_PASSWORD=test -e POSTGRES_DB=gw -p 127.0.0.1:25433:5432 \
  postgres:18.6-alpine3.24@sha256:9ba53c7d41ea093baf5c1ba635ba5434c4f979880527d49bb7d9237d3193085b
start pgw-test-ch -e CLICKHOUSE_SKIP_USER_SETUP=1 --ulimit nofile=262144:262144 -p 127.0.0.1:28123:8123 \
  clickhouse/clickhouse-server:26.8.17.4@sha256:2a079e2dc7938acff06e815d8182fb362f4c56f06793de2362d23058a10a2b9b
# The response cache's store; nothing is written to disk.
start pgw-test-valkey -p 127.0.0.1:26379:6379 valkey/valkey:9.1.2-alpine3.24@sha256:48332870af354a799964c0012ae1194a0bf2bf894eb508f945810596dc2d8d11 \
  valkey-server --save "" --appendonly no --requirepass test
for _ in $(seq 1 60); do
  if docker exec pgw-test-pg pg_isready -q -h 127.0.0.1 -U postgres 2>/dev/null &&
    curl -fsS -o /dev/null http://127.0.0.1:28123/ping 2>/dev/null &&
    docker exec pgw-test-valkey valkey-cli -a test --no-auth-warning ping 2>/dev/null | grep -qx PONG; then
    echo "test services are ready: postgres on 25433, clickhouse on 28123, valkey on 26379"
    exit 0
  fi
  sleep 1
done
echo "the test services did not become ready within 60 s" >&2
exit 1
