#!/usr/bin/env bash
# Rollback smoke test: boot the *Python* Blombooru app on a COPY of a
# Rust-migrated library (pgdata/data/media) and check it starts and answers
# HTTP. Proves the documented Rust -> Python rollback swap works.
#
# Safety:
#   - SOURCE_ROOT is copied first; the copy is what gets mounted. The source
#     is never written to.
#   - Refuses to run if SOURCE_ROOT is a live deployment path (/mnt/*) or if
#     WORK_ROOT equals / contains SOURCE_ROOT.
#   - Throwaway containers/network (db-rollback / web-rollback on
#     18082 by default) are removed on exit unless KEEP=1. The copied
#     volumes under WORK_ROOT are kept unless CLEANUP_COPY=1.
#   - No live containers are touched and no credentials are printed.
#
# Requirements: podman (rootless ok), python3 on the host (for the settings
# patch), and either POSTGRES_PASSWORD matching the copied pgdata, or an
# existing container named `db` whose POSTGRES_* env can be reused (the
# maintainer's test box). Redis is disabled for the test (cache-only).
#
# Usage:
#   POSTGRES_PASSWORD=... ./scripts/rollback-smoke.sh
#   SOURCE_ROOT=~/blombooru-test-root WORK_ROOT=~/blombooru-rollback-root \
#     UPSTREAM_IMAGE=ghcr.io/mrblomblo/blombooru:latest ./scripts/rollback-smoke.sh

set -euo pipefail

SOURCE_ROOT="${SOURCE_ROOT:-$HOME/blombooru-test-root}"
WORK_ROOT="${WORK_ROOT:-$HOME/blombooru-rollback-root}"
UPSTREAM_IMAGE="${UPSTREAM_IMAGE:-ghcr.io/mrblomblo/blombooru:latest}"
PORT="${PORT:-18082}"
NETWORK="blombooru-rollback-net"
DB="db-rollback"
WEB="web-rollback"

case "$SOURCE_ROOT" in
  /mnt/*)
    echo "refusing: SOURCE_ROOT $SOURCE_ROOT looks like a live deployment path" >&2
    exit 2 ;;
esac
[ -d "$SOURCE_ROOT/pgdata" ] && [ -d "$SOURCE_ROOT/data" ] && [ -d "$SOURCE_ROOT/media" ] || {
  echo "refusing: $SOURCE_ROOT must contain pgdata/, data/ and media/" >&2
  exit 2
}
[ "$WORK_ROOT" != "$SOURCE_ROOT" ] || { echo "refusing: WORK_ROOT == SOURCE_ROOT" >&2; exit 2; }
case "$WORK_ROOT" in
  "$SOURCE_ROOT"|"$SOURCE_ROOT"/*)
    echo "refusing: WORK_ROOT is inside SOURCE_ROOT" >&2; exit 2 ;;
esac

cleanup() {
  if [ "${KEEP:-0}" != "1" ]; then
    podman rm -f "$WEB" "$DB" >/dev/null 2>&1 || true
    podman network rm "$NETWORK" >/dev/null 2>&1 || true
  fi
  if [ "${CLEANUP_COPY:-0}" = "1" ]; then
    podman unshare rm -rf "$WORK_ROOT" >/dev/null 2>&1 || rm -rf "$WORK_ROOT" || true
  fi
}
trap cleanup EXIT

echo "== copying $SOURCE_ROOT -> $WORK_ROOT (source untouched)"
podman rm -f "$WEB" "$DB" >/dev/null 2>&1 || true
podman network rm "$NETWORK" >/dev/null 2>&1 || true
rm -rf "$WORK_ROOT"
mkdir -p "$WORK_ROOT"
podman unshare cp -a "$SOURCE_ROOT"/. "$WORK_ROOT"/

echo "== patching copy's settings.json (db host=$DB, redis disabled)"
podman unshare python3 - "$WORK_ROOT/data/settings.json" "$DB" <<'PY'
import json, sys
p, host = sys.argv[1], sys.argv[2]
d = json.load(open(p))
d.setdefault('database', {})['host'] = host
d.setdefault('database', {})['port'] = 5432
r = d.setdefault('redis', {})
if isinstance(r, dict):
    r['enabled'] = False
json.dump(d, open(p, 'w'), indent=2)
print('patched copy settings:', host)
PY

echo "== database credentials for the copied pgdata"
ENV_FILE="$(mktemp)"
trap 'rm -f "$ENV_FILE"; cleanup' EXIT
chmod 600 "$ENV_FILE"
if [ -n "${POSTGRES_PASSWORD:-}" ]; then
  {
    echo "POSTGRES_USER=${POSTGRES_USER:-postgres}"
    echo "POSTGRES_PASSWORD=$POSTGRES_PASSWORD"
    echo "POSTGRES_DB=${POSTGRES_DB:-blombooru}"
  } > "$ENV_FILE"
elif podman container exists db; then
  podman inspect --format '{{range .Config.Env}}{{println .}}{{end}}' db \
    | grep '^POSTGRES_' > "$ENV_FILE"
  echo "reusing POSTGRES_* env from existing 'db' container (values not printed)"
else
  echo "set POSTGRES_PASSWORD to the password the copied pgdata was initialized with" >&2
  exit 2
fi

podman network exists "$NETWORK" || podman network create "$NETWORK" >/dev/null

echo "== starting throwaway PostgreSQL 17 on the copy"
podman run -d --network "$NETWORK" --name "$DB" --security-opt label=disable \
  --env-file "$ENV_FILE" \
  -v "$WORK_ROOT/pgdata:/var/lib/postgresql/data" \
  docker.io/library/postgres:17 >/dev/null
for _ in $(seq 1 30); do
  podman exec "$DB" pg_isready -q 2>/dev/null && break
  sleep 2
done
podman exec "$DB" pg_isready

echo "== starting upstream Python app ($UPSTREAM_IMAGE) on the copy, port $PORT"
podman pull "$UPSTREAM_IMAGE" >/dev/null
podman run -d --network "$NETWORK" --name "$WEB" --security-opt label=disable \
  -p "$PORT:8000" \
  --env-file "$ENV_FILE" \
  -e "POSTGRES_HOST=$DB" -e POSTGRES_PORT=5432 \
  -e REDIS_ENABLED=false -e UVICORN_PORT=8000 \
  -v "$WORK_ROOT/media:/app/media" -v "$WORK_ROOT/data:/app/data" \
  "$UPSTREAM_IMAGE" >/dev/null

echo "== waiting for HTTP responses from the Python app"
code="000"
for _ in $(seq 1 60); do
  if ! podman container exists "$WEB" || [ "$(podman inspect -f '{{.State.Running}}' "$WEB")" != "true" ]; then
    echo "FAIL: $WEB is not running; last log lines:" >&2
    podman logs --tail 50 "$WEB" >&2 || true
    exit 1
  fi
  code="$(curl -s -o /dev/null -w '%{http_code}' "http://127.0.0.1:$PORT/" 2>/dev/null || true)"
  case "$code" in
    [1-5][0-9][0-9]) break ;;
  esac
  sleep 2
done
case "$code" in
  [1-5][0-9][0-9]) ;;
  *) echo "FAIL: no HTTP response from Python app (last code: ${code:-empty})" >&2; podman logs --tail 50 "$WEB" >&2 || true; exit 1 ;;
esac
echo "GET / -> HTTP $code"

media_code="$(curl -s -o /tmp/rollback-media.json -w '%{http_code}' "http://127.0.0.1:$PORT/api/media/?limit=1" 2>/dev/null || true)"
case "$media_code" in
  [1-9][0-9][0-9]) ;;
  *) media_code="000" ;;
esac
echo "GET /api/media/?limit=1 -> HTTP $media_code (200 or 401/403 both prove the app booted and read the copied DB)"
case "$media_code" in
  000|5*) echo "FAIL: media API did not answer cleanly" >&2; podman logs --tail 50 "$WEB" >&2 || true; exit 1 ;;
esac

echo "== summary"
podman ps --format '{{.Names}} {{.Status}}' | grep -E "^$DB |^$WEB " || true
echo "ROLLBACK_SMOKE_OK: upstream Python app booted on the Rust-migrated copy at $WORK_ROOT"
echo "(containers/network are removed on exit unless KEEP=1; the copy is kept unless CLEANUP_COPY=1)"
