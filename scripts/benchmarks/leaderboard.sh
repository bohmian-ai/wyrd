#!/usr/bin/env bash
# Run the Gateway leaderboard through `benchmark:gateway:leaderboard`.
#
# Everything but `--report` first builds the shipped wyrd-server and the
# capacity driver. `--smoke` builds both without LTO unless
# WYRD_LEADERBOARD_BUILD_PROFILE names a profile; a pilot or official run
# refuses any profile but the published `dist`. `--report` reads saved
# records only, so it builds just the driver. The driver owns every other
# argument and its exit code: 0 when the whole comparison held, 2 otherwise.
set -Eeuo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/../.."

smoke=false
report=false
for argument in "$@"; do
  case $argument in
    --smoke) smoke=true ;;
    --report | --report=*) report=true ;;
  esac
done

if [[ $# -eq 0 || $1 == --help || $1 == -h || $report == true ]]; then
  exec cargo run --locked --quiet -p wyrd-capacity --bin capacity -- leaderboard "$@"
fi
if [[ $smoke == true ]]; then
  export WYRD_LEADERBOARD_BUILD_PROFILE="${WYRD_LEADERBOARD_BUILD_PROFILE:-release-fast}"
else
  export WYRD_LEADERBOARD_BUILD_PROFILE="${WYRD_LEADERBOARD_BUILD_PROFILE:-dist}"
  if [[ $WYRD_LEADERBOARD_BUILD_PROFILE != dist ]]; then
    echo "capacity leaderboard: a pilot or official run measures the published dist profile" >&2
    exit 2
  fi
fi

mise run bench:build:leaderboard
# Cargo keeps `dev` output under `debug`, and every other profile under its name.
directory="${WYRD_LEADERBOARD_BUILD_PROFILE/#dev/debug}"
exec "${CARGO_TARGET_DIR:-target}/$directory/capacity" leaderboard "$@"
