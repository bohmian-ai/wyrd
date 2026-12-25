#!/usr/bin/env bash
# Regression test for scripts/run-family-tests.sh. The real workspace metadata
# decides each family's packages; `cargo nextest` is replaced by a stub that
# records each call's public origin, if set, and its arguments one per line, so
# no workspace crate is built or tested and a wrongly joined argument is
# visible. The storage case runs real nextest over a fixture crate.
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$root"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT INT TERM

mkdir "$work/bin"
cat >"$work/bin/cargo" <<'EOF'
#!/usr/bin/env bash
if [[ "$1" == nextest ]]; then
  printf '%s\n' ${WYRD_PUBLIC_URL:+"WYRD_PUBLIC_URL=$WYRD_PUBLIC_URL"} "$@" >>"$FAKE_CARGO_LOG"
else
  exec "$REAL_CARGO" "$@"
fi
EOF
chmod +x "$work/bin/cargo"
REAL_CARGO="$(command -v cargo)"
export REAL_CARGO FAKE_CARGO_LOG="$work/nextest.log"
unset WYRD_PUBLIC_URL
# On CI the runner deletes test binaries from target/. These cases must never
# touch the real one; the cleanup case below opts in with its own.
unset GITHUB_ACTIONS

failures=0

# run_family <family> <packages>: leaves the exit status in $status and the
# recorded nextest arguments, if any, in $args.
run_family() {
  rm -f "$FAKE_CARGO_LOG"
  status=0
  WYRD_TEST_PACKAGES="$2" PATH="$work/bin:$PATH" \
    bash scripts/run-family-tests.sh "$1" >"$work/out" 2>&1 || status=$?
  args=""
  if [[ -f "$FAKE_CARGO_LOG" ]]; then args="$(cat "$FAKE_CARGO_LOG")"; fi
}

# check <name> <condition status>
check() {
  if [[ "$2" -eq 0 ]]; then
    printf 'ok   %s\n' "$1"
  else
    printf 'FAIL %s: exit %d, nextest args: %s\n' "$1" "$status" "$args" >&2
    cat "$work/out" >&2
    failures=$((failures + 1))
  fi
}

# expect_args <name> <family> <packages> <nextest argument>...
expect_args() {
  local name="$1" family="$2" packages="$3" want result=0
  shift 3
  want="$(printf '%s\n' "$@")"
  run_family "$family" "$packages"
  [[ "$status" -eq 0 && "$args" == "$want" ]] || result=1
  check "$name" "$result"
}

run_family vala ''
result=0
[[ "$status" -eq 0 && "$args" == *$'\n-p\nbifrost-oracle\n'* && "$args" == *$'\n-p\nvala-sql\n'* &&
  "$args" == *$'\n--features\nbifrost-oracle/test-support' ]] || result=1
check 'full vala runs the Oracle integration target' "$result"

expect_args 'scoped vala with Oracle enables its target and adds no package' \
  vala 'wyrd-server bifrost-oracle' \
  nextest run --locked -p bifrost-oracle --features bifrost-oracle/test-support
expect_args 'scoped vala without Oracle stays unchanged' \
  vala 'vala-sql wyrd-server' nextest run --locked -p vala-sql

expect_args 'wyrd with wyrd-testing also runs the configured-origin case' \
  wyrd 'wyrd-testing' \
  nextest run --locked -p wyrd-testing \
  WYRD_PUBLIC_URL=https://console.example.test:8443 \
  nextest run --locked -p wyrd-testing --test server_transport --test-threads=1 \
  --run-ignored=only -E 'test(=pg_router_smoke::console_configured_origin)'

# Only CI reclaims the finished test binaries, after the family passes.
printf '#!/usr/bin/env bash\nprintf "1 /sbin/init\\n"\n' >"$work/bin/idle-ps"
chmod +x "$work/bin/idle-ps"
binary="$work/target/debug/deps/integration-0123456789abcdef"
mkdir -p "${binary%/*}"
install -m 755 /dev/null "$binary"
export CARGO_TARGET_DIR="$work/target" WYRD_RUST_DISK_PS_BIN="$work/bin/idle-ps"
run_family vala 'vala-sql'
result=0
[[ "$status" -eq 0 && -e "$binary" ]] || result=1
check 'a local family run keeps its test binaries' "$result"
export GITHUB_ACTIONS=true
run_family vala 'vala-sql'
result=0
[[ "$status" -eq 0 && ! -e "$binary" ]] || result=1
check 'a CI family run removes its test binaries' "$result"
unset GITHUB_ACTIONS CARGO_TARGET_DIR WYRD_RUST_DISK_PS_BIN

# A mixed change selects Oracle alongside another family's members.
for member in wyrd:wyrd-spec skald:wyrd-skald-runtime shared:wyrd-client; do
  family="${member%%:*}"
  package="${member#*:}"
  run_family "$family" ''
  result=0
  [[ "$status" -eq 0 && "$args" == *$'\n-p\n'"$package"* && "$args" != *bifrost-oracle* &&
    "$args" != *--features* ]] || result=1
  check "full $family never selects Oracle" "$result"
  expect_args "scoped $family ignores a selected Oracle" \
    "$family" "$package bifrost-oracle" nextest run --locked -p "$package"
done

# Real nextest runs a stand-in wyrd-storage whose emulator tests fail, as they do
# without their services, so the lane passes only by leaving them out.
fixture="$work/storage"
crate="$fixture/crates/wyrd/wyrd-storage"
mkdir -p "$crate/src" "$crate/tests"
printf '[workspace]\nmembers = ["crates/wyrd/wyrd-storage"]\nresolver = "2"\n' >"$fixture/Cargo.toml"
printf '[package]\nname = "wyrd-storage"\nversion = "0.0.0"\nedition = "2021"\n' >"$crate/Cargo.toml"
touch "$crate/src/lib.rs"
cat >"$crate/tests/integration.rs" <<'EOF'
mod handle_crud {
    #[test] fn local_handle_crud() {}
    #[test] fn azure_handle_crud() { panic!("needs Azurite") }
    #[test] fn gcs_handle_crud() { panic!("needs GCS") }
    #[test] fn s3_handle_crud() { panic!("needs RustFS") }
}
mod integration_azurite { #[test] fn round_trip() { panic!("needs Azurite") } }
mod integration_gcs { #[test] fn round_trip() { panic!("needs GCS") } }
mod integration_rustfs { #[test] fn round_trip() { panic!("needs RustFS") } }
mod pg_sweeper { #[test] fn sweeps() {} }
EOF
status=0
args='run by real nextest'
(cd "$fixture" && cargo generate-lockfile --offline &&
  WYRD_TEST_PACKAGES='' bash "$root/scripts/run-family-tests.sh" wyrd) >"$work/out" 2>&1 || status=$?
result=0
[[ "$status" -eq 0 ]] && grep -q 'handle_crud::local_handle_crud' "$work/out" &&
  grep -q 'pg_sweeper::sweeps' "$work/out" || result=1
check 'wyrd runs the ordinary storage tests and leaves the emulator tests out' "$result"

run_family vala 'wyrd-server'
result=0
[[ "$status" -ne 0 && -z "$args" ]] || result=1
check 'a selection with no vala package fails before nextest' "$result"

if ((failures > 0)); then
  printf '%d family runner case(s) failed\n' "$failures" >&2
  exit 1
fi
printf 'all family runner cases passed\n'
