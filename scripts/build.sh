#!/usr/bin/env bash
# Builds the Wyrd server bundle and the official images. Release CI, the
# startup lanes, kind, and `mise run docker:build` all build through here; tool
# versions come from mise.toml.
#
#   scripts/build.sh bundle
#       Builds this host's bundle into ${WYRD_BUILD_STAGE_DIR:-$root}/release/:
#       the single wyrd-server binary with the compiled Vite SPA embedded at
#       build time (which also runs as the Monty worker it spawns for Verifier
#       code). Node is build tooling only; no UI directory or Node runtime is
#       packaged.
#       WYRD_PROFILE names the Cargo profile (default release; published
#       bundles use dist). WYRD_BUILD_PACKAGE selects the Cargo package
#       (default wyrd-server), WYRD_BUILD_BIN selects the compiled executable
#       name (default $WYRD_BUILD_PACKAGE), and WYRD_BUILD_STAGE_DIR selects
#       an isolated staging root (default repository root) whose release/
#       directory receives the staged wyrd-server binary. A Linux bundle links
#       this host's glibc and runs on that glibc or newer: release builds the
#       gnu bundles on Ubuntu 22.04 and the rocky bundle on Rocky Linux 9.
#
#   scripts/build.sh image <debian|rocky> <tag> [docker build args...]
#       On Linux: builds this host's bundle, then
#       docker/official/<distro>/Dockerfile from it, and prints the image ID.
#       When WYRD_BUILD_STAGE_DIR differs from the repository root, the image
#       builds from that isolated staging directory without touching $root/release.
#       The debian image runs a bundle from any host whose glibc is no newer
#       than Debian 13's; the rocky image needs a bundle built on Rocky 9.
set -Eeuo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$root"

usage() {
  echo "usage: $0 bundle | image <debian|rocky> <tag> [docker build args...]" >&2
  exit 2
}

resolve_stage_dir() {
  local raw="${WYRD_BUILD_STAGE_DIR-$root}"
  [[ -n $raw ]] || { echo "WYRD_BUILD_STAGE_DIR must not be empty" >&2; exit 2; }
  mkdir -p "$raw"
  (cd "$raw" && pwd)
}

bundle() {
  local profile="${WYRD_PROFILE:-release}" target="${CARGO_TARGET_DIR:-$root/target}"
  local package="${WYRD_BUILD_PACKAGE:-wyrd-server}"
  local bin_name="${WYRD_BUILD_BIN:-$package}"
  local stage_dir
  stage_dir="$(resolve_stage_dir)"
  local profile_dir="$profile" out="$stage_dir/release" ui=crates/wyrd/wyrd-server/wyrd-ui
  [[ $profile == dev ]] && profile_dir=debug
  # wyrd-server's text outgrows aarch64's +/-128 MiB direct-call range, and GNU
  # ld fails with `relocation truncated to fit: R_AARCH64_CALL26` instead of
  # placing veneers; lld inserts range-extension thunks.
  if [[ "$(uname -s)-$(uname -m)" == Linux-aarch64 ]]; then
    export RUSTFLAGS="${RUSTFLAGS:+$RUSTFLAGS }-C link-arg=-fuse-ld=lld"
  fi

  pnpm --dir "$ui" install --frozen-lockfile
  pnpm --dir "$ui" run build
  WYRD_REQUIRE_SPA=1 cargo build --locked -p "$package" --bin "$bin_name" --profile "$profile" --features cloud

  rm -rf "$out"
  mkdir -p "$out"
  cp "$target/$profile_dir/$bin_name" "$out/wyrd-server"
  chmod 755 "$out/wyrd-server"

  "$out/wyrd-server" --version
  "$out/wyrd-server" check-spa
}

image() {
  local distro="${1:-}" tag="${2:-}"
  [[ -n $tag && -f docker/official/$distro/Dockerfile ]] || usage
  shift 2
  if [[ "$(uname -s)" != Linux ]]; then
    # The image copies this host's Linux binary.
    echo "an image builds on Linux" >&2
    exit 1
  fi
  local stage_dir context="$root"
  stage_dir="$(resolve_stage_dir)"
  # A subshell scopes bundle's cleanup trap to the bundle step.
  (bundle) >&2

  if [[ $stage_dir != "$root" ]]; then
    mkdir -p "$stage_dir/docker/official/extras"
    cp "$root/docker/official/extras/entrypoint.sh" "$stage_dir/docker/official/extras/entrypoint.sh"
    context="$stage_dir"
  fi

  local revision
  revision="$(git rev-parse HEAD)"
  [[ -z "$(git status --porcelain --untracked-files=no)" ]] || revision+="+dirty"
  # Only the image ID reaches stdout.
  docker build -q -f "$root/docker/official/$distro/Dockerfile" \
    --label "org.opencontainers.image.revision=$revision" -t "$tag" "$@" "$context"
}

case "${1:-}" in
  bundle) bundle ;;
  image) shift; image "$@" ;;
  *) usage ;;
esac
