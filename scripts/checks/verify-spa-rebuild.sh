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
import base from "$ui_dir/vite.spa.config.ts";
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

echo "==> Mutating watched SPA source inside disposable worktree and proving stale refusal"
probe_file="$ui_dir/spa/__verify_rebuild_probe.ts"
printf 'export const __verify_probe = 1;\n' >"$probe_file"
python3 -c '
import os, sys
idx, probe = sys.argv[1], sys.argv[2]
future = os.stat(idx).st_mtime + 2
os.utime(probe, (future, future))
' "$dist_dir/index.html" "$probe_file"
if (
  cd "$worktree"
  WYRD_REQUIRE_SPA=1 WYRD_SPA_DIST_DIR="$dist_dir" \
    cargo check --locked -p wyrd-server --lib
) >"$tmp/stale.log" 2>&1; then
  echo "error: expected stale dist-spa build to fail" >&2
  cat "$tmp/stale.log" >&2
  exit 1
fi
grep -q "stale local SPA build" "$tmp/stale.log" || {
  echo "error: stale failure did not report stale local SPA build" >&2
  cat "$tmp/stale.log" >&2
  exit 1
}

echo "==> Rebuilding SPA version B into the SAME path $dist_dir"
rm -f "$probe_file"
build_variant "rebuild-v2"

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
