#!/usr/bin/env bash
# End-to-end same-path two-build SPA embedding, staleness refusal, and HTTP
# serving proof executed inside a disposable detached git worktree.
# Shares the caller's CARGO_TARGET_DIR (zero duplicate target/ tree) and never
# mutates any file, directory, or mtime in the invoking checkout.
set -Eeuo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
shared_target="${CARGO_TARGET_DIR:-$root/target}"
tmp="$(mktemp -d)"
worktree="$tmp/repo"
dist_dir="$tmp/dist-spa"
cleanup() {
  git -C "$root" worktree remove --force "$worktree" >/dev/null 2>&1 || true
  rm -rf "$tmp"
}
trap cleanup EXIT

echo "==> Creating disposable detached worktree at HEAD ($worktree)"
git -C "$root" worktree add --detach "$worktree" HEAD >/dev/null

ui_dir="$worktree/crates/wyrd/wyrd-server/wyrd-ui"
echo "==> Preparing node_modules inside disposable worktree (offline-preferred)"
pnpm --dir "$ui_dir" install --frozen-lockfile --prefer-offline >/dev/null

cat >"$tmp/vite.rebuild.config.mts" <<EOF
import base from "$ui_dir/vite.config.ts";
const tag = process.env.WYRD_TEST_REBUILD_TAG ?? 'v1';
const outDir = process.env.WYRD_TEST_REBUILD_OUT;
export default {
  ...base,
  plugins: [
    ...(base.plugins ?? []),
    {
      name: 'wyrd-test-rebuild-tag',
      transform(code, id) {
        if (id.endsWith('/spa/main.tsx')) {
          return {
            code: \`\${code}\\nglobalThis.__WYRD_REBUILD_TAG__ = \${JSON.stringify(tag)};\`,
            map: null,
          };
        }
        return null;
      },
    },
  ],
  build: { ...(base.build ?? {}), outDir, emptyOutDir: true },
};
EOF

build_variant() {
  local tag="$1"
  WYRD_TEST_REBUILD_TAG="$tag" WYRD_TEST_REBUILD_OUT="$dist_dir" \
    pnpm --dir "$ui_dir" exec vite build --config "$tmp/vite.rebuild.config.mts"
}

export CARGO_TARGET_DIR="$shared_target"

echo "==> Building SPA version A into $dist_dir"
build_variant "rebuild-v1"

echo "==> Embedding and serving version A from disposable worktree"
(
  cd "$worktree"
  WYRD_REQUIRE_SPA=1 \
    WYRD_SPA_DIST_DIR="$dist_dir" \
    WYRD_EXPECT_SPA_DIST_DIR="$dist_dir" \
    WYRD_WRITE_SPA_PROBE="$tmp/probe-v1.json" \
    cargo nextest run --locked -p wyrd-server --lib \
    -E 'test(=http::spa::tests::embedded_spa_serves_expected_dist_bytes_and_etag)'
)

echo "==> Mutating a reachable nested projection via gen_ts_types and proving stale refusal"
contracts_file="$ui_dir/spa/generated/contracts.ts"
cp "$contracts_file" "$tmp/contracts.orig.ts"
python3 - "$worktree" "$contracts_file" "$dist_dir/index.html" <<'PY'
import json, os, subprocess, sys
from pathlib import Path

worktree, contracts_path, idx_path = Path(sys.argv[1]), Path(sys.argv[2]), Path(sys.argv[3])
sys.path.insert(0, str(worktree))
from scripts import gen_ts_types

proc = subprocess.run(
    ["cargo", "run", "--locked", "-p", "wyrd-spec", "--example", "gen_schemas", "--features", "server", "--", "contracts"],
    cwd=worktree, check=True, capture_output=True, text=True,
)
bundle = json.loads(proc.stdout)
bundle["$defs"]["BrowserSessionView"]["properties"]["__verify_nested_probe"] = {"type": "string"}
spa_text, _ = gen_ts_types.render_spa(bundle)
assert "readonly __verify_nested_probe?: string;" in spa_text
assert gen_ts_types.write_if_changed(contracts_path, spa_text) is True
future = os.stat(idx_path).st_mtime + 2
os.utime(contracts_path, (future, future))
PY
if (
  cd "$worktree"
  WYRD_REQUIRE_SPA=1 WYRD_SPA_DIST_DIR="$dist_dir" \
    cargo check --locked -p wyrd-server --lib
) >"$tmp/stale.log" 2>&1; then
  echo "error: expected stale dist-spa build to fail after contracts.ts regeneration" >&2
  cat "$tmp/stale.log" >&2
  exit 1
fi
grep -q "stale local SPA build" "$tmp/stale.log" || {
  echo "error: stale failure did not report stale local SPA build" >&2
  cat "$tmp/stale.log" >&2
  exit 1
}

echo "==> Rebuilding SPA version B into the SAME path $dist_dir and verifying idempotent regeneration preserves freshness"
cp "$tmp/contracts.orig.ts" "$contracts_file"
build_variant "rebuild-v2"
mtime_before="$(stat -c %Y.%N "$contracts_file")"
(
  cd "$worktree"
  cargo run --locked -p wyrd-spec --example gen_schemas --features server -- contracts \
    | python3 scripts/gen_ts_types.py >/dev/null
)
mtime_after="$(stat -c %Y.%N "$contracts_file")"
if [[ "$mtime_before" != "$mtime_after" ]]; then
  echo "error: unchanged regeneration altered contracts.ts mtime ($mtime_before != $mtime_after)" >&2
  exit 1
fi

read -r prev_entry prev_etag < <(python3 -c '
import json, sys
p = json.load(open(sys.argv[1]))
print(p["entry_js"], p["asset_etag"])
' "$tmp/probe-v1.json")

echo "==> Embedding and serving version B from disposable worktree (old ETag must return 200)"
(
  cd "$worktree"
  WYRD_REQUIRE_SPA=1 \
    WYRD_SPA_DIST_DIR="$dist_dir" \
    WYRD_EXPECT_SPA_DIST_DIR="$dist_dir" \
    WYRD_EXPECT_PREV_ASSET_ETAG="$prev_etag" \
    WYRD_WRITE_SPA_PROBE="$tmp/probe-v2.json" \
    cargo nextest run --locked -p wyrd-server --lib \
    -E 'test(=http::spa::tests::embedded_spa_serves_expected_dist_bytes_and_etag)'
)

python3 -c '
import json, sys
a = json.load(open(sys.argv[1]))
b = json.load(open(sys.argv[2]))
assert a["entry_js"] != b["entry_js"], (a, b)
assert a["asset_etag"] != b["asset_etag"], (a, b)
assert a["index_etag"] != b["index_etag"], (a, b)
print("VERIFIED ISOLATED SAME-PATH SPA REBUILD:", a["entry_js"], a["asset_etag"], "->", b["entry_js"], b["asset_etag"])
' "$tmp/probe-v1.json" "$tmp/probe-v2.json"
