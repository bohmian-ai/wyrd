# Shared by `test-startup-dev.sh` and `test-startup-prod.sh`: builds the
# official image from this checkout, starts a fresh external Postgres whose
# superuser plays the DBA, and cleans everything up on exit. Each script sets
# `serving_env` before calling `start_app`.
set -Eeuo pipefail

readonly root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
readonly run_id="wyrd-startup-${startup_journey:?}-$$"
readonly tag="$run_id:test"
# Replaced by the immutable image ID the build produces; every container runs by ID.
image="$tag"
readonly net="$run_id" pg="$run_id-pg" app="$run_id-app" volume="$run_id-data" keys="$run_id-keys"
readonly owner_pw=owner_pw_startup
# Under the repository, not /tmp: VM-backed Docker (Colima, Docker Desktop)
# shares only the user's home into the VM, so /tmp bind mounts arrive empty.
mkdir -p "$root/target"
readonly work="$(mktemp -d "$root/target/$run_id.XXXXXX")"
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
  docker image rm -f "$tag" >/dev/null 2>&1 || true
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
    | docker exec -i "$app" wyrd-server setup --tenant acme --admin-username "$acme_admin_username" --admin-password-stdin
}

serving_mounts=(-v "$volume:/var/lib/wyrd" -v "$keys:/run/wyrd:ro")

start_app() {
  local http_port public_url_env=()
  http_port="$(python3 -c 'import socket; s = socket.socket(); s.bind(("127.0.0.1", 0)); print(s.getsockname()[1]); s.close()')"
  http="http://127.0.0.1:$http_port"
  if ! printf '%s\n' "${serving_env[@]}" | grep -q '^WYRD_PUBLIC_URL='; then
    public_url_env=(-e "WYRD_PUBLIC_URL=$http")
  fi
  docker run -d --name "$app" --network "$net" "${serving_env[@]}" "${public_url_env[@]}" "${serving_mounts[@]}" \
    -e "APP_ENV=$1" -p "127.0.0.1:${http_port}:8080" -p 127.0.0.1:50051:50051 "$image" >/dev/null
  [[ "$(docker inspect -f '{{.Image}}' "$app")" == "$image" ]] || fail "app is not running $image"
  for _ in $(seq 1 180); do
    curl -fsS "$http/readyz" >/dev/null 2>&1 && return 0
    docker inspect -f '{{.State.Running}}' "$app" | grep -q true || fail "app exited during start"
    sleep 1
  done
  fail "app never became ready through nginx: $(curl -sS "$http/readyz" 2>&1)"
}

# The production UI at nginx's public origin, as a browser uses it: the
# authorization server's device page answers there, browser API-key sign-in is
# refused without setting a session cookie, and human password sign-in opens
# tenant acme's page.
ui_sign_in() {
  local key=$1 jar="$work/ui-cookies" headers="$work/ui-headers" answer code
  curl -fsS -H 'accept: text/html' "$http/" | grep -i '<html' >/dev/null || fail "UI root through nginx"
  curl -fsS "$http/auth/device?tenant=acme" | grep 'Approve a Wyrd CLI login' >/dev/null \
    || fail "device page at the UI origin through nginx"
  if curl -fsS -H 'accept: text/html' "$http/t/acme/login" | grep -q 'login/api-key'; then
    fail "login page still links to browser API-key sign-in"
  fi
  code="$(curl -sS -o /dev/null -D "$headers" -w '%{http_code}' -X POST \
    -H "origin: $http" -H 'content-type: application/json' \
    -d "{\"tenant\":\"acme\",\"api_key\":\"$key\"}" "$http/auth/browser/api-key")"
  [[ $code == 40[1345] ]] || fail "/auth/browser/api-key was not refused through nginx: $code"
  if grep -qi '^set-cookie:.*wyrd_session_' "$headers"; then
    fail "/auth/browser/api-key set a session cookie"
  fi
  code="$(curl -sS -o /dev/null -D "$headers" -w '%{http_code}' -X POST \
    -H "origin: $http" -H 'accept: text/html' --data-urlencode "apiKey=$key" \
    "$http/t/acme/login/api-key")"
  [[ $code == 40[1345] ]] || fail "/t/acme/login/api-key was not refused through nginx: $code"
  if grep -qi '^set-cookie:.*wyrd_session_' "$headers"; then
    fail "/t/acme/login/api-key set a session cookie"
  fi
  answer="$(curl -sS -o /dev/null -w '%{http_code} %{redirect_url}' -c "$jar" \
    -H "origin: $http" -H 'accept: text/html' \
    -d intent=password \
    --data-urlencode "username=$acme_admin_username" \
    --data-urlencode "password=$acme_admin_password" \
    "$http/t/acme/login")"
  [[ $answer == "303 $http/t/acme" ]] || fail "human password sign-in through nginx: $answer"
  [[ "$(curl -sS -o /dev/null -w '%{http_code}' -b "$jar" -H 'accept: text/html' "$http/t/acme")" == 200 ]] \
    || fail "signed-in tenant page through nginx"
}

# The platform console's pages answer from the UI at nginx's public origin,
# ahead of the server's `/platform/*` API: `/platform` is the entry, and
# `/platform/ui` and its subtree send a browser without a console session to
# it, and their route data answers from the UI too. The console's browser
# API and the platform API keep the server's answers.
platform_console_routes() {
  local path answer
  curl -fsS -H 'accept: text/html' "$http/platform" | grep -E '<h1[^>]*>Platform admin</h1>' >/dev/null \
    || fail "platform entry page through nginx"
  for path in /platform/ui /platform/ui/providers /platform/ui/callback; do
    answer="$(curl -sS -o /dev/null -w '%{http_code} %{content_type}' -H 'accept: text/html' "$http$path")"
    [[ $answer == 303* || $answer == "200 text/html"* ]] || fail "$path through nginx answered from the server: $answer"
  done
  # Client navigation reads route data: nginx sends the console's exact data
  # locations and its subtree's `.data` to the UI, which answers as React Router.
  for path in /platform.data /platform/ui.data /platform/ui/workspaces.data; do
    curl -sS -D - -o /dev/null "$http$path" | grep -i '^x-remix-response:' >/dev/null \
      || fail "$path through nginx answered from the server"
  done
  answer="$(curl -sS -o /dev/null -w '%{http_code} %{redirect_url}' -H 'accept: text/html' "$http/platform/ui/providers")"
  [[ $answer == "303 $http/platform" ]] || fail "console page without a session through nginx: $answer"
  curl -fsS "$http/platform/browser/methods" | grep '"password":true' >/dev/null \
    || fail "platform sign-in methods through nginx"
  for path in /platform/browser/session /platform/tenants; do
    answer="$(curl -sS -o /dev/null -w '%{http_code} %{content_type}' "$http$path")"
    [[ $answer == "401 application/problem+json"* ]] || fail "$path through nginx: $answer"
  done
}

# One child's unsolicited exit ends the container: the BFF is killed and the
# entrypoint must stop wyrd-server and nginx with it.
ui_exit_stops_app() {
  # The bracket keeps this probe's own command lines from matching.
  docker exec "$app" sh -c 'for p in /proc/[0-9]*; do
    tr "\0" " " <"$p/cmdline" 2>/dev/null | grep -q "ui/build/[i]ndex.js" && kill "${p#/proc/}"
  done; true'
  for _ in $(seq 1 60); do
    docker inspect -f '{{.State.Running}}' "$app" | grep -q false && return 0
    sleep 1
  done
  fail "the container kept running after its UI exited"
}

echo "== build: server binary and the official image"
image="$("$root/scripts/build.sh" image debian "$tag")"
[[ $image == sha256:* ]] || fail "the official build reported no immutable image ID: $image"
source_commit="$(docker inspect -f '{{index .Config.Labels "org.opencontainers.image.revision"}}' "$image")"
echo "image: $image source: $source_commit" | tee "$root/target/startup-$startup_journey-image-provenance.txt"
# The server reads only owner-only key files, so the signing key and the
# deployment's file-backed [kms] key are written into a volume as the image's
# serving user, the way mounted secrets are delivered.
docker volume create "$keys" >/dev/null
put_key() {
  docker run --rm -i -u root -v "$keys:/run/wyrd" "$image" sh -c \
    "mkdir -p /run/wyrd/kms && cat >/run/wyrd/$1 && chown -R wyrd:wyrd /run/wyrd && chmod 0600 /run/wyrd/$1"
}
openssl genpkey -algorithm ed25519 2>/dev/null | put_key signing.pem
openssl rand -base64 32 | tr -d '\n' | put_key kms/v1

echo "== fresh external Postgres"
docker network create "$net" >/dev/null
docker volume create "$volume" >/dev/null
docker run -d --name "$pg" --network "$net" -e POSTGRES_DB=wyrd -e POSTGRES_USER=wyrd_owner \
  -e "POSTGRES_PASSWORD=$owner_pw" --tmpfs /var/lib/postgresql/data postgres:16 >/dev/null
for _ in $(seq 1 60); do
  docker exec "$pg" pg_isready -h 127.0.0.1 -U wyrd_owner -d wyrd >/dev/null 2>&1 && break
  sleep 1
done

