#!/usr/bin/env bash
# Reproducible benchmark: original Blombooru (Python) vs Blombooru-RS (Rust).
#
# Requires: podman, curl, python3, openssl, ~6 GB free disk.
# Run from the repository root:  bash bench/run.sh
#
# By default the Rust image is pulled from GHCR (the same image users deploy).
# Set BUILD_RS=1 to build it from this checkout's Dockerfile instead.
# Set CACHE=off to measure both applications without the Redis response cache.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
NET=benchnet
DB=bench-db
PY_IMG="${PY_IMG:-ghcr.io/mrblomblo/blombooru:latest}"
RS_IMG="${RS_IMG:-ghcr.io/finnynull/blombooru-rs:latest}"
PY_URL=http://127.0.0.1:8101
RS_URL=http://127.0.0.1:8102
OUT_DIR="${OUT_DIR:-/tmp/bench-out}"
CONCURRENCY="${CONCURRENCY:-8}"
DURATION="${DURATION:-20}"
CACHE="${CACHE:-on}"

# Throwaway credentials, generated per run so nothing secret is committed.
ADMIN_USER=admin
ADMIN_PASS="${ADMIN_PASS:-$(openssl rand -hex 12)}"
SECRET="${SECRET:-$(openssl rand -hex 32)}"
DB_PASS="${DB_PASS:-$(openssl rand -hex 16)}"

if [ "$CACHE" = off ]; then
    CACHE_ENABLED=false
    PY_OUT="$OUT_DIR/original-python-no-cache.json"
    RS_OUT="$OUT_DIR/rust-no-cache.json"
else
    CACHE_ENABLED=true
    PY_OUT="$OUT_DIR/original.json"
    RS_OUT="$OUT_DIR/rust.json"
fi

mkdir -p "$OUT_DIR"
log() { printf '\n=== %s ===\n' "$*"; }

wait_http() {
    local url=$1 name=$2
    for _ in $(seq 1 90); do
        if curl -fsS -m 2 -o /dev/null "$url"; then return 0; fi
        sleep 2
    done
    echo "timed out waiting for $name" >&2
    podman logs --tail 40 "$name" >&2 || true
    return 1
}

log "network and database"
podman network exists "$NET" 2>/dev/null || podman network create "$NET" >/dev/null
podman rm -f "$DB" bench-py bench-rs bench-redis >/dev/null 2>&1 || true
podman volume rm -f bench-py-data bench-py-media bench-rs-data bench-rs-media >/dev/null 2>&1 || true
podman run -d --name "$DB" --network "$NET" --network-alias benchdb \
    -e POSTGRES_PASSWORD="$DB_PASS" -e POSTGRES_USER=postgres \
    docker.io/library/postgres:17-alpine >/dev/null
for _ in $(seq 1 60); do
    podman exec "$DB" pg_isready -U postgres >/dev/null 2>&1 && break
    sleep 1
done
podman exec "$DB" psql -U postgres -c "DROP DATABASE IF EXISTS bench_py" >/dev/null
podman exec "$DB" psql -U postgres -c "DROP DATABASE IF EXISTS bench_rs" >/dev/null
podman exec "$DB" psql -U postgres -c "CREATE DATABASE bench_py" >/dev/null
podman exec "$DB" psql -U postgres -c "CREATE DATABASE bench_rs" >/dev/null

log "prepare rust image"
if [ "${BUILD_RS:-0}" = 1 ]; then
    podman build -q -t "$RS_IMG" -f "$ROOT/Dockerfile" "$ROOT" >/dev/null
elif podman image exists "$RS_IMG"; then
    echo "using existing local image $RS_IMG"
else
    podman pull -q "$RS_IMG" >/dev/null
fi

log "pull original image"
podman pull -q "$PY_IMG" >/dev/null

log "start redis (part of the original's default deployment)"
if [ "$CACHE" != off ]; then
    podman run -d --name bench-redis --network "$NET" --network-alias benchredis \
        docker.io/library/redis:7-alpine redis-server --save '' --appendonly no >/dev/null
    sleep 2
fi

log "start original (port 8101)"
podman run -d --name bench-py --network "$NET" -p 127.0.0.1:8101:8000 \
    -e APP_PORT=8000 -e APP_NAME=Blombooru \
    -e POSTGRES_USER=postgres -e POSTGRES_PASSWORD="$DB_PASS" \
    -e POSTGRES_HOST=benchdb -e POSTGRES_PORT=5432 -e POSTGRES_DB=bench_py \
    -e REDIS_ENABLED="$CACHE_ENABLED" -e REDIS_HOST=benchredis -e REDIS_PORT=6379 \
    -e BLOMBOORU_SECRET_KEY="$SECRET" \
    -v bench-py-data:/app/data -v bench-py-media:/app/media \
    "$PY_IMG" >/dev/null
wait_http "$PY_URL/" bench-py

log "onboard original"
curl -fsS -c /tmp/bench-py.cookies -X POST "$PY_URL/api/admin/onboarding" \
    -H 'Content-Type: application/json' \
    -d "{\"app_name\":\"Blombooru\",\"admin_username\":\"$ADMIN_USER\",\"admin_password\":\"$ADMIN_PASS\",\"database\":{\"host\":\"benchdb\",\"port\":5432,\"name\":\"bench_py\",\"user\":\"postgres\",\"password\":\"$DB_PASS\"},\"redis\":{\"host\":\"benchredis\",\"port\":6379,\"db\":0,\"password\":null,\"enabled\":$CACHE_ENABLED}}" >/dev/null

log "seed original"
python3 "$ROOT/bench/seed.py" --style py | podman exec -i "$DB" psql -q -U postgres -d bench_py

log "log in to original"
curl -fsS -c /tmp/bench-py.cookies -X POST "$PY_URL/api/admin/login" \
    -H 'Content-Type: application/json' \
    -d "{\"username\":\"$ADMIN_USER\",\"password\":\"$ADMIN_PASS\"}" >/dev/null

log "start rust (port 8102)"
podman run -d --name bench-rs --network "$NET" -p 127.0.0.1:8102:8000 \
    -e UVICORN_PORT=8000 -e APP_NAME=Blombooru \
    -e BLOMBOORU_BASE_DIR=/app \
    -e POSTGRES_HOST=benchdb -e POSTGRES_PORT=5432 -e POSTGRES_DB=bench_rs \
    -e POSTGRES_USER=postgres -e POSTGRES_PASSWORD="$DB_PASS" \
    -e REDIS_ENABLED="$CACHE_ENABLED" -e REDIS_HOST=benchredis -e REDIS_PORT=6379 \
    -e BLOMBOORU_SECRET_KEY="$SECRET" \
    -v bench-rs-data:/app/data -v bench-rs-media:/app/media \
    "$RS_IMG" >/dev/null
wait_http "$RS_URL/healthz" bench-rs

log "onboard rust"
curl -fsS -c /tmp/bench-rs.cookies -X POST "$RS_URL/api/admin/onboarding" \
    -H 'Content-Type: application/json' \
    -d "{\"admin_username\":\"$ADMIN_USER\",\"admin_password\":\"$ADMIN_PASS\",\"app_name\":\"Blombooru\",\"database\":{\"host\":\"benchdb\",\"port\":5432,\"name\":\"bench_rs\",\"user\":\"postgres\",\"password\":\"$DB_PASS\"},\"redis\":{\"host\":\"benchredis\",\"port\":6379,\"db\":0,\"password\":\"\",\"enabled\":$CACHE_ENABLED}}" >/dev/null

log "seed rust"
python3 "$ROOT/bench/seed.py" --style rs | podman exec -i "$DB" psql -q -U postgres -d bench_rs

log "log in to rust"
curl -fsS -c /tmp/bench-rs.cookies -X POST "$RS_URL/api/admin/login" \
    -H 'Content-Type: application/json' \
    -d "{\"username\":\"$ADMIN_USER\",\"password\":\"$ADMIN_PASS\"}" >/dev/null

cookie_of() { awk '$6 == "admin_token" { print "admin_token=" $7 }' "$1"; }
PY_COOKIE=$(cookie_of /tmp/bench-py.cookies)
RS_COOKIE=$(cookie_of /tmp/bench-rs.cookies)
[ -n "$PY_COOKIE" ] && [ -n "$RS_COOKIE" ] || { echo "missing session cookie" >&2; exit 1; }

log "verify identical result counts and endpoint smoke"
verify_counts() {
    local url=$1 cookie=$2 list search
    list=$(curl -fsS -H "Cookie: $cookie" "$url/api/media?limit=1")
    search=$(curl -fsS -H "Cookie: $cookie" "$url/api/search?q=tag_0007&limit=1")
    python3 -c '
import sys, json
print(sys.argv[1], "list:", json.loads(sys.argv[2]).get("total"),
      "search:", json.loads(sys.argv[3]).get("total"))
' "$url" "$list" "$search"
    for path in / /api/media?limit=50\&page=1 /api/search?q=tag_0007\&limit=50\&page=1 \
                /api/media/42 /api/tags/autocomplete?q=tag_000; do
        code=$(curl -s -o /dev/null -w '%{http_code}' -H "Cookie: $cookie" "$url$path")
        printf '%s %s -> %s\n' "$url" "$path" "$code"
    done
}
verify_counts "$PY_URL" "$PY_COOKIE"
verify_counts "$RS_URL" "$RS_COOKIE"

log "size and idle memory"
{
    for c in bench-py bench-rs; do
        img=$PY_IMG; [ "$c" = bench-rs ] && img=$RS_IMG
        printf '%s image: %s bytes, ' "$c" "$(podman image inspect --format '{{.Size}}' "$img")"
        podman stats --no-stream --format 'idle mem {{.MemUsage}}' "$c"
    done
} | tee "$OUT_DIR/sizes.txt"

if [ "$CACHE" != off ]; then
    log "flush caches before measuring"
    podman exec bench-redis redis-cli FLUSHALL >/dev/null 2>&1 || true
fi

log "benchmark original"
python3 "$ROOT/bench/benchmark.py" --url "$PY_URL" --cookie "$PY_COOKIE" \
    --label "original-python" --container bench-py \
    --concurrency "$CONCURRENCY" --duration "$DURATION" \
    --out "$PY_OUT" | tail -1

if [ "$CACHE" != off ]; then
    podman exec bench-redis redis-cli FLUSHALL >/dev/null 2>&1 || true
fi

log "benchmark rust"
python3 "$ROOT/bench/benchmark.py" --url "$RS_URL" --cookie "$RS_COOKIE" \
    --label "blombooru-rs" --container bench-rs \
    --concurrency "$CONCURRENCY" --duration "$DURATION" \
    --out "$RS_OUT" | tail -1

log "done"
echo "reports: $PY_OUT  $RS_OUT"
echo "containers bench-py/bench-rs/$DB/bench-redis are left running; remove with:"
echo "  podman rm -f bench-py bench-rs $DB bench-redis"
