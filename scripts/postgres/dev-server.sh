#!/usr/bin/env bash
# Serve a built wyrd-server (with embedded SPA) against an ephemeral local Postgres.
#
# The wrapper creates a platform login that owns the database and a separate
# tenant login, as a DBA would; `wyrd-server migrate` then runs as the platform
# login exactly as a deployment does, and the server serves with both URLs.
# One public origin is resolved from WYRD_PUBLIC_URL (default http://localhost:8080)
# and used consistently for setup, callbacks, and displayed sign-in links.
# Once it is ready, `wyrd-server setup` creates the `dev` tenant, its admin
# key, and its first human administrator, the User `development` with password
# `development-local` (setup requires 15 to 128 characters) bound to the tenant
# `admin` role. The key then replaces the Wyrd config directory's
# `credentials.toml`, where every SDK and CLI process finds it.
# With WYRD_DEV_BILLING naming the dev-billing binary, its example workspaces
# are seeded before that key is saved, and a failed seed stops the server.
# The database is discarded on exit, and the server's `.wyrd` data is removed
# before each start so a fresh database never replays an old Bifrost log.
set -Eeuo pipefail

readonly root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
exec "$root/scripts/postgres/with-test-postgres.sh" -- bash -c '
  set -Eeuo pipefail
  rm -rf .wyrd
  config=${WYRD_CONFIG_HOME:-${XDG_CONFIG_HOME:-$HOME/.config}/wyrd}
  server_bin=${CARGO_TARGET_DIR:-./target}/debug/wyrd-server
  public_url=${WYRD_PUBLIC_URL:-http://localhost:8080}
  public_url=${public_url%/}
  export WYRD_PUBLIC_URL="$public_url"
  "$server_bin" check-spa
  "$server_bin" migrate
  "$server_bin" "$@" &
  server=$!
  trap "kill -INT $server 2>/dev/null; wait $server" EXIT INT TERM
  until curl -sf http://127.0.0.1:8080/readyz >/dev/null; do
    kill -0 "$server" 2>/dev/null || exit 1
    sleep 1
  done
  setup=$(printf "development-local\n" | "$server_bin" setup --tenant dev --admin-username development --admin-password-stdin --server "$public_url")
  key=$(sed -n "s/^admin_credential: //p" <<< "$setup")
  [[ -n $key ]] || { echo "wyrd-server setup printed no tenant credential" >&2; exit 1; }
  # Seeded before the credential below, which tells dev:full the stack is ready, so a failed
  # seed stops the stack instead of advertising workspaces that are not there.
  if [[ -n ${WYRD_DEV_BILLING:-} ]]; then
    WYRD_PLATFORM_CREDENTIAL=$(grep -m1 "^wyrd_global_" <<< "$setup") "$WYRD_DEV_BILLING" seed ||
      { echo "the billing workspaces could not be seeded" >&2; exit 1; }
  fi
  # SDKs and the CLI refuse a saved credential others can read.
  mkdir -p "$config"
  chmod 700 "$config"
  printf "[default]\napi_key = \"%s\"\n" "$key" > "$config/credentials.toml"
  chmod 600 "$config/credentials.toml"
  printf "\nwyrd-server ready at %s; tenant dev key saved to %s\n" "$public_url" "$config/credentials.toml"
  printf "Sign in at %s/t/dev/login or %s/platform as development / development-local.\n\n" "$public_url" "$public_url"
  wait "$server"
' _ "$@"
