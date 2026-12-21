#!/usr/bin/env bash
# `test:server:startup:dev`: the development setup from the Get started guide,
# run against the official single-process Rust image. One ordinary login named
# `wyrd` owns its database; migrate, serve, and setup run with only
# WYRD_DATABASE_URL. The first human administrator signs in directly to Rust
# while browser API-key login and cross-origin mutations are refused, platform
# SPA routes serve HTML without shadowing platform APIs, and bounded container
# termination and restart preserve the pinned image and availability.
startup_journey=dev
source "$(dirname "${BASH_SOURCE[0]}")/startup-common.sh"
readonly dev_pw=dev_pw_startup

psql_owner -c "CREATE ROLE wyrd LOGIN PASSWORD '$dev_pw'" -c "CREATE DATABASE wyrd_dev OWNER wyrd"
serving_env=(
  -e "WYRD_DATABASE_URL=postgres://wyrd:${dev_pw}@${pg}:5432/wyrd_dev"
  ${WYRD_LOG:+-e "WYRD_LOG=$WYRD_LOG"}
)

echo "== dev journey: migrate, serve, setup"
docker run --rm --network "$net" "${serving_env[@]:0:2}" "$image" wyrd-server migrate
start_app development
api_key="$(setup_acme | sed -n 's/^admin_credential: //p')"
[[ -n $api_key ]] || fail "setup disclosed no tenant credential"

echo "== dev journey: embedded SPA, platform routes, bounded stop & restart"
ui_sign_in "$api_key"
platform_console_routes
server_stop_and_restart development "$api_key"
echo "server startup dev lane: PASS (image $image)"
