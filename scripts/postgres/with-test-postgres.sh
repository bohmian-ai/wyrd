#!/usr/bin/env bash
# Own one complete, isolated Postgres lifecycle for the invoking command.
set -Eeuo pipefail

if [[ $# -lt 2 || $1 != "--" ]]; then
  echo "usage: $0 -- command [args ...]" >&2
  exit 64
fi
shift

readonly repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
readonly compose_file="${WYRD_POSTGRES_COMPOSE_FILE:-$repo_root/docker-compose.yml}"
# The process ids lead so the 48-character cut never drops them: worktrees with
# long, shared name prefixes would otherwise collide on one project. A caller
# that must prove which project it owned and that it was removed, such as the
# L1 benchmark supervisor, names it with WYRD_TEST_POSTGRES_PROJECT.
readonly compose_project="${WYRD_TEST_POSTGRES_PROJECT:-$(printf 'wyrd-test-%s-%s-%s' "${PPID:-0}" "${BASHPID:-$$}" "$(basename "$repo_root")" | tr '[:upper:]_./ ' '[:lower:]----' | tr -cd 'a-z0-9-' | cut -c1-48)}"
readonly admin_password="${WYRD_TEST_POSTGRES_ADMIN_PASSWORD:-wyrd_test_admin_pw}"
readonly tenant_password="${WYRD_TEST_POSTGRES_TENANT_PASSWORD:-wyrd_tenant_pw}"
readonly platform_password="${WYRD_TEST_POSTGRES_PLATFORM_PASSWORD:-wyrd_platform_pw}"
# Docker's CLI binds a plugin socket under TMPDIR and crashes when that path is
# longer than a Unix socket's, as a benchmark case's own TMPDIR is. The caller's
# command keeps its TMPDIR.
readonly compose=(env TMPDIR=/tmp docker compose --project-name "$compose_project" --file "$compose_file")

cleanup() {
  local status=$?
  trap - EXIT INT TERM
  "${compose[@]}" down --volumes --remove-orphans >/dev/null 2>&1 || {
    echo "failed to tear down Postgres Compose project '$compose_project'" >&2
    [[ $status -eq 0 ]] && status=1
  }
  return "$status"
}

handle_signal() {
  local signal=$1
  trap - EXIT INT TERM
  if ! "${compose[@]}" down --volumes --remove-orphans >/dev/null 2>&1; then
    echo "failed to tear down Postgres Compose project '$compose_project' after $signal" >&2
  fi
  kill -"$signal" "$$"
}

trap cleanup EXIT
trap 'handle_signal INT' INT
trap 'handle_signal TERM' TERM

# Bring the project up and return the host endpoint that actually accepts.
#
# `--wait` proves the server accepts TCP inside the container. It does not prove
# the published port is reachable from this host: under a VM-backed Docker
# (Colima/Lima, and Docker Desktop) the host side is an SSH forward that the VM
# manager creates asynchronously after the guest starts listening, so a healthy
# container is routinely reachable only seconds later -- and occasionally not at
# all, when that forwarder misses the guest port under churn. Waiting alone
# cannot fix the second case, so a project whose endpoint never opens is rebuilt
# once, which makes the forwarder observe a fresh guest port. Mailpit's SMTP and
# API ports are forwarded the same way, so they are probed the same way.
start_postgres() {
  # This function is called from an `if !` condition, which disables errexit for
  # everything it runs. Every command must therefore report its own failure,
  # or a Compose that never came up would fall through to the endpoint probe.
  "${compose[@]}" up --detach --wait postgres mailpit || return 1
  published mailpit 1025 || return 1
  mail_smtp="$host:$port"
  published mailpit 8025 || return 1
  mail_api="$host:$port"
  # Last, so `host` and `port` name Postgres for the rest of the script.
  published postgres 5432
}

# Set `host` and `port` to the host endpoint publishing `service`'s
# container port, once it accepts a TCP connection from this host.
published() {
  local service=$1 container_port=$2 endpoint
  endpoint="$("${compose[@]}" port --protocol tcp "$service" "$container_port")" || return 1
  if [[ ! $endpoint =~ ^(127\.0\.0\.1|localhost|0\.0\.0\.0):([1-9][0-9]*)$ ]]; then
    echo "Docker returned an invalid loopback $service endpoint: '$endpoint'" >&2
    return 1
  fi
  host="${BASH_REMATCH[1]}"
  port="${BASH_REMATCH[2]}"
  if [[ $host == "0.0.0.0" ]]; then
    host=127.0.0.1
  fi
  for _ in $(seq 1 60); do
    if (exec 3<>"/dev/tcp/${host}/${port}") 2>/dev/null; then
      return 0
    fi
    sleep 1
  done
  echo "$service endpoint ${host}:${port} (container port $container_port) never accepted a connection" >&2
  return 1
}

if ! start_postgres; then
  echo "A published endpoint never accepted a connection; rebuilding the project once" >&2
  "${compose[@]}" down --volumes --remove-orphans >/dev/null 2>&1 || true
  if ! start_postgres; then
    # An environment fault, not a test result, and it aborts the whole lane.
    # Print what the container and the host socket table say at the moment of
    # refusal so the next occurrence is diagnosable from the lane log.
    {
      echo "Endpoint ${host-unknown}:${port-unknown} still never accepted a connection"
      echo "--- compose ps"
      "${compose[@]}" ps --all
      echo "--- published ports"
      "${compose[@]}" port --protocol tcp postgres 5432 || true
      "${compose[@]}" port --protocol tcp mailpit 1025 || true
      "${compose[@]}" port --protocol tcp mailpit 8025 || true
      echo "--- host listeners on ${port-0}"
      (ss -lntp "sport = :${port-0}" || true) 2>/dev/null
      echo "--- postgres and mailpit logs (last 40 each)"
      "${compose[@]}" logs --tail 40 postgres mailpit || true
    } >&2
    exit 1
  fi
fi

# The Compose superuser plays the DBA: it creates two ordinary logins, hands
# the `wyrd` database to the platform login, and performs the per-database
# setup in `test-database-setup.sql`, as an operator would for a two-login
# deployment. The fixture repeats that setup for every database it creates.
# Serving code receives only the two serving URLs.
admin_dsn="postgres://wyrd_test_admin:${admin_password}@${host}:${port}/wyrd"
export DATABASE_URL="$admin_dsn"
export WYRD_TEST_DATABASE_ADMIN_URL="$admin_dsn"
export WYRD_DATABASE_URL="postgres://wyrd_tenant:${tenant_password}@${host}:${port}/wyrd"
export WYRD_PLATFORM_DATABASE_URL="postgres://wyrd_platform:${platform_password}@${host}:${port}/wyrd"

# Journey and e2e lanes boot one WyrdTestServer per test, each retaining an
# app pool sized for a production server (PoolConfig::app_defaults, 32). A test
# fixture never needs that, and the per-server cost is what caps how many tests
# can run at once against one Postgres. Cap the app pool and the Vala runtime
# pool (vala_pool_config, 16) here; the migration and platform-admin pools are
# already 2 and read their own suffixed vars.
export WYRD_DB_MAX_CONNECTIONS="${WYRD_DB_MAX_CONNECTIONS:-8}"
export WYRD_DB_MAX_CONNECTIONS_VALA="${WYRD_DB_MAX_CONNECTIONS_VALA:-8}"

# The local SMTP relay invitation-mail journeys send through, and its API.
export WYRD_TEST_MAILPIT_SMTP="$mail_smtp"
export WYRD_TEST_MAILPIT_API="http://$mail_api"

# Use the container's own psql so the client always matches the server.
{
  printf "CREATE ROLE wyrd_platform LOGIN PASSWORD '%s';\n" "$platform_password"
  printf "CREATE ROLE wyrd_tenant LOGIN PASSWORD '%s';\n" "$tenant_password"
  printf 'ALTER DATABASE wyrd OWNER TO wyrd_platform;\n'
  cat "$repo_root/scripts/postgres/test-database-setup.sql"
} | "${compose[@]}" exec -T postgres psql --username=wyrd_test_admin --dbname=wyrd \
  --set=ON_ERROR_STOP=1 --quiet

set +e
"$@"
status=$?
set -e
exit "$status"
