#!/usr/bin/env bash
# Builds the Wyrd server bundle and the official images. Release CI, the
# startup lanes, kind, and `mise run docker:build` all build through here; tool
# versions come from mise.toml.
#
#   scripts/build.sh bundle
#       Builds this host's bundle into release/: the single wyrd-server binary
#       with the compiled Vite SPA embedded at build time (which also runs as
#       the Monty worker it spawns for Verifier code). Node is build tooling
#       only; no UI directory or Node runtime is packaged.
#       WYRD_PROFILE names the Cargo profile (default release; published
#       bundles use dist). A Linux bundle links this host's glibc and runs
#       on that glibc or newer: release builds the gnu bundles on Ubuntu
#       22.04 and the rocky bundle on Rocky Linux 9.
#
#   scripts/build.sh image <debian|rocky> <tag> [docker build args...]
#       On Linux: builds this host's bundle, then
#       docker/official/<distro>/Dockerfile from it, and prints the image ID.
#       The debian image runs a bundle from any host whose glibc is no newer
#       than Debian 13's; the rocky image needs a bundle built on Rocky 9.
set -Eeuo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$root"

usage() {
  echo "usage: $0 bundle | image <debian|rocky> <tag> [docker build args...]" >&2
  exit 2
}

bundle() {
  local profile="${WYRD_PROFILE:-release}" target="${CARGO_TARGET_DIR:-$root/target}"
  local profile_dir="$profile" out="$root/release" ui=crates/wyrd/wyrd-server/wyrd-ui
  [[ $profile == dev ]] && profile_dir=debug
  # wyrd-server's text outgrows aarch64's +/-128 MiB direct-call range, and GNU
  # ld fails with `relocation truncated to fit: R_AARCH64_CALL26` instead of
  # placing veneers; lld inserts range-extension thunks.
  if [[ "$(uname -s)-$(uname -m)" == Linux-aarch64 ]]; then
    export RUSTFLAGS="${RUSTFLAGS:+$RUSTFLAGS }-C link-arg=-fuse-ld=lld"
  fi

  pnpm --dir "$ui" install --frozen-lockfile
  pnpm --dir "$ui" run build
  WYRD_REQUIRE_SPA=1 cargo build --locked -p wyrd-server --profile "$profile" --features cloud

  rm -rf "$out"
  mkdir -p "$out"
  cp "$target/$profile_dir/wyrd-server" "$out/wyrd-server"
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
  # A subshell scopes bundle's cleanup trap to the bundle step.
  (bundle) >&2

  local revision
  revision="$(git rev-parse HEAD)"
  [[ -z "$(git status --porcelain --untracked-files=no)" ]] || revision+="+dirty"
  # Only the image ID reaches stdout.
  docker build -q -f "docker/official/$distro/Dockerfile" \
    --label "org.opencontainers.image.revision=$revision" -t "$tag" "$@" .
}

case "${1:-}" in
  bundle) bundle ;;
  image) shift; image "$@" ;;
  *) usage ;;
esac
