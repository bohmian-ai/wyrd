# Complete-operation cast audit execution evidence

The maintainer explicitly requested this broader audit after the focused R7
review identified residual FIND-14. Scope is the approved general Arrow C++
24.0.0 cast operation, rather than only the translated test corpus. No
implementation, source mutation, commit, push or benchmark is authorized here.

## Immutable subject and authority

- Wyrd candidate: `a534a77abac73fe75a49a718c2229d86a0d07971`.
- Arrow candidate: `a5c1d8aba0c74e5a316ed62646443afb374f5eb9`, checkout
  `/home/thorrester/Documents/GitHub/arrow-rs-cast-policy`.
- C++ reference: `31b4b6c0a0a7e7c117312d285541a21446675ec6`,
  `/home/thorrester/Documents/GitHub/arrow-cpp-ref`; PyArrow 24.0.0.
- Approved working spec revision 13 blob:
  `f24867b62bab17da9432c74e2ea6dd2d3b42b389`.
- Finalized cast design blob: `c8ec74c7c295d06a037968738f3fc3d5fda8cf31`.
- Latest Wyrd range: `e6c0d31e7..a534a77ab`; fork `081c0f8..a5c1d8a`.
  Cumulative fork port range `ede787d7bf407ab4083e656e2859e3154c9bcf1c..a5c1d8a`.
- Fork clean; C++ has only its preexisting untracked build directory. Wyrd's
  unrelated dirty files and supplied working packet authority are preserved.

## Baseline

`CAST_REFERENCE_REPORT=/tmp/wyrd-cpp-cast-audit-baseline.txt mise exec -- /home/thorrester/.cache/arrow-cast-reference/run.sh`

PASS 1/1 in 1.84 s: 51,095 executions across 119 group labels, 96 approved
UTF8 differences and zero mismatch markers. The unchanged comparison suite
passes on the immutable candidate;
this is a baseline, not proof that inputs beyond its corpus agree. The prior
[R7 execution record](../task-004-r7-a534a77ab-20261124/execution-evidence.md)
provides candidate-bound shared/three-SDK journeys, full fork unit/doc suite,
C++ suite and required gates; unchanged checks are carried forward.

Temporary diagnostic inputs/results will remain outside repository source.
Any failing probe is current-candidate evidence, not historical TDD RED.

## Concurrent source movement and isolation

After the initial clean-subject check, the live Arrow checkout acquired edits
and advanced to `53ec40ef76b8f674732363ae0c6455c36d2cf3ce`. Initial recursive
diagnostic runs used that moving working source and are **invalidated as
evidence for a5c1d8a**. In particular their apparent agreement on FIND-14
does not establish that the original candidate implements those cases.

The audit continues against the original immutable commit in a detached clean
worktree `/tmp/wyrd-cpp-cast-audit-a5c1d8a`. It does not review or alter the
concurrent implementation. Discovery reviewers and the validator were directed
to use the snapshot or `git show` for exact source. All runtime diagnostics are
rerun against that snapshot; source identity checks accompany execution.

Pinned temporary recursive runners are copied under
`/tmp/wyrd-pinned-recursive-{audit,audit-extra,dictionary,identity}` with source
imports/cwd pointing to the detached snapshot. They share only the existing
fork target build cache. A first rebuild failed before testing because a
temporary startup banner polluted PyO3's interpreter-config stdout; removing
that banner from temporary support allows a clean retry. This is a setup
failure, not a cast result.

## Pinned baseline recheck

```sh
mise exec -- env PYO3_PYTHON=/home/thorrester/.local/share/uv/python/cpython-3.14-linux-x86_64-gnu/bin/python3.14 PYTHONPATH=/home/thorrester/.cache/arrow-cast-reference/.venv/lib/python3.14/site-packages LD_LIBRARY_PATH=/home/thorrester/.local/share/uv/python/cpython-3.14-linux-x86_64-gnu/lib CARGO_TARGET_DIR=/home/thorrester/Documents/GitHub/arrow-rs-cast-policy/target CAST_REFERENCE_REPORT=/tmp/wyrd-cpp-cast-audit-pinned-baseline.txt cargo +1.98.1 test --manifest-path /tmp/wyrd-cpp-cast-audit-a5c1d8a/arrow-pyarrow-testing/Cargo.toml --locked --test cast_reference -- --exact cast_matches_arrow_cpp_reference
```

PASS 1/1, 1.85 s. This independent rebuild/rerun binds the original baseline
to the detached candidate rather than the concurrently edited checkout.

## Candidate-bound targeted diagnostics

All commands below ran serially from Wyrd through mise against the clean
detached a5c1d8a snapshot. Hooks replace input selection only; the Rust cast,
C++ engine, option handling and comparator remain unchanged. A test exit 101
means actual differential assertions failed, not a build/setup failure.

| Diagnostic | Executions | Mismatches | Outcome/report |
|---|---:|---:|---|
| Recursive core, including known14 and controls | 14 | 8 | exit 101; `/tmp/wyrd-pinned-recursive-audit/report.txt` |
| List nullability, zero-width fixed list, listview evaluation | 5 | 5 | exit 101; `/tmp/wyrd-pinned-recursive-audit-extra/report.txt` |
| Dictionary target support and selection controls | 4 | 2 | exit 101; `/tmp/wyrd-pinned-recursive-dictionary/report.txt` |
| Listview field-name identity | 2 | 2 | exit 101; `/tmp/wyrd-pinned-recursive-identity/report.txt` |
| NaN payload parsing, source/target/options and null controls | 576 | 192 | exit 101; `/tmp/wyrd-cpp-operation-audit/parse-report.txt` |
| Large absolute byte offsets | 2 | 2 | exit 101; `/tmp/wyrd-cpp-operation-audit/capacity-report.txt` |
| Decimal-to-real arithmetic | 51 | 27 | exit 101; `/tmp/wyrd-scalar-audit-probes/report.txt` |
| SAFE decimal32 precision, adjacent and flag controls | 30 | 6 | exit 101; `/tmp/wyrd-scalar-precision-probes/report.txt` |
| Timezone offset grammar and valid controls | 25 | 15 | exit 101; `/tmp/wyrd-scalar-temporal-probes/report.txt` |
| Decimal formatting lower-scale sentinel and controls | 24 | 12 | exit 101; `/tmp/wyrd-scalar-formatting-probes/report.txt` |
| **Total** | **733** | **271** | Includes two reproduced known14 failures; counts are executions, not distinct defects. |

Exact commands:

```sh
mise exec -- bash /tmp/wyrd-pinned-recursive-audit/run.sh
mise exec -- bash /tmp/wyrd-pinned-recursive-audit-extra/run.sh
mise exec -- bash /tmp/wyrd-pinned-recursive-dictionary/run.sh
mise exec -- bash /tmp/wyrd-pinned-recursive-identity/run.sh
mise exec -- env CAST_AUDIT_SNAPSHOT=/tmp/wyrd-cpp-cast-audit-a5c1d8a CAST_REFERENCE_REPORT=/tmp/wyrd-cpp-operation-audit/parse-report.txt bash /tmp/wyrd-cpp-operation-audit/run.sh -- --nocapture
mise exec -- env CAST_AUDIT_SNAPSHOT=/tmp/wyrd-cpp-cast-audit-a5c1d8a OPERATION_PROBE=capacity CAST_REFERENCE_REPORT=/tmp/wyrd-cpp-operation-audit/capacity-report.txt bash /tmp/wyrd-cpp-operation-audit/run.sh -- --nocapture
mise exec -- env CARGO_TARGET_DIR=/home/thorrester/Documents/GitHub/arrow-rs-cast-policy/target bash /tmp/wyrd-scalar-audit-probes/run.sh audit /tmp/wyrd-cpp-cast-audit-a5c1d8a
mise exec -- env CARGO_TARGET_DIR=/home/thorrester/Documents/GitHub/arrow-rs-cast-policy/target bash /tmp/wyrd-scalar-audit-probes/run.sh precision /tmp/wyrd-cpp-cast-audit-a5c1d8a
mise exec -- env CARGO_TARGET_DIR=/home/thorrester/Documents/GitHub/arrow-rs-cast-policy/target bash /tmp/wyrd-scalar-audit-probes/run.sh temporal /tmp/wyrd-cpp-cast-audit-a5c1d8a
mise exec -- env CARGO_TARGET_DIR=/home/thorrester/Documents/GitHub/arrow-rs-cast-policy/target bash /tmp/wyrd-scalar-audit-probes/run.sh formatting /tmp/wyrd-cpp-cast-audit-a5c1d8a
```

Recursive wrappers verify selected execution counts. Operation reports contain
576 and 2 selected execution headers, independently counted. Scalar wrappers
verify 51/30/25/24 selected executions. No approved exceptions occur in these
diagnostics. The capacity probe uses sparse read-only mapped storage with a
2 GiB logical endpoint and no populated payload; it does not scan or create
synthetic host load. No benchmark/performance result is claimed.

The first operation invocation omitted Cargo's `--` separator and failed
argument parsing before testing; corrected commands above supply proof.
The first scalar invocation rebuilt in a separate target and hit the same
temporary Python startup-banner issue; root silenced temporary banners and
reran with the existing snapshot-built cache. No reviewed source was changed.

After all probes, detached snapshot HEAD and clean status, Wyrd candidate HEAD,
and the supplied spec/design hashes were rechecked unchanged. Shared/SDK gates
are carried from the same Wyrd candidate's R7 review, not claimed rerun here.
Actual execution platform remains Linux x86_64. The newer live Arrow commit
and ongoing implementation are outside this snapshot audit.

Final handoff check also found concurrent Wyrd working-tree repins in
Cargo.toml, Cargo.lock and workspace-hack to 53ec40e. They were not reverted
or credited as audited changes. Wyrd HEAD remained a534a77ab; shared table
and Python journey source still matched that commit. No new Wyrd runtime
checks are claimed against the concurrent repin. The detached Arrow source
and supplied spec/design hashes remained unchanged.
