#!/usr/bin/env bash
# Builds the Wyrd server bundle and the official images. Release CI, the
# startup lanes, kind, and `mise run docker:build` all build through here; tool
# versions come from mise.toml.
#
#   scripts/build.sh bundle
#       Builds this host's bundle into release/: the wyrd-server binary,
#       which also runs as the Monty worker it spawns for Verifier code, and
#       the production UI in release/ui (the React Router BFF build, its
#       package.json, and production node_modules, including the packed
#       wyrd-ai SDK and this host's native addon). No Node executable is
#       bundled: native installs use the system Node, images their own.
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
  pnpm --dir "$ui" run build:spa
  WYRD_REQUIRE_SPA=1 cargo build --locked -p wyrd-server --profile "$profile" --features cloud
  WYRD_PROFILE="$profile" mise run ts:build
  pnpm --dir "$ui" build

  rm -rf "$out"
  mkdir -p "$out/ui"
  cp "$target/$profile_dir/wyrd-server" "$out/"
  cp -R "$ui/build" "$ui/package.json" "$ui/pnpm-lock.yaml" "$out/ui/"
  # The server build leaves `dependencies` external; install only those.
  pnpm --dir "$out/ui" install --prod --frozen-lockfile --ignore-scripts
  # The workspace links wyrd-ai from source; ship its packed form and this
  # host's addon, which the SDK loads from beside its own entry point.
  local pack sdk=sdks/wyrd-sdk-ts/wyrd
  pack="$(mktemp -d)"
  trap 'rm -rf "$pack"' RETURN
  (cd "$sdk" && npm pack --silent --pack-destination "$pack") >/dev/null
  (cd "$out/ui" && npm pkg delete devDependencies)
  pnpm --dir "$out/ui" add --prod --ignore-scripts --no-optional "$pack"/wyrd-ai-*.tgz
  cp "$sdk"/wyrd.*.node "$(cd "$out/ui/node_modules/wyrd-ai" && pwd -P)/"
  rm -f "$out/ui/pnpm-lock.yaml" "$out/ui/pnpm-workspace.yaml"

  "$out/wyrd-server" --version
  # The BFF's server code and every runtime dependency load without a listener.
  (cd "$out/ui" && node --input-type=module -e 'await import("./build/server/index.js"); await import("@react-router/node"); await import("wyrd-ai")')
}

image() {
  local distro="${1:-}" tag="${2:-}"
  [[ -n $tag && -f docker/official/$distro/Dockerfile ]] || usage
  shift 2
  if [[ "$(uname -s)" != Linux ]]; then
    # The image copies this host's Linux binary and node_modules.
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
