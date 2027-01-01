#!/usr/bin/env bash
# Run one L1 benchmark category through its `benchmark:l1:<category>` task.
#
# `--list-cases` lists the category's exact case selectors and their routine,
# soak or targeted status from the driver's registry file, building nothing
# and starting no case. Anything else is checked against the category's flags
# and that registry first, so a bad command line fails before any build. It
# then prepares the release server and driver and, once each, only what the
# selected cases need of the engine process, the Python SDK module and the
# TypeScript one, before any case clock starts, and runs the sweep: the
# routine cases, or exactly `--cases a,b` in that order, each with its own
# fresh PostgreSQL, server, storage and clients. `--soak` runs Gateway and
# Verification on their full clock, and a Verification sweep without
# `--cases` adds its soak cases.
# `--release` prepares and measures the non-LTO `bench:build:release`
# binaries instead of the default `dist` ones, for a fast local rebuild; the
# record's `build.profile` names the one measured.
set -Eeuo pipefail

if [[ $# -lt 1 ]]; then
  echo "usage: $0 <verification|gateway|bifrost-writes|bifrost-reads> [--list-cases | --cases a,b] [--soak] [--profile [cpu|heap|both]] [--pace <requests/s>] [--tenants <n>] [--allow-dirty] [--release]" >&2
  exit 64
fi
readonly category=$1
shift
readonly repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
readonly registry=crates/wyrd/wyrd-capacity/src/bin/capacity/cases.tsv
cd "$repo_root"

# Refuses the command line with `$1`, before anything is built.
refuse() {
  echo "capacity l1${2:+ $2}: $1" >&2
  exit 2
}

case $category in
  verification | gateway | bifrost-writes | bifrost-reads) ;;
  *) refuse "'$category' is not a category: verification, gateway, bifrost-writes or bifrost-reads" ;;
esac

for argument in "$@"; do
  if [[ $argument == --list-cases ]]; then
    if [[ $# -ne 1 ]]; then
      refuse "--list-cases runs nothing and takes no other flag" "$category"
    fi
    # The driver's `Category::list` format, from the registry it compiles in:
    # an id that recurs within the category is qualified by its family.
    exec awk -F '\t' -v category="$category" '
      /^#/ || $1 != category { next }
      { family[++n] = $2; id[n] = $3; status[n] = $4; seen[$3]++ }
      { count[$4]++ }
      END {
        printf "%s L1 cases (%d routine, %d soak, %d targeted)\n", category, count["routine"], count["soak"], count["targeted"]
        for (i = 1; i <= n; i++) {
          selector = seen[id[i]] > 1 ? family[i] "/" id[i] : id[i]
          printf "%s\t%s\t%s\n", selector, family[i], status[i]
        }
      }
    ' "$registry"
  fi
done

profile=dist
build=bench:build
arguments=()
selected=""
given=" "
while [[ $# -gt 0 ]]; do
  flag=$1
  shift
  if [[ $given == *" $flag "* ]]; then
    refuse "$flag is given more than once" "$category"
  fi
  given+="$flag "
  case $category:$flag in
    *:--release)
      profile=release
      build=bench:build:release
      continue
      ;;
    *:--allow-dirty | gateway:--soak | verification:--soak) arguments+=("$flag") ;;
    *:--soak) refuse "--soak is not a $category flag: its sweep always runs the full clock" "$category" ;;
    *:--profile)
      arguments+=("$flag")
      case ${1:-} in
        cpu | heap | both)
          arguments+=("$1")
          shift
          ;;
      esac
      ;;
    *:--cases | gateway:--pace | bifrost-writes:--tenants)
      if [[ -z ${1:-} || $1 == --* ]]; then
        refuse "$flag needs a value" "$category"
      fi
      if [[ $flag == --cases ]]; then
        # Each selector names exactly one case, once, as `Category::case`
        # resolves it: `family/id`, or an id no other family shares.
        problem=$(awk -F '\t' -v category="$category" -v list="$1" '
          /^#/ || $1 != category { next }
          { full[$2 "/" $3] = 1; families[$3]++; family[$3] = $2 }
          END {
            n = split(list, selectors, ",")
            for (i = 1; i <= n; i++) {
              selector = selectors[i]
              gsub(/^[ \t]+|[ \t]+$/, "", selector)
              if (selector in full) name = selector
              else if (families[selector] == 1) name = family[selector] "/" selector
              else {
                why = families[selector] > 1 ? "is ambiguous" : "is not a " category " case"
                printf "`%s` %s; run with --list-cases", selector, why
                exit
              }
              if (chosen[name]++) { printf "`%s` is selected more than once", selector; exit }
            }
          }
        ' "$registry")
        if [[ -n $problem ]]; then
          refuse "$problem" "$category"
        fi
        selected=$1
      fi
      arguments+=("$flag" "$1")
      shift
      ;;
    *) refuse "unknown argument \`$flag\`" "$category" ;;
  esac
done
mise run "$build"
if [[ $category == verification ]]; then
  if [[ -z $selected ]]; then
    selected=$(awk -F '\t' -v soak="$([[ $given == *" --soak "* ]] && echo soak)" '
      $1 == "verification" && ($4 == "routine" || $4 == soak) { print $3 }
    ' "$registry")
  fi
  # A case id names its engine or SDK; every other case's client is Rust.
  [[ $selected != *engine-* ]] || mise run "${build/build/build:engine}"
  [[ $selected != *-python-* ]] || mise run bench:build:sdks:python
  [[ $selected != *-typescript-* ]] || mise run bench:build:sdks:typescript
fi
exec "target/profiling/$profile/capacity" l1 "$category" ${arguments[@]+"${arguments[@]}"}
