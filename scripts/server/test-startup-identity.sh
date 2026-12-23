#!/usr/bin/env bash
# `test:identity:ui:container`: real provider sign-in directly against the
# official single-process Rust image (no NGINX, no Node BFF). Run inside
# `scripts/identity/with-identity-providers.sh`, which owns Keycloak and Dex.
#
# Resolves the immutable image ID (`WYRD_STARTUP_IMAGE_ID` or builds Debian via
# `startup-common.sh`), starts fresh external Postgres, serves the team
# deployment, sets up tenant `acme`, and joins the app to the providers' compose
# network. A dedicated test-only Node helper container (never pulled from the
# product image) shares the app's network namespace to forward loopback
# `8180 -> keycloak:8080` and `5556 -> dex:5556`, so server and browser observe
# the exact same discovery issuers (`http://localhost:8180/realms/wyrd-test`
# and `http://localhost:5556/dex`). Then
# `identity_ui_e2e::production_ui_container_journey` drives the direct Rust
# flow, restart, and logout at the single public origin.
startup_journey=identity
source "$(dirname "${BASH_SOURCE[0]}")/startup-common.sh"
readonly app_pw=app_pw_startup platform_pw=platform_pw_startup forwarder="$app-idp"
readonly forwarder_image="${WYRD_TEST_FORWARDER_IMAGE:-node:26.2.0-trixie-slim}"
# Forwarder removal is best effort; the shared cleanup always runs with the original status.
trap 'status=$?; docker rm -f "$forwarder" >/dev/null 2>&1 || true; cleanup "$status"' EXIT

serving_env=(
  -e "WYRD_DATABASE_URL=postgres://wyrd_tenant:${app_pw}@${pg}:5432/wyrd"
  -e "WYRD_PLATFORM_DATABASE_URL=postgres://wyrd_platform:${platform_pw}@${pg}:5432/wyrd"
  -e WYRD_STORAGE_URL=file:///var/lib/wyrd/storage
  -e WYRD_SIGNING_KEY_FILE=/run/wyrd/signing.pem
  -e WYRD_SERVER_TENANT_SLUG=acme
  -e WYRD_KMS_BACKEND=file
  -e WYRD_KMS_ACTIVE_KEY=v1
  -e WYRD_KMS_KEY_DIR=/run/wyrd/kms
  ${WYRD_LOG:+-e "WYRD_LOG=$WYRD_LOG"}
)

# Pipes each connection on a loopback port to `host:port` on the compose network.
readonly forward_js="\
const net = require('node:net');\
for (const [listen, host, port] of [[8180, 'keycloak', 8080], [5556, 'dex', 5556]])\
  net.createServer((client) => {\
    const upstream = net.connect(port, host);\
    client.on('error', () => upstream.destroy());\
    upstream.on('error', () => client.destroy());\
    client.pipe(upstream).pipe(client);\
  }).listen(listen, '127.0.0.1');"

verify_discovery_issuers() {
  local kc_issuer="${WYRD_KEYCLOAK_ISSUER:-http://localhost:8180/realms/wyrd-test}"
  local dex_issuer="${WYRD_DEX_ISSUER:-http://localhost:5556/dex}"
  for _ in $(seq 1 30); do
    if docker exec "$forwarder" node -e "
      (async () => {
        for (const [url, expected] of [
          ['${kc_issuer}/.well-known/openid-configuration', '${kc_issuer}'],
          ['${dex_issuer}/.well-known/openid-configuration', '${dex_issuer}'],
        ]) {
          const r = await fetch(url);
          if (!r.ok) process.exit(1);
          const j = await r.json();
          if (j.issuer !== expected) {
            console.error('issuer mismatch:', url, j.issuer, '!==', expected);
            process.exit(2);
          }
        }
      })().catch(() => process.exit(1));
    " >/dev/null 2>&1; then
      return 0
    fi
    sleep 1
  done
  fail "provider discovery issuers did not match browser URLs via test-only forwarder"
}

echo "== a DBA-created platform and tenant login, migrated"
{
  printf "CREATE ROLE wyrd_platform LOGIN PASSWORD '%s';\n" "$platform_pw"
  printf "CREATE ROLE wyrd_tenant LOGIN PASSWORD '%s';\n" "$app_pw"
  printf 'ALTER DATABASE wyrd OWNER TO wyrd_platform;\n'
  cat "$root/scripts/postgres/test-database-setup.sql"
} | psql_owner >/dev/null
docker run --rm --network "$net" "${serving_env[@]:0:4}" "$image" wyrd-server migrate

echo "== serve, set up acme, attach test-only provider forwarder"
start_app development
api_key="$(setup_acme | sed -n 's/^admin_credential: //p')"
[[ -n $api_key ]] || fail "setup disclosed no tenant credential"
providers="$(docker inspect -f '{{range $name, $_ := .NetworkSettings.Networks}}{{$name}}{{end}}' \
  "$(cd "$root" && docker compose ps -q keycloak)")"
docker network connect "$providers" "$app"
docker run -d --name "$forwarder" --network "container:$app" "$forwarder_image" \
  node -e "$forward_js" >/dev/null
verify_discovery_issuers

echo "== production_ui_container_journey at $http"
cd "$root"
journey_json="$(python3 -c '
import json, sys
print(json.dumps({
    "origin": sys.argv[1],
    "admin_key": sys.argv[2],
    "app": sys.argv[3],
    "forwarder": sys.argv[4],
    "forwarder_image": sys.argv[5],
    "forwarder_script": sys.argv[6],
    "image": sys.argv[7],
}))
' "$http" "$api_key" "$app" "$forwarder" "$forwarder_image" "$forward_js" "$image")"
SSL_CERT_FILE="$ca_cert" WYRD_UI_JOURNEY="$journey_json" \
  cargo nextest run --locked -p wyrd-testing --test server_platform --run-ignored=all --no-capture \
  -E 'test(=identity_ui_e2e::production_ui_container_journey)'
echo "identity UI container lane: PASS (image $image)"
