#!/usr/bin/env bash
# Exercise how `example-app.sh prepare` picks, clones and updates the sibling wyrd-example-py, against a
# throwaway Wyrd checkout and a local upstream. It never reaches the network or a real example checkout.
set -Eeuo pipefail

src="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/example-app.sh"
tmp="$(mktemp -d "${TMPDIR:-/tmp}/wyrd-example-app.XXXXXX")"
trap 'rm -rf "$tmp"' EXIT
readonly upstream="$tmp/upstream.git" seed="$tmp/seed" wyrd="$tmp/wyrd" app="$tmp/wyrd-example-py"

# Ignore the developer's Git configuration and serve the upstream URL from the local repository.
export GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_COUNT=4
export GIT_CONFIG_KEY_0=user.name GIT_CONFIG_VALUE_0=test
export GIT_CONFIG_KEY_1=user.email GIT_CONFIG_VALUE_1=test@example.invalid
export GIT_CONFIG_KEY_2=init.defaultBranch GIT_CONFIG_VALUE_2=main
export GIT_CONFIG_KEY_3="url.file://$upstream.insteadOf" GIT_CONFIG_VALUE_3=https://github.com/bohmian-ai/wyrd-example-py.git
# The wheel build is out of scope: exit 97 shows prepare got past the checkout.
mkdir -p "$tmp/bin"
printf '#!/bin/sh\nexit 97\n' >"$tmp/bin/uv" && chmod +x "$tmp/bin/uv"

fail() { echo "FAIL: $*" >&2; cat "$tmp/out" >&2; exit 1; }
head_of() { git -C "$1" rev-parse "${2:-HEAD}"; }
publish() { git -C "$seed" commit --quiet --allow-empty -m "$1" && git -C "$seed" push --quiet "$upstream" main; }
# prepare DIR STATUS [TEXT]: run prepare from the Wyrd checkout DIR, expecting STATUS and output TEXT.
prepare() {
  local status=0
  PATH="$tmp/bin:$PATH" bash "$1/scripts/dev/example-app.sh" prepare >"$tmp/out" 2>&1 || status=$?
  [[ $status == "$2" ]] || fail "prepare exited $status, expected $2"
  [[ -z ${3:-} ]] || grep -qF -- "$3" "$tmp/out" || fail "output lacks '$3'"
}

git init --quiet "$seed"
mkdir -p "$seed/scripts"
touch "$seed/pyproject.toml" "$seed/scripts/deploy.py" "$seed/scripts/batch.py"
git -C "$seed" add -A && git -C "$seed" commit --quiet -m base
git init --quiet --bare "$upstream"
publish head

git init --quiet "$wyrd"
mkdir -p "$wyrd/scripts/dev" "$wyrd/sdks/wyrd-sdk-python"
touch "$wyrd/sdks/wyrd-sdk-python/.keep"
cp "$src" "$wyrd/scripts/dev/example-app.sh"
git -C "$wyrd" add -A && git -C "$wyrd" commit --quiet -m wyrd
git -C "$wyrd" worktree add --quiet "$tmp/worktrees/wyrd"

# Absent: a linked worktree clones main beside the main checkout, with the parent pull request #1 needs.
prepare "$tmp/worktrees/wyrd" 97
[[ ! -e $tmp/worktrees/wyrd-example-py ]] || fail "cloned beside the linked worktree"
[[ $(head_of "$app") == $(head_of "$upstream" main) ]] || fail "clone is not upstream main"
head_of "$app" HEAD^ >/dev/null || fail "clone lacks main's parent"

# Clean main fast-forwards.
publish second
prepare "$wyrd" 97
[[ $(head_of "$app") == $(head_of "$upstream" main) ]] || fail "clean main did not fast-forward"

# Dirty main (an untracked file) and a detached HEAD run as-is without fetching.
publish third
fetched=$(head_of "$app" origin/main)
touch "$app/scratch.py"
prepare "$wyrd" 97 "using it as-is"
[[ $(head_of "$app" origin/main) == "$fetched" && -e $app/scratch.py ]] || fail "dirty main was fetched or changed"
rm "$app/scratch.py"
git -C "$app" checkout --quiet --detach HEAD^
detached=$(head_of "$app")
prepare "$wyrd" 97 "using it as-is"
[[ $(head_of "$app") == "$detached" && $(head_of "$app" origin/main) == "$fetched" ]] || fail "detached HEAD moved"

# Clean main that has diverged from upstream fails instead of running a stale commit.
git -C "$app" checkout --quiet main
git -C "$app" commit --quiet --allow-empty -m local
prepare "$wyrd" 1 "could not fast-forward main"

# A worktree (.git file) on another branch runs as-is.
rm -rf "$app"
git clone --quiet "$upstream" "$tmp/example"
git -C "$tmp/example" worktree add --quiet -b feature "$app"
prepare "$wyrd" 97 "using it as-is"
[[ $(git -C "$app" branch --show-current) == feature ]] || fail "feature branch was switched"

# A plain folder inside another repository is refused, not treated as that repository.
git -C "$tmp/example" worktree remove --force "$app"
git init --quiet "$tmp"
mkdir -p "$app/scripts"
touch "$app/pyproject.toml" "$app/scripts/deploy.py" "$app/scripts/batch.py"
prepare "$wyrd" 1 "is not the root of a Git checkout"

echo "example-app checkout handling: ok"
