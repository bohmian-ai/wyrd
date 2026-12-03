#!/usr/bin/env bash
# Prepare and run the canonical wyrd-example-py application for `dev:full`.
#
#   example-app.sh prepare   pinned checkout + this checkout's production wheel
#   example-app.sh setup     gateway deployment to MockServer, Cards, capture policy, the Cards board's fixtures,
#                            the reusable code-review Verifier
#   example-app.sh github ENV CREDENTIALS  the local GitHub App (target/debug/dev-github): the pinned commit
#                            as pull request #1 into its parent, the server's settings written to ENV
#   example-app.sh register [--review N]  wait for the GitHub connection to cover the demo repository, then
#                            declare its Repository bound to that Verifier (scripts/dev/review_repository.py);
#                            --review N then reviews pull request N and prints its links
#   example-app.sh serve     the API on 127.0.0.1:${WYRD_EXAMPLE_PORT:-8000}
#   example-app.sh batch ARGS   one bounded workload batch (scripts/batch.py)
#   example-app.sh test ARGS    the app's pytest suite with the testing-enabled wheel,
#                               in an environment kept apart from the development one
#
# The checkout at target/dev/wyrd-example-py is the pinned upstream commit.
# A checkout holding uncommitted changes is refused, never overwritten. The wheel is built from this repository
# without the testing feature, is the only file in the app's vendor index, and
# the installed native module must match its digest.
set -Eeuo pipefail

readonly root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
readonly repo=https://github.com/bohmian-ai/wyrd-example-py
readonly base=a0763ff0f24571a9adfea277e86988ecd225ea41
readonly app="$root/target/dev/wyrd-example-py"
readonly port=${WYRD_EXAMPLE_PORT:-8000}

# The tree id of the checkout's current files, honoring its .gitignore.
worktree_tree() {
  local index
  index=$(mktemp -u)
  GIT_INDEX_FILE=$index git -C "$app" add -A
  GIT_INDEX_FILE=$index git -C "$app" write-tree
  rm -f "$index"
}

checkout() {
  if [[ ! -d $app/.git ]]; then
    git clone --quiet "$repo" "$app"
  fi
  git -C "$app" cat-file -e "$base^{commit}" 2>/dev/null || git -C "$app" fetch --quiet origin "$base"
  local current
  current=$(worktree_tree)
  # Files identical to the pin (such as an old base-plus-patch checkout) only move HEAD.
  if [[ $current == "$(git -C "$app" rev-parse "$base^{tree}")" ]]; then
    git -C "$app" -c advice.detachedHead=false checkout --quiet --force "$base"
    return
  fi
  if [[ $current != "$(git -C "$app" rev-parse HEAD^{tree})" ]]; then
    echo "$app has uncommitted changes; move them aside and rerun" >&2
    exit 1
  fi
  git -C "$app" -c advice.detachedHead=false checkout --quiet "$base"
}

wheel() {
  rm -rf "$app/vendor"
  mkdir -p "$app/vendor"
  (cd "$root/sdks/wyrd-sdk-python" && uv run --quiet maturin build --quiet --out "$app/vendor")
  local built
  built=$(ls "$app"/vendor/*.whl)
  # The lock names the upstream author's vendor path and wheel, so everything
  # else installs frozen and this wheel is installed by its own path.
  (cd "$app" && uv sync --quiet --frozen --no-install-package wyrd-ai \
    && uv pip install --quiet --no-deps --reinstall "$built")
  local installed
  installed=$(cd "$app" && uv run --no-sync python -c 'import wyrd._wyrd as m; print(m.__file__)')
  if [[ $(unzip -p "$built" "wyrd/$(basename "$installed")" | shasum -a 256 | cut -d' ' -f1) != $(shasum -a 256 "$installed" | cut -d' ' -f1) ]]; then
    echo "the app imports $installed, not the native module of $built" >&2
    exit 1
  fi
  if (cd "$app" && uv run --no-sync python -c 'import wyrd.testing' 2>/dev/null); then
    echo "the app imports a testing-enabled Wyrd SDK" >&2
    exit 1
  fi
  printf 'wyrd-example-py %s, source tree %s, wheel %s (sha256 %s)\n' \
    "$base" "$(worktree_tree)" \
    "$(basename "$built")" "$(shasum -a 256 "$built" | cut -c1-12)"
}

# Point the tenant's `openai` deployment at MockServer with a placeholder key,
# then declare the Cards and the capture policy as the app's deploy script does.
setup() {
  cd "$app"
  OPENAI_API_KEY=sk-mockserver uv run --no-sync wyrd gateway deployment put --file - <<'JSON'
{"credentials": [{"name": "openai-key", "provider": "openai", "source": {"local_env": "OPENAI_API_KEY"}}],
 "deployments": [{"name": "openai", "adapter": "openai", "auth": {"bearer": {"credential": "openai-key"}}}]}
JSON
  uv run --no-sync python -m scripts.deploy
  # The pull request reviewer `register` binds once GitHub is connected.
  uv run --no-sync wyrd declare review/code-review.yaml >/dev/null
  # The Cards board's representative registry: a Model with a file, two
  # versions of one Prompt, the Agent using the newer one, and a Service
  # bound to multi-step Verifiers.
  local card
  for card in declare_and_pull/support-model.yaml ui_cards/support-reply-1.0.0.yaml \
    ui_cards/support-reply-1.1.0.yaml ui_cards/reply-agent.yaml \
    verifier_building_blocks/policy-desk.yaml; do
    uv run --no-sync wyrd declare "$root/fixtures/cards/$card" >/dev/null
  done
}

# The app's tests start a WyrdTestServer, which only the testing wheel has.
# It lives outside the checkout and never replaces the production install.
test_env() {
  local wheels=$root/target/dev/testing-wheel
  rm -rf "$wheels"
  (cd "$root/sdks/wyrd-sdk-python" && uv run --quiet maturin build --quiet --features testing --out "$wheels")
  export UV_PROJECT_ENVIRONMENT=$root/target/dev/wyrd-example-py-test-venv
  (cd "$app" && uv sync --quiet --frozen --no-install-package wyrd-ai \
    && uv pip install --quiet --no-deps --reinstall --python "$UV_PROJECT_ENVIRONMENT/bin/python" "$wheels"/*.whl)
}

case ${1:-} in
  prepare) checkout && wheel ;;
  test)
    shift
    checkout
    test_env
    cd "$app"
    exec uv run --no-sync python -m pytest "$@" ;;
  setup) setup ;;
  github)
    exec "${CARGO_TARGET_DIR:-$root/target}/debug/dev-github" "$app" "$(git -C "$app" rev-parse "$base^")" "$base" "$2" "$3" ;;
  register)
    cd "$app"
    shift
    exec uv run --no-sync python "$root/scripts/dev/review_repository.py" "$@" ;;
  serve)
    cd "$app"
    # Export metrics every 5 s instead of every 60 s so a short batch sees them.
    exec env OTEL_METRIC_EXPORT_INTERVAL=${OTEL_METRIC_EXPORT_INTERVAL:-5000} \
      uv run --no-sync uvicorn src.app:app --host 127.0.0.1 --port "$port" ;;
  batch)
    shift
    cd "$app"
    exec uv run --no-sync python -m scripts.batch --base-url "http://127.0.0.1:$port" "$@" ;;
  *) echo "usage: $0 prepare|setup|github ENV CREDENTIALS|register [--review N]|serve|batch [--requests N --concurrency N]|test [PYTEST ARGS]" >&2; exit 2 ;;
esac
