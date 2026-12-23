# TASK-004-R6 behavior review

## Review Findings

### Critical

None in the assigned Wyrd integration boundary.

### Important

- **PROPOSED-BEHAVIOR-01 — EVIDENCE_GAP / incomplete conformance claim.**
  Fork `arrow-pyarrow-testing/tests/cast_reference.rs:143` explicitly accepts
  a Rust `Invalid` refusal where C++ succeeds, and lines 191–196 select that
  rule instead of ordinary outcome comparison. Consequently the reported zero
  `MISMATCH` count does not establish agreement for every executed case.
  The fresh root-generated `/tmp/wyrd-r6-review-cast-reference.txt` contains
  **50,540 executions, zero `MISMATCH` markers, and 12 lines with
  `reference ok, rust Invalid`**. For example, `BinaryToString#3` converts binary
  to Utf8 with `allow_invalid_utf8=true` in C++ and is refused in Rust.
  `corpus.py:162` explains this limitation; lines 1084/1093 supply these cases.
  Additionally, `corpus.py:109` excludes four extension tests from execution,
  while `unmapped_tests` at line 1701 treats their limitation entries as mapped.
  This is disclosed by implementation, but conflicts with revision 12 REQ-006's
  complete operation/options promise and R6 entries 1–2, which explicitly say
  missing Rust representations are unfinished work and all mapped cases must
  agree. The task's entry-2 statement that each execution compares equivalent
  acceptance/refusal therefore overstates its proof. **Smallest testable
  correction:** keep these outcomes visible as incomplete conformance rather
  than passing equivalence, complete the missing behavior at the existing fork
  owner, and rerun the differential/corpus proof. If safe representation makes
  the approved operation impossible, return the exact limitation for a human
  contract decision instead of silently waiving it. Do not create invalid Rust
  strings to satisfy a comparison. This is a cross-boundary proof finding for
  independent validator/kernel-review reconciliation, not an assertion that
  Wyrd's `ConversionOptions::SAFE` publishes invalid UTF-8. Assign a stable
  finding ID only after independent validation and consolidate duplicate
  specialist findings.

### Suggestions

None. No additional Wyrd integration implementation defect was established.

## Open Questions

- Can the complete fork operation meet the approved extension/invalid-UTF-8
  contract using sound existing representations? The fork specialist must
  resolve feasibility and remaining conformance, or identify the precise
  contract decision. These exclusions are not authorized by passing safe-mode
  SDK journeys.

## Subject, authority and boundaries

- Wyrd base `0b29b08c82ceecfaa0573329fafae9ab5dc6cac9`; candidate/HEAD
  `e6c0d31e73f35c611245bc58f75b0597164d8344`.
- Fork `/home/thorrester/Documents/GitHub/arrow-rs-cast-policy`, base
  `ede787d7bf407ab4083e656e2859e3154c9bcf1c`; candidate/HEAD
  `081c0f82326848579ea4fdc3a94013fbd7352323`.
- Working spec revision 12 blob `d47206d38f48fb5c5eb7e0c95ef9607646a22e98`;
  R6 task/evidence blob `319133b92d1ea5f2135525155d2b1bdada861822`.
  Both hashes independently checked. Dirty authority files are the supplied
  authority, not claimed to be part of the source commit.
- Read the actual base-to-candidate Wyrd diff directly, plus the fork diff
  summary and reference-harness diffs directly. Both bases are ancestors;
  no rebase correspondence is needed. Production/test/pin files match Wyrd
  candidate. No source changes, Cargo commands, commits or pushes by this reviewer.
- Read `.agents/skills/wyrd-task-review/SKILL.md`, root AGENTS, Python and TS
  nested AGENTS, `changes/spec-driven-development.md`, `TESTING.md`,
  `agent_docs/index.md`, `maintainer-style.md`, `rust.md`, `errors.md`, the
  original TASK-004 and R5 verdict, revised R6, and finalized cast design.
  No additional nested AGENTS govern the changed shared-client paths.
- Independently consulted `architecture/README.md`, `wyrd-design.md` Experiment
  section (lines 518–595), `bifrost-design.md` declared types/conformance
  section (lines 661–688), and the security principles/trust/tenant boundaries
  in `wyrd-security-posture.md`. These retain server tenancy/durability,
  shared-client recording, ordinary Bifrost type limits and existing fences.
- This is the primary **behavior-rev** report for Wyrd REQ-006/009 integration,
  dependency integration, Python assertions, unchanged native-language
  journeys, prior finding closure and shared-owner preservation. Fork kernel
  internals/full registration-corpus correspondence belong to the separately
  assigned specialist. This report is not an independently validated final
  task verdict. It does not reopen unaffected TASK-004 obligations.

## Navigation and source-backed coverage

CodeGraph preceded Wyrd code tracing. Relevant owner map:

`PyExperimentRun::log_table` (`sdks/wyrd-sdk-python/src/experiment.rs:1626`)
→ framework Arrow IPC adaptation → `ExperimentRun::log_table_ipc`
(`crates/shared/wyrd-client/src/experiments/mod.rs:941`)
→ lazy `table::cast_batch` (`table.rs:225`)
→ `log_table_batches` (`mod.rs:1000`)
→ existing Bifrost `write_leading` / accepted-row report
→ `TableCall::stop` / writer failure fence → explicit/managed end.

| Existing requirement/scenario | Implementation and actual assertions | Assessment |
|---|---|---|
| REQ-006; R6 entry 3, safe-mode selection/error projection | `table.rs:238` calls `cast_with_conversion_options(..., &ConversionOptions::SAFE)` once per column; failures become `invalid` at line 246, using `experiment_invalid_input("data", ...)`. Shared test at line 410 checks the catalog code, exact/null/zero, nested/dictionary cases, integer precision, decimal rescale and time truncation. | PASS for assigned integration; complete kernel semantics remain specialist-owned. |
| REQ-006; R6 entry 3, public delivery and reference expectations | Python journey lines 491–538 checks PyArrow refusal before the Wyrd refusal for eight lossy inputs; then reads nine exact output types and values from Bifrost using exact Run ID. New precise/scaled/timed cases each include a positive control of the same supported target type. Sorted value comparison retains multiplicity, nulls and nested values; it does not claim physical buffer equivalence or storage order. | PASS for these public-path cases. |
| FIND-TASK-004-10 closure | Shared test `table.rs:568` uses keys `[1]`, dictionary `[1.5, 2.0]`, Int64 target and asserts `[2]`. Python lines 514–523 builds that dictionary explicitly; lines 532–538 compare Bifrost readback to PyArrow. | Prior concrete regression CLOSED by source assertions plus fresh shared/Python execution. This does not close the expanded full-port contract. |
| REQ-006/009; R6 entry 3, recoverable pre-accept refusal | Python lines 493–530 refuses lossy calls, then publishes valid data on the same managed handle and exits normally. `TableCall::stop` at `mod.rs:1433` only poisons the writer after accepted/possibly sent rows. | PASS. Registration/binding may exist after refusal; the contract prohibits altered rows, not a metadata-free refusal. |
| REQ-006/009; accepted-prefix cast failure | Python lines 540–560 supplies two Arrow chunks for scalar/list/dictionary values; reads precisely `[3]`/`[[3]]`, asserts 422 on end and recorded status `running`. `mod.rs:1077` pulls/casts the next batch on the blocking pool; lines 1099 and 1433 preserve the original error and poison after acceptance. | PASS. Exact prefix list equality checks that accepted prefix appears once. |
| REQ-009; completion and other SDK consumers | Existing Rust publication journey (`experiment_tracking.rs:3711`) includes native multi-batch readback, exact totals after complete recording (lines 3974–3992), partial failure and cancellation. TS publication journey (`experiment-tracking.test.ts:158`) asserts `finished`, complete recording and exact output totals at lines 233–245, plus chunked and partial flows. | PASS for unchanged delivery/fence preservation with fresh execution. Rust/TS need no new explicit-schema argument. |
| REQ-006; identical-schema sharing/schema validation | `table.rs:229` returns `RecordBatch::clone` before conversion; line 232 retains name/order validation, and line 242 retains `RecordBatch::try_new` target/nullability checking. | PASS structurally; no post-cast validation traversal added. |
| R6 entry 4; one shared conversion owner and blocking preparation | Python binding lines 1634–1657 adapts schema/data and forwards to the shared handle; portable TableData retains its separate existing constructor. `log_table_ipc` supplies the lazy iterator; conversion executes when `spawn_blocking` pulls it in `log_table_batches`. No changed SDK policy, outer orchestration, queue/budget/server or runtime owner. | PASS for Wyrd boundary. Fork dispatcher/legacy compatibility require specialist result. |
| R6 entry 5; coherent pins/lock/hakari | Parsed TOML independently: 20 workspace patch entries and 20 lock packages name exactly `081c0f8`, with one unique Arrow source; all 10 direct hakari entries (5 dependencies + 5 build dependencies) use that revision. Existing features retained. `mise.toml:1444` gate checks generated union/manage-deps/verify. | PASS static coherence; regeneration/gate execution is submitted implementation evidence. |
| REQ-006; R6 entries 1–2, complete reference proof | Fresh differential output is executable evidence, but explicitly accepted divergences and excluded extension tests prevent treating its green result as complete conformance. | UNRESOLVED pending independent validation/specialist disposition of PROPOSED-BEHAVIOR-01. |

No changed auth, SQL, tenant selection, raw query interpolation, secret handling
or sensitive logging owner was introduced. Existing typed server/Bifrost paths
remain in place. This is a bounded preservation assessment, not a fresh audit of
unchanged security/storage internals. No new unbounded Wyrd work or extra
whole-table validation copy was found. No benchmark or throughput claim.

## Verification Notes

Fresh execution is root-owned to preserve serial Cargo execution; see
[execution-evidence.md](execution-evidence.md). Root reports:

- Shared safe-cast nextest PASS 1/1,
  `3d9dc923-af77-4f61-8d3d-de07e6c08d56`.
- Python publication PASS 1/1, 12.69 s.
- Rust publication PASS 1/1, 7.867 s,
  `14b34614-1531-4624-89f2-10c44c1f19e8`.
- TS publication PASS 1/1, 7.781 s, nine unselected.
- Fork differential PASS 1/1, 1.62 s; report independently inspected as above.
- Full fork arrow-cast PASS 426 unit + 15 doc tests. Root independently
  confirmed the published remote SHA.

This reviewer independently ran static TOML coherence/ancestry checks and both
range `git diff --check` checks. No Cargo commands were run here. Initial
`mise exec -- python` was unavailable; `mise exec -- python3` completed static
verification. This setup issue is not behavioral RED evidence.

Required format/lint/dependency/hakari/package results and native setup builds
are recorded in R6 entries 4–5. They are submitted evidence, not fresh runs by
this reviewer. Review used implementation-built Python/Node natives; root did
not rebuild them. Accordingly the fresh journeys verify those installed
artifacts, while the task's setup-build record supplies their source/pin
provenance. No independent native-artifact hash linkage was established here.
Actual platform execution is Linux x86_64 only.

### Concrete executable checks / handoff

The exact requested shared and three-SDK journey commands in R6 have now run
fresh through root; no additional public-path run is requested. Preserve the
new shared-test selector (`a_cast_follows_the_arrow_cpp_safe_cast`), not the
obsolete selector still shown in the task's historical runner block.

To independently refresh integration gates if submitted execution provenance
is insufficient, root can run, serially:

```sh
mise run check:workspace-hack
mise run check:deps
mise run lints
```

These are provenance-refresh checks, not findings of a known failing gate.
If native source binding needs fresh proof, run `mise run py:setup`,
`mise run ts:build`, `mise run ts:build:testing`, then repeat the exact focused
journeys already recorded in execution-evidence. Do not rerun broad suites or
rebuild merely to repair historical TDD evidence.

For the conformance finding, the existing root command is:

```sh
CAST_REFERENCE_REPORT=/tmp/wyrd-r6-review-cast-reference.txt mise exec -- /home/thorrester/.cache/arrow-cast-reference/run.sh
```

Its current PASS is insufficient until the specialist/validator reconciles
excluded cases and deliberate divergences with approved authority. Counting
`reference ok, rust Invalid` separately is a concrete existing-output check;
no Cargo rerun is needed to establish the 12 observed differences.

### TDD history

Keep R5's partial TDD violation. R6 records a genuine initial unused-dictionary
RED, but later assertions were masked by that first failure, and the Python
journey additions were written after the production switch. Those additions
have GREEN only: partial TDD violation persists. Fresh passing journeys and
differential results strengthen behavior evidence but cannot establish earlier
test-first history. No historical RED repair or production churn is requested.
