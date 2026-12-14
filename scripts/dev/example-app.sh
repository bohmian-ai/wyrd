#!/usr/bin/env bash
# Prepare and run the local wyrd-example-py application for `dev:full`.
#
#   example-app.sh prepare   clone or fast-forward the example checkout + this checkout's production wheel
#   example-app.sh setup     gateway deployment to MockServer, Cards, capture policy, the Cards board's fixtures,
#                            the reusable code-review Verifier and the local Experiment sweep when present
#   example-app.sh github ENV CREDENTIALS  the local GitHub App (target/debug/dev-github): the local HEAD
#                            as pull request #1 into its parent, the server's settings written to ENV
#   example-app.sh register [--review N]  wait for the GitHub connection to cover the demo repository, then
#                            declare its Repository bound to that Verifier (scripts/dev/review_repository.py);
#                            --review N then reviews pull request N and prints its links
#   example-app.sh serve     the API on 127.0.0.1:${WYRD_EXAMPLE_PORT:-8000}
#   example-app.sh batch ARGS   one bounded workload batch (scripts/batch.py)
#   example-app.sh test ARGS    the app's pytest suite with the testing-enabled wheel,
#                               in an environment kept apart from the development one
#
# The app is the wyrd-example-py checkout beside Wyrd, or beside the main checkout for linked worktrees.
# Only `prepare`, the start of dev:full, touches its Git state: it clones main when the checkout is absent
# and fast-forwards a clean main. Any other checkout is used as-is. Keep both SDK builds and environments
# outside it.
set -Eeuo pipefail

root=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)
readonly port=${WYRD_EXAMPLE_PORT:-8000}
readonly repo=https://github.com/bohmian-ai/wyrd-example-py.git
app=$root/../wyrd-example-py
if [[ ! -d $app ]]; then
  # Linked worktrees can live far from the main checkout and its siblings.
  common=$(git -C "$root" rev-parse --path-format=absolute --git-common-dir)
  app="$(dirname "$(dirname "$common")")/wyrd-example-py"
fi
cloned=
if [[ ${1:-} == prepare && ! -e $app ]]; then
  # A full clone keeps main's parent, which the local GitHub App serves as pull request #1's base.
  git clone --quiet --branch main "$repo" "$app" || { echo "could not clone $repo into $app" >&2; exit 1; }
  cloned=1
fi
if [[ ! -d $app ]]; then
  echo "Missing wyrd-example-py at $app. mise run dev:full clones it there from $repo." >&2
  exit 1
fi
app=$(cd "$app" && pwd -P)
# A plain folder would make git -C act on whatever repository contains it. A .git file (worktree) is fine.
if [[ $(git -C "$app" rev-parse --show-toplevel 2>/dev/null) != "$app" ]]; then
  echo "$app is not the root of a Git checkout. Move it aside so mise run dev:full can clone $repo there." >&2
  exit 1
fi
if [[ ${1:-} == prepare && -z $cloned ]]; then
  if [[ $(git -C "$app" symbolic-ref --quiet --short HEAD) == main &&
    -z $(git -C "$app" status --porcelain --untracked-files=normal) ]]; then
    git -C "$app" pull --quiet --ff-only origin main || {
      echo "could not fast-forward main in $app from origin. Reconcile it there, or switch off main to run it as-is." >&2
      exit 1
    }
  else
    echo "wyrd-example-py: $app is not clean main; using it as-is without fetching or switching."
  fi
fi
if [[ ! -f $app/pyproject.toml || ! -f $app/scripts/deploy.py || ! -f $app/scripts/batch.py ]]; then
  echo "$app is not a wyrd-example-py checkout: pyproject.toml, scripts/deploy.py or scripts/batch.py is missing." >&2
  exit 1
fi
venv="$root/target/dev/wyrd-example-py-venv"

wheel() (
  local feature="" group=""
  if [[ $1 == test ]]; then
    feature=--features=testing
    group=--group=dev
  fi
  mkdir -p "$root/target/dev"
  wheels=$(mktemp -d "$root/target/dev/wheel.XXXXXXXX")
  trap 'rm -rf "$wheels"' EXIT
  (cd "$root/sdks/wyrd-sdk-python" && uv run --quiet maturin build --quiet ${feature:+"$feature"} --out "$wheels")
  local files=("$wheels"/*.whl)
  built=${files[0]}
  cd "$app"
  if [[ ! -x $venv/bin/python ]]; then
    uv venv --quiet "$venv"
  fi
  # Keep locked versions for existing dependencies, resolve local additions and use this SDK build.
  uv export --frozen --no-emit-project --no-emit-package wyrd-ai --no-hashes | \
    uv pip install --quiet --python "$venv/bin/python" --no-sources-package wyrd-ai \
      --reinstall-package wyrd-ai -c - -r pyproject.toml ${group:+"$group"} "$built"
  installed=$("$venv/bin/python" -c 'import wyrd._wyrd as m; print(m.__file__)')
  if [[ $(unzip -p "$built" "wyrd/$(basename "$installed")" | shasum -a 256 | cut -d' ' -f1) != $(shasum -a 256 "$installed" | cut -d' ' -f1) ]]; then
    echo "the app imports $installed, not the native module of $built" >&2
    exit 1
  fi
  if [[ $1 == prepare ]] && "$venv/bin/python" -c 'import wyrd.testing' 2>/dev/null; then
    echo "the app imports a testing-enabled Wyrd SDK" >&2
    exit 1
  fi
  printf 'wyrd-example-py %s, wheel %s (sha256 %s)\n' "$app" \
    "$(basename "$built")" "$(shasum -a 256 "$built" | cut -c1-12)"
)

# Point the tenant's `openai` deployment at MockServer with a placeholder key,
# then declare the Cards and the capture policy as the app's deploy script does.
setup() {
  cd "$app"
  OPENAI_API_KEY=sk-mockserver "$venv/bin/wyrd" gateway deployment put --file - <<'JSON'
{"credentials": [{"name": "openai-key", "provider": "openai", "source": {"local_env": "OPENAI_API_KEY"}}],
 "deployments": [{"name": "openai", "adapter": "openai", "auth": {"bearer": {"credential": "openai-key"}}}]}
JSON
  "$venv/bin/python" -m scripts.deploy
  # The pull request reviewer `register` binds once GitHub is connected.
  "$venv/bin/wyrd" declare review/code-review.yaml >/dev/null
  # The Cards board's representative registry: a Model with a file, two
  # versions of one Prompt, the Agent using the newer one, and a Service
  # bound to multi-step Verifiers.
  local card
  for card in declare_and_pull/support-model.yaml ui_cards/support-reply-1.0.0.yaml \
    ui_cards/support-reply-1.1.0.yaml ui_cards/reply-agent.yaml \
    verifier_building_blocks/policy-desk.yaml; do
    "$venv/bin/wyrd" declare "$root/fixtures/cards/$card" >/dev/null
  done
  if [[ -f scripts/experiments.py ]]; then
    "$venv/bin/python" -m scripts.experiments
  else
    echo "Skipping Experiment sweep: $app/scripts/experiments.py is absent."
  fi
}

case ${1:-} in
  prepare) wheel prepare ;;
  test)
    shift
    venv="$root/target/dev/wyrd-example-py-test-venv"
    wheel test
    cd "$app"
    exec "$venv/bin/python" -m pytest "$@" ;;
  setup) setup ;;
  github)
    head=$(git -C "$app" rev-parse --verify HEAD)
    base=$(git -C "$app" rev-parse --verify "$head^") || {
      echo "Mock GitHub needs the parent of HEAD in $app. Fetch at least two commits." >&2
      exit 1
    }
    exec "${CARGO_TARGET_DIR:-$root/target}/debug/dev-github" "$app" "$base" "$head" "$2" "$3" ;;
  register)
    cd "$app"
    shift
    exec "$venv/bin/python" "$root/scripts/dev/review_repository.py" "$@" ;;
  serve)
    cd "$app"
    # Export metrics every 5 s instead of every 60 s so a short batch sees them.
    exec env OTEL_METRIC_EXPORT_INTERVAL="${OTEL_METRIC_EXPORT_INTERVAL:-5000}" \
      "$venv/bin/uvicorn" src.app:app --host 127.0.0.1 --port "$port" ;;
  batch)
    shift
    cd "$app"
    exec "$venv/bin/python" -m scripts.batch --base-url "http://127.0.0.1:$port" "$@" ;;
  *) echo "usage: $0 prepare|setup|github ENV CREDENTIALS|register [--review N]|serve|batch [--requests N --concurrency N]|test [PYTEST ARGS]" >&2; exit 2 ;;
esac
