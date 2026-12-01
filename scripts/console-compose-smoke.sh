#!/usr/bin/env bash
# Timed "compose up, then open the panel" check for the console. Needs Docker with Compose 2.24+.
# Not run in CI (CI has no Docker job for this); `ui/console-core/test/host.test.ts` runs the same
# checks against a fake engine without Docker.
#
#   scripts/console-compose-smoke.sh [dev|deploy]
#
#   dev     docker-compose.dev.yml (default). Run `bun scripts/dev-identity.ts init` first.
#   deploy  deploy/docker-compose.yml with deploy/.env.
#
# It brings the stack up, waits for the engine's /health and the console's /healthz and /login,
# prints the elapsed seconds, and fails if /login or the UI bundle names a managed-only product.
# With VITRAL_ADMIN_TOKEN in the environment it also signs in and lists tables through the console.
#
# Environment:
#   SMOKE_TIMEOUT_SECS  overall limit, default 1800 (the first build compiles the engine in Docker)
#   SMOKE_BUILD=0       skip --build and use the images already built
#   SMOKE_DOWN=1        `compose down` (volumes kept) when it finishes
set -euo pipefail

cd "$(dirname "$0")/.."

mode=${1:-dev}
timeout_secs=${SMOKE_TIMEOUT_SECS:-1800}

case "$mode" in
  dev)
    if [ ! -f .vitral-dev/console.env ]; then
      echo "smoke: .vitral-dev/console.env is missing. Run: bun scripts/dev-identity.ts init" >&2
      exit 2
    fi
    compose=(docker compose -f docker-compose.dev.yml)
    engine_url="http://127.0.0.1:${VITRAL_DEV_PORT:-8787}"
    console_url="http://127.0.0.1:${VITRAL_DEV_CONSOLE_PORT:-8790}"
    ;;
  deploy)
    if [ ! -f deploy/.env ]; then
      echo "smoke: deploy/.env is missing. Run: cp deploy/.env.example deploy/.env and fill it in" >&2
      exit 2
    fi
    compose=(docker compose -f deploy/docker-compose.yml --env-file deploy/.env)
    engine_url="http://127.0.0.1:8787"
    console_url="http://127.0.0.1:8790"
    ;;
  *)
    echo "usage: scripts/console-compose-smoke.sh [dev|deploy]" >&2
    exit 2
    ;;
esac

for tool in docker curl; do
  command -v "$tool" > /dev/null || { echo "smoke: $tool is not installed" >&2; exit 2; }
done

if [ "${SMOKE_DOWN:-0}" = "1" ]; then
  trap '"${compose[@]}" down > /dev/null 2>&1 || true' EXIT
fi

# Managed-only words (the same list the console's frontier test forbids in its sources).
forbidden='(^|[^[:alnum:]_])(billing|stripe)([^[:alnum:]_]|$)|app[[:space:]]*sumo'

start=$(date +%s)
deadline=$((start + timeout_secs))
elapsed() { echo $(($(date +%s) - start)); }

up_args=(up -d)
[ "${SMOKE_BUILD:-1}" = "0" ] || up_args+=(--build)
if command -v timeout > /dev/null; then
  timeout "$timeout_secs" "${compose[@]}" "${up_args[@]}" || { echo "smoke: compose up failed or timed out after $(elapsed)s" >&2; exit 1; }
else
  "${compose[@]}" "${up_args[@]}"
fi
echo "compose up: $(elapsed)s"

wait_for() {
  local url=$1
  until curl -fsS -o /dev/null --max-time 5 "$url" 2> /dev/null; do
    if [ "$(date +%s)" -ge "$deadline" ]; then
      echo "smoke: timed out after $(elapsed)s waiting for $url" >&2
      "${compose[@]}" ps >&2 || true
      exit 1
    fi
    sleep 1
  done
}

wait_for "$engine_url/health"
echo "engine healthy: $(elapsed)s"
wait_for "$console_url/healthz"
wait_for "$console_url/login"
echo "panel open: $(elapsed)s ($console_url/login)"

login_html=$(curl -fsS --max-time 10 "$console_url/login")
if ! grep -q '<html lang="en"' <<< "$login_html"; then
  echo "smoke: /login is not the English console page" >&2
  exit 1
fi
if grep -Eiq "$forbidden" <<< "$login_html"; then
  echo "smoke: /login names a managed-only product" >&2
  exit 1
fi
# Into a variable first: with pipefail, `curl | grep -q` can report curl's SIGPIPE instead of the match.
bundle=$(curl -fsS --max-time 30 "$console_url/assets/main.js")
if grep -Eiq "$forbidden" <<< "$bundle"; then
  echo "smoke: the console bundle names a managed-only product" >&2
  exit 1
fi

if [ -n "${VITRAL_ADMIN_TOKEN:-}" ]; then
  # The token goes on stdin, not on the command line.
  token=${VITRAL_ADMIN_TOKEN//\\/\\\\}
  token=${token//\"/\\\"}
  headers=$(printf '{"token":"%s"}' "$token" | curl -sS --max-time 15 -o /dev/null -D - \
    -H 'x-vitral-console: 1' -H 'content-type: application/json' --data-binary @- "$console_url/api/session")
  status=$(head -n 1 <<< "$headers" | awk '{print $2}')
  if [ "$status" != "200" ]; then
    echo "smoke: sign-in with VITRAL_ADMIN_TOKEN answered $status" >&2
    exit 1
  fi
  cookie=$(grep -i '^set-cookie:' <<< "$headers" | head -n 1 | sed -E 's/^[Ss]et-[Cc]ookie: *([^;]*).*/\1/' | tr -d '\r')
  tables=$(curl -sS --max-time 15 -o /dev/null -w '%{http_code}' -H 'x-vitral-console: 1' \
    -H "cookie: $cookie" "$console_url/api/engine/admin/data/tables")
  if [ "$tables" != "200" ]; then
    echo "smoke: listing tables through the console answered $tables" >&2
    exit 1
  fi
  echo "signed in and listed tables: $(elapsed)s"
fi

echo "smoke: ok"
