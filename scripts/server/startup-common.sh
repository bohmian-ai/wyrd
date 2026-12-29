# Shared by `test-startup-dev.sh`, `test-startup-prod.sh`, and
# `test-startup-identity.sh`: resolves an immutable official image ID (either
# supplied via `WYRD_STARTUP_IMAGE_ID` or freshly built via `scripts/build.sh`),
# starts a fresh external Postgres whose superuser plays the DBA, and cleans
# only lane-owned resources on exit. Each script sets `serving_env` before
# calling `start_app`.
set -Eeuo pipefail

readonly root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
readonly run_id="wyrd-startup-${startup_journey:?}-$$"
readonly tag="$run_id:test"
# Replaced by the immutable image ID; every container runs by ID.
image=""
lane_owned_image=0
readonly net="$run_id" pg="$run_id-pg" app="$run_id-app" volume="$run_id-data" keys="$run_id-keys"
readonly owner_pw=owner_pw_startup
# Under the repository, not /tmp: VM-backed Docker (Colima, Docker Desktop)
# shares only the user's home into the VM, so /tmp bind mounts arrive empty.
mkdir -p "$root/target"
readonly work="$(mktemp -d "$root/target/$run_id.XXXXXX")"
readonly ca_cert="$work/ca.crt"
passed=()

# Exits with the status it is given, else the status the EXIT trap fired with.
cleanup() {
  local status=${1:-$?}
  if [[ $status -ne 0 ]]; then
    docker logs "$app" >"$root/target/$run_id-app.log" 2>&1 || true
    echo "--- app logs (full log: target/$run_id-app.log)"; tail -n 80 "$root/target/$run_id-app.log"
  fi
  docker rm -f "$app" "$pg" >/dev/null 2>&1 || true
  docker volume rm -f "$volume" "$keys" >/dev/null 2>&1 || true
  docker network rm "$net" >/dev/null 2>&1 || true
  if [[ $lane_owned_image -eq 1 ]]; then
    docker image rm -f "$tag" >/dev/null 2>&1 || true
  fi
  rm -rf "$work"
  exit "$status"
}
trap cleanup EXIT

fail() { echo "FAIL: $*" >&2; exit 1; }
# The container superuser plays the DBA; Wyrd never receives its credential.
psql_owner() { docker exec -i "$pg" psql -v ON_ERROR_STOP=1 -qAt -U wyrd_owner -d wyrd "$@"; }
readonly acme_admin_username=acme-admin acme_admin_password=acme-admin-local
# `wyrd-server setup` for tenant acme with its first human administrator, whose password comes from stdin.
setup_acme() {
  printf '%s\n' "$acme_admin_password" \
    | docker exec -i -e SSL_CERT_FILE=/run/wyrd/tls/ca.crt "$app" wyrd-server setup \
      --server https://127.0.0.1:8080 \
      --tenant acme --admin-username "$acme_admin_username" --admin-password-stdin
}

serving_mounts=(-v "$volume:/var/lib/wyrd" -v "$keys:/run/wyrd:ro")

tls_curl() {
  curl --cacert "$ca_cert" "$@"
}

start_app() {
  local http_port public_url_env=()
  http_port="$(python3 -c 'import socket; s = socket.socket(); s.bind(("127.0.0.1", 0)); print(s.getsockname()[1]); s.close()')"
  http="https://127.0.0.1:$http_port"
  if ! printf '%s\n' "${serving_env[@]}" | grep -q '^WYRD_PUBLIC_URL='; then
    public_url_env=(-e "WYRD_PUBLIC_URL=$http")
  fi
  docker run -d --name "$app" --network "$net" "${serving_env[@]}" "${public_url_env[@]}" "${serving_mounts[@]}" \
    -e WYRD_SERVER_TLS_DIR=/run/wyrd/tls \
    -e "APP_ENV=$1" -p "127.0.0.1:${http_port}:8080" "$image" >/dev/null
  [[ "$(docker inspect -f '{{.Image}}' "$app")" == "$image" ]] || fail "app is not running $image"
  for _ in $(seq 1 180); do
    if tls_curl -fsS "$http/readyz" >/dev/null 2>&1; then
      verify_container_runtime
      return 0
    fi
    docker inspect -f '{{.State.Running}}' "$app" | grep -q true || fail "app exited during start"
    sleep 1
  done
  fail "app never became ready: $(tls_curl -sS "$http/readyz" 2>&1)"
}

# Verify the running container runs exactly one `wyrd-server` server process
# (never deduplicated across PIDs; only Monty pool child workers invoked with
# the exact `subprocess` argument and parented by that server PID are allowed)
# and does not open retired BFF/internal-gRPC ports (3000, 50053).
# Note: 127.0.0.1:8081 is wyrd-server's own default loopback metrics listener (http port + 1).
verify_container_runtime() {
  local top_out
  top_out="$(docker top "$app" -o pid,ppid,comm,args)"
  python3 - "$app" "$top_out" <<'PY' || fail "unexpected process topology in $app"
import sys

app = sys.argv[1]
lines = [line.strip() for line in sys.argv[2].splitlines() if line.strip()]
if len(lines) < 2:
    raise SystemExit(f"{app}: no processes reported by docker top")

servers = []
workers = []
for line in lines[1:]:
    parts = line.split(None, 3)
    if len(parts) < 4:
        raise SystemExit(f"{app}: malformed docker top row: {line!r}")
    pid, ppid, comm, args = parts
    if comm != "wyrd-server":
        raise SystemExit(f"{app}: unexpected non-wyrd-server process: {line}")
    argv = args.split()
    if len(argv) == 2 and argv[1] == "subprocess":
        workers.append((pid, ppid, line))
    else:
        servers.append((pid, ppid, line))

if len(servers) != 1:
    raise SystemExit(f"{app}: expected exactly 1 wyrd-server server process, found {len(servers)}: {servers}")
server_pid = servers[0][0]
for pid, ppid, line in workers:
    if ppid != server_pid:
        raise SystemExit(f"{app}: Monty worker {pid} not parented by server {server_pid}: {line}")
PY
  docker run --rm --network "container:$app" --entrypoint /bin/bash "$image" -c '
    set -euo pipefail
    for port in 3000 50053; do
      if (exec 3<>/dev/tcp/127.0.0.1/"$port") 2>/dev/null; then
        exec 3>&- 3<&-
        echo "retired port $port is unexpectedly listening" >&2
        exit 1
      fi
    done
  ' || fail "retired BFF/internal-gRPC listener detected inside $app"
}

# Direct Rust SPA delivery, hashed assets, device page, browser API-key refusal,
# human password sign-in, session validation, and cross-origin refusal.
ui_sign_in() {
  local key=$1 jar="$work/ui-cookies" headers="$work/ui-headers" code html script asset_headers
  html="$(tls_curl -fsS -H 'accept: text/html' "$http/")"
  grep -qi '<html' <<<"$html" || fail "SPA root did not return HTML"
  script="$(python3 -c '
import re, sys
m = re.search(r"src=[\x27\"](/assets/[^\"\x27?#]+\.m?js)", sys.stdin.read())
print(m.group(1) if m else "")
' <<<"$html")"
  [[ -n $script ]] || fail "SPA root HTML did not reference a local /assets/*.js script"

  asset_headers="$work/asset-headers"
  code="$(tls_curl -sS -o "$work/asset.js" -D "$asset_headers" -w '%{http_code}' "$http$script")"
  [[ $code == 200 ]] || fail "SPA asset $script returned $code"
  grep -qi '^content-type: text/javascript' "$asset_headers" || fail "SPA asset $script was not JavaScript"
  grep -qi '^cache-control: .*immutable' "$asset_headers" || fail "SPA asset $script lacked immutable Cache-Control"
  [[ -s "$work/asset.js" ]] || fail "SPA asset $script was empty"

  code="$(tls_curl -sS -o /dev/null -D "$headers" -w '%{http_code}' "$http/assets/__missing_probe__.js")"
  [[ $code == 404 ]] || fail "missing asset probe returned $code"
  if grep -qi '^content-type: text/html' "$headers"; then
    fail "missing asset probe fell through to HTML"
  fi

  tls_curl -fsS "$http/auth/device?tenant=acme" | grep 'Approve a Wyrd CLI login' >/dev/null \
    || fail "device page at the Rust origin"
  code="$(tls_curl -sS -o /dev/null -D "$headers" -w '%{http_code}' -X POST \
    -H "origin: $http" -H 'content-type: application/json' \
    -d "{\"tenant\":\"acme\",\"api_key\":\"$key\"}" "$http/auth/browser/api-key")"
  [[ $code == 40[1345] ]] || fail "/auth/browser/api-key was not refused: $code"
  if grep -qi '^set-cookie:.*wyrd_session' "$headers"; then
    fail "/auth/browser/api-key set a session cookie"
  fi

  # Cross-origin browser login mutation must be refused with 403.
  code="$(tls_curl -sS -o /dev/null -w '%{http_code}' -X POST \
    -H 'origin: http://evil.invalid' -H 'content-type: application/json' \
    -d "{\"tenant\":\"acme\",\"username\":\"$acme_admin_username\",\"password\":\"$acme_admin_password\"}" \
    "$http/auth/browser/password/login")"
  [[ $code == 403 ]] || fail "cross-origin password login was not refused with 403: $code"

  # Direct Rust browser password sign-in succeeds, sets session cookie, and serves SPA.
  rm -f "$jar"
  code="$(tls_curl -sS -o /dev/null -D "$headers" -c "$jar" -w '%{http_code}' -X POST \
    -H "origin: $http" -H 'content-type: application/json' \
    -d "{\"tenant\":\"acme\",\"username\":\"$acme_admin_username\",\"password\":\"$acme_admin_password\"}" \
    "$http/auth/browser/password/login")"
  [[ $code == 200 ]] || fail "human password sign-in returned $code"
  grep -qi '^set-cookie:.*wyrd_session' "$headers" || fail "human password sign-in set no session cookie"
  [[ "$(tls_curl -sS -o /dev/null -w '%{http_code}' -b "$jar" "$http/auth/browser/session?tenant=acme")" == 200 ]] \
    || fail "authenticated browser session check failed"
  [[ "$(tls_curl -sS -o /dev/null -w '%{http_code}' -b "$jar" -H 'accept: text/html' "$http/t/acme")" == 200 ]] \
    || fail "signed-in tenant SPA page failed"
}

# Platform SPA document routes serve anonymous HTML directly from Rust while
# platform APIs stay JSON/problem+json and never fall through to HTML.
platform_console_routes() {
  local path answer
  for path in /platform /platform/ui /platform/ui/providers /platform/ui/callback; do
    answer="$(tls_curl -sS -o /dev/null -w '%{http_code} %{content_type}' -H 'accept: text/html' "$http$path")"
    [[ $answer == "200 text/html"* ]] || fail "$path did not serve SPA HTML: $answer"
  done
  tls_curl -fsS "$http/platform/browser/methods" | grep '"password":true' >/dev/null \
    || fail "platform sign-in methods failed"
  for path in /platform/browser/session /platform/tenants; do
    answer="$(tls_curl -sS -o /dev/null -w '%{http_code} %{content_type}' -H 'accept: text/html' "$http$path")"
    [[ $answer == "401 application/problem+json"* ]] || fail "$path fell through or returned unexpected answer: $answer"
  done
}

# Verify bounded graceful termination of the single Rust server container and
# clean restart running the exact same immutable image ID.
server_stop_and_restart() {
  local env_mode=$1 key=$2 before_img after_img
  before_img="$(docker inspect -f '{{.Image}}' "$app")"
  [[ $before_img == "$image" ]] || fail "pre-stop image mismatch: $before_img != $image"
  docker stop --time 30 "$app" >/dev/null || fail "bounded container stop failed"
  [[ "$(docker inspect -f '{{.State.Running}}' "$app")" == false ]] || fail "container still running after stop"
  docker rm -f "$app" >/dev/null
  start_app "$env_mode"
  after_img="$(docker inspect -f '{{.Image}}' "$app")"
  [[ $after_img == "$before_img" ]] || fail "restarted container image changed: $after_img != $before_img"
  ui_sign_in "$key"
}

# Resolve an immutable local image ID from WYRD_STARTUP_IMAGE_ID or build one
# with scripts/build.sh.
startup_resolve_image() {
  local distro="${1:-debian}" inspected_id
  if [[ "${WYRD_STARTUP_IMAGE_ID+x}" == x ]]; then
    echo "== image: using supplied WYRD_STARTUP_IMAGE_ID"
    [[ "$WYRD_STARTUP_IMAGE_ID" =~ ^sha256:[0-9a-f]{64}$ ]] \
      || fail "WYRD_STARTUP_IMAGE_ID must be a complete immutable local sha256 image ID, got: ${WYRD_STARTUP_IMAGE_ID:-<empty>}"
    inspected_id="$(docker image inspect -f '{{.Id}}' "$WYRD_STARTUP_IMAGE_ID" 2>/dev/null || true)"
    [[ "$inspected_id" == "$WYRD_STARTUP_IMAGE_ID" ]] \
      || fail "supplied WYRD_STARTUP_IMAGE_ID not found locally: $WYRD_STARTUP_IMAGE_ID"
    image="$inspected_id"
    lane_owned_image=0
  else
    echo "== build: server binary and the official image"
    image="$("$root/scripts/build.sh" image "$distro" "$tag")"
    [[ $image == sha256:* ]] || fail "the official build reported no immutable image ID: $image"
    lane_owned_image=1
  fi
}

# Verify no retired Node, NGINX, or UI artifacts exist in $image, check the
# embedded SPA, confirm wildcard plaintext refusal, and record provenance.
startup_verify_image() {
  local plaintext_refusal source_commit
  docker run --rm -u root --entrypoint /bin/sh "$image" -c '
    set -eu
    for cmd in node npm pnpm nginx; do
      if command -v "$cmd" >/dev/null 2>&1; then
        echo "unexpected runtime binary on PATH: $cmd" >&2
        exit 1
      fi
    done
    for retired in /app/ui /usr/local/lib/wyrd-ui /etc/nginx; do
      if [ -e "$retired" ]; then
        echo "unexpected retired directory: $retired" >&2
        exit 1
      fi
    done
    found_artifacts="$(find / /var/lib/wyrd -xdev \( \( -type f -o -type l \) \( -name "node" -o -name "npm" -o -name "pnpm" -o -name "nginx" -o -name "*.node" \) -o -name "wyrd-ai-ui" \))"
    if [ -n "$found_artifacts" ]; then
      echo "unexpected Node/NGINX/UI artifact in image: $found_artifacts" >&2
      exit 1
    fi
  ' || fail "product image failed retired-runtime filesystem inventory check"
  docker run --rm --entrypoint /usr/local/bin/wyrd-server "$image" check-spa >/dev/null \
    || fail "product image failed embedded SPA verification (wyrd-server check-spa)"

  # Verify the single-process image fails closed on wildcard plaintext without WYRD_SERVER_TLS_DIR.
  plaintext_refusal="$(docker run --rm -e WYRD_DATABASE_URL=postgres://wyrd:pw@127.0.0.1:5432/wyrd "$image" wyrd-server 2>&1 || true)"
  grep -q 'would serve plaintext beyond this host' <<<"$plaintext_refusal" \
    || fail "official image did not fail closed on plaintext 0.0.0.0 bind without WYRD_SERVER_TLS_DIR: $plaintext_refusal"

  source_commit="$(docker inspect -f '{{index .Config.Labels "org.opencontainers.image.revision"}}' "$image")"
  echo "image: $image source: $source_commit" | tee "$root/target/startup-$startup_journey-image-provenance.txt"
}

# Write stdin to /run/wyrd/<rel_path> in the $keys volume with owner-only
# permissions for the image's serving user.
put_key() {
  docker run --rm -i -u root -v "$keys:/run/wyrd" "$image" sh -c \
    "mkdir -p /run/wyrd/kms /run/wyrd/tls && cat >/run/wyrd/$1 && chown -R wyrd:wyrd /run/wyrd && chmod 0600 /run/wyrd/$1"
}

# Create the $keys volume and install an Ed25519 signing key and file-backed
# KMS key readable only by the image's serving user.
startup_prepare_signing_and_kms_keys() {
  docker volume create "$keys" >/dev/null
  openssl genpkey -algorithm ed25519 2>/dev/null | put_key signing.pem
  openssl rand -base64 32 | tr -d '\n' | put_key kms/v1
}

# Generate a self-signed loopback CA and leaf certificate (localhost /
# 127.0.0.1), install them into $keys, and export SSL_CERT_FILE.
startup_prepare_loopback_tls() {
  openssl req -x509 -newkey rsa:2048 -nodes -keyout "$work/ca.key" -out "$ca_cert" \
    -days 1 -subj "/CN=wyrd-startup-ca" >/dev/null 2>&1
  cat >"$work/leaf.ext" <<'EOF'
basicConstraints=CA:FALSE
keyUsage=digitalSignature,keyEncipherment
extendedKeyUsage=serverAuth
subjectAltName=DNS:localhost,IP:127.0.0.1
EOF
  openssl req -newkey rsa:2048 -nodes -keyout "$work/tls.key" -out "$work/tls.csr" \
    -subj "/CN=localhost" >/dev/null 2>&1
  openssl x509 -req -in "$work/tls.csr" -CA "$ca_cert" -CAkey "$work/ca.key" -CAcreateserial \
    -out "$work/tls.crt" -days 1 -extfile "$work/leaf.ext" >/dev/null 2>&1
  put_key tls/ca.crt <"$ca_cert"
  put_key tls/tls.crt <"$work/tls.crt"
  put_key tls/tls.key <"$work/tls.key"
  export SSL_CERT_FILE="$ca_cert"
}

# Create the lane's Docker network, data volume, and fresh external Postgres
# container, waiting until Postgres accepts connections.
startup_start_postgres() {
  echo "== fresh external Postgres"
  docker network create "$net" >/dev/null
  docker volume create "$volume" >/dev/null
  docker run -d --name "$pg" --network "$net" -e POSTGRES_DB=wyrd -e POSTGRES_USER=wyrd_owner \
    -e "POSTGRES_PASSWORD=$owner_pw" --tmpfs /var/lib/postgresql/data postgres:16 >/dev/null
  local pg_ready=0
  for _ in $(seq 1 60); do
    if docker exec "$pg" pg_isready -h 127.0.0.1 -U wyrd_owner -d wyrd >/dev/null 2>&1; then
      pg_ready=1
      break
    fi
    sleep 1
  done
  [[ $pg_ready -eq 1 ]] || fail "external Postgres $pg never became ready"
}

# Run the complete default startup-journey fixture setup. Callers that only
# want reusable functions may set WYRD_STARTUP_LIBRARY_ONLY=1 before sourcing
# this file and invoke individual helpers directly.
startup_prepare_default_fixture() {
  startup_resolve_image debian
  startup_verify_image
  startup_prepare_signing_and_kms_keys
  startup_prepare_loopback_tls
  startup_start_postgres
}

if [[ "${WYRD_STARTUP_LIBRARY_ONLY:-0}" != 1 ]]; then
  startup_prepare_default_fixture
fi
