# R11 independent execution evidence

## Frozen review subject

Arrow base `ba5f9c27d4dccaf7e8fbcf88f023d06077ce3d9a`; candidate
`71df385e7ca6d85230e8992d5c16c1496796823d`, clean checkout.
Wyrd base HEAD remains `ff137838838bdc2a80622c41654a5f32ae859d48`.
The maintainer explicitly submitted an uncommitted repin. Its immutable review
identity is that base plus exactly these three file blobs:

| File | Git blob |
|---|---|
| Cargo.toml | `736a03eee563ce463da4f4903a0ff8595013244a` |
| Cargo.lock | `34a685872f03f4fd5fc82ab2607071873d62fdc8` |
| crates/shared/workspace-hack/Cargo.toml | `a2f2fb452576c608b07032e7f8e8bd54e2a86826` |

Approved working specification revision 15 remains blob
`fb62d3ee64fe40572bd29cb33fcd73fc5cd09389`.
R11 task/evidence is blob `736ef89dcad32645a7688c06e5ee2f0aacd4ee3e`.
Unrelated dirty files are excluded from this candidate and preserved.
No review commit, index mutation or push was performed.

## Executed during review

- `CAST_REFERENCE_REPORT=/tmp/wyrd-r11-review-reference.txt mise exec -- /home/thorrester/.cache/arrow-cast-reference/run.sh -- --nocapture`: PASS, 55,010 execution rows, 137 approved differences, zero unapproved mismatches. Log: `/tmp/wyrd-r11-review-reference.log`; completed in 2.40 seconds.
- `mise exec -- bash -c 'cd /home/thorrester/Documents/GitHub/arrow-rs-cast-policy && cargo +1.98.1 test -p arrow-cast --all-features'`: PASS, 429 unit and 15 doc tests. Log: `/tmp/wyrd-r11-review-arrow.log`.
- `mise exec -- cargo nextest run --locked -p wyrd-client --lib -E 'test(=experiments::table::tests::a_cast_follows_the_arrow_cpp_safe_cast)'`: PASS, one test in 0.005 seconds. Log: `/tmp/wyrd-r11-review-shared.log`.
- `mise run check:deps`: PASS. Log: `/tmp/wyrd-r11-review-deps.log`.
- `mise run check:workspace-hack`: PASS, no operations to perform. Log: `/tmp/wyrd-r11-review-hakari.log`.
- `git diff --check`: PASS. The three overlay hashes and approved spec hash were rechecked unchanged after execution.

The comparator's ErrorCategories rows #16/#17/#18 respectively report:
BinaryView CapacityError/CapacityError, SAFE Utf8View Invalid/Invalid, and
UNSAFE Utf8View CapacityError/CapacityError. These are ordinary agreements;
none was marked an exception. The report contains 54,873 agreements and the
unchanged 137 separately counted approved differences.

## Available implementation evidence

Actual logs are under `/tmp/claude-1000/r11/`: `red.log`, `red-report.txt`,
`green.log`, `green-report.txt`, `arrow-cast.log`, `clippy.log`, `safe.log`,
`j-py.log`, `j-rs.log`, `j-ts.log`, `py-setup.log`, `ts-build.log`,
`ts-build-testing.log`, `deps.log`, `hack.log` and `lints.log`.
RED has the expected single refusal-category mismatch among 55,009 executions.
GREEN includes the added unsafe control, bringing the total to 55,010.

The implementation's focused publication journey logs show one selected passing
test per SDK: Python 13.94 seconds, Rust 7.158 seconds, TypeScript 6.951 seconds.
These are available candidate evidence, not independent journey reruns in this
review. Native rebuild and lint proof is likewise implementation evidence for
the independent reviewer to bind to the subject and inspect.

## Limits

Linux x86_64 only. No new benchmark, broad gate, native rebuild or full journey
suite was run by review. Earlier TDD history remains independent of R11's
scoped test-first claim. No claim of exhaustive input/layout conformance is made.
