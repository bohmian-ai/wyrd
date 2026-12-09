# Phase 5 proposal: retirement, qualification and durable research evidence

Execution handoff: [TASK-005 — phase 5](../tasks/TASK-005-phase-5.md), proposed against draft spec revision 4.
The design-stage status below records its original context; this supplement is not a second task plan.

Status: design proposal. Depends on accepted phase 3/4 outcomes and their
intermediate performance gate; task creation awaits an approved spec revision.

This is a design supplement, not an executable phase plan. Follow the
[draft spec](../spec.md)'s Gate 1 → Gate 2A (one file) → Gate 2B (five files
and profile) → Codex diagnostician → Gate 3 (dist 100M) sequence and retain
the maintainer's separate end-of-plan `$wyrd-task-review` with Codex.

After this phase, callers use the completed query path with preserved Wyrd
semantics, the old engine tree is gone, and a reader can reproduce what changed
and why it helped or failed. Local acceptance is the stopping boundary; AWS E5
remains a later manual maintainer activity.

## 5.1 Close the actual retirement graph

Maps to REQ-001, 007, 008. Input: phase 3/4's replacement responsibilities,
their verified consumers and the current source tree. Refresh the live file,
symbol and caller inventory; do not copy the historical 25-file table as an
exhaustive checklist. It already omits current support files.

The migration should have retired replaced responsibilities in their owning
deliverables. This step closes remaining orchestration/imports/tests and
removes `oracle/vortex_engine/` entirely. Check leader fusion, cached leaf
collection/source rebinding, execution recognition, follower fusion, partial
states and any codec/metrics references. Preserve old-edition reads through
Vortex/general DataFusion rather than retaining the old engine as an adapter.
Move reusable correct support to its actual owner; deletion is not permission
to rewrite a mature aggregate or discard regression coverage.

Journey: a caller repeats representative scalar/grouped/string/Top-K queries,
reads an old-edition file, and executes the applicable analytical plan through
followers after retirement. Results and terminal behavior are unchanged;
neither cold planning nor warm restoration refers to a deleted type. Preserve
nested, Variant, schema-evolution and persisted-plus-live fallback coverage.
Source inspection proves directory/caller closure; integration/journeys prove
behavior. A zero-LOC count alone cannot establish either consumer correctness
or platform support.

Use existing focused owner tests and managed SDK/Oracle journeys, then the
full `mise run verify:bifrost` integration gate. Do not invent deletion-only
unit tests when compiler/source inspection and existing journeys suffice.

## 5.2 Qualify the complete local candidate

Maps to REQ-007, 009. Input: the retired, reviewed candidate, exact resolved
forks, approved measurement protocol and fixed datasets. Reuse the current
ClickBench and L1 tasks. Qualification produces full result records and actual
coverage/verdicts consumed by the experiment log and later change review.

The intended full fresh-load command is:

```sh
mise run benchmark:bifrost:clickbench -- --runs 3 --verify
```

Record the exact candidate and dirty patch identities when `--allow-dirty`
is used; never label a dirty result clean. Qualification follows the existing
benchmark record owner, rather than adding a new clean-tree acceptance rule
in this design supplement. Do not commit to remove dirtiness without instruction. A
`--reuse-state <actual path>` run can isolate query changes but cannot replace
the final fresh durable sorted load/storage measurement. Never clear or
overwrite an existing saved state merely to reuse its name.

Run on a quiet host, with no overlapping build/test/benchmark work. The owning
task already builds the dist binaries; do not invent an alternate build path.
All 43 queries must verify every measured repetition. Report cold and hot
totals/geomeans, fresh load, live/total/dead data bytes, and file counts from
the existing runner. Label process-cold versus OS-cold accurately. Retain both
hot repetitions, not a fabricated whole-run time assembled across different
candidates. Meeting the intermediate target but missing final targets is
still incomplete; report the shortfall and return for a maintainer decision.

Run the required full read/write sweeps on the final Vortex candidate, with
evidence that the write sweep produced Vortex objects and the read sweep
consumed persisted Vortex objects:

```sh
mise run benchmark:l1:bifrost-reads
mise run benchmark:l1:bifrost-writes
```

Discover actual cases first with each task's `-- --list-cases`. Report full
saved summary tables verbatim under `benchmarks/AGENTS.md`; do not re-label
today's workload as historical “7/7” or “50-tenant.” VALID is a protocol/
correctness verdict, not proof of zero performance change. The current L1
owner defines no quantitative comparison reader: preserve controls and spread,
report that limitation, and settle any required performance regression margin
with the maintainer before claiming numerical parity. Do not invent a
comparison script or silently choose an acceptable regression percentage.

Agreed future task, not a fix authorized during design: correct the existing
leaderboard reader before the phase 3–5 program's first official-score
comparison. Schedule it earlier than this final qualification if earlier
phase experiments need that comparison. Before using it for official-score
claims: retain raw local metrics and separately implement the selected-cohort
official 10-ms-shift ratio calculation, using a pinned upstream version and
focused arithmetic/entry-selection tests. Keep this as a benchmark-reader
change, never a production-query optimization or another score service.
Expose category/hardware/tuned filters in the report so the default
production-category subset cannot be described as the entire leaderboard.
Run the existing comparison through `mise exec -- python3
benchmarks/clickbench/leaderboard.py --top 3 --compare <actual result.json>
--local-baseline <actual same-host ClickHouse result.json>` after the reader
is corrected. If the baseline is unavailable, mark that comparison unproven;
do not manufacture a replacement from an unrelated host.

Any cross-host multiplier remains a labeled projection. A local pass neither
establishes #1 nor authorizes AWS, submission, publishing, commits or pushes.
The exact official cohort/ranking metric is settled for the later manual AWS
comparison, not used to move these local acceptance thresholds.

## 5.3 Preserve the experiment before change completion

Maps to REQ-010. Input: existing `experiment-log.md`, `results/ledger.jsonl`,
linked compact artifacts, candidate identities and the phase-specific records.
The existing log remains the readable research narrative; the ledger remains
the index of official measured runs. No new experiment database is needed.

Log upkeep occurs in every phase and each bounded plan part under REQ-010,
including test/profile/remediation results and revised hypotheses. Phase 5
preserves that accumulated record; it must not reconstruct a success-only
history after the work. The future individual phase plans must carry this
obligation into each part's completion evidence.

For each ablation record, before measurement: hypothesis and mechanism,
principal independent variable, control and candidate Wyrd/fork revisions plus
dirty patch identity when relevant, data/query/schema/layout identities,
resource envelope, exact task/flags, cache/warmup state, expected direction and
explicit falsifier. Baseline and candidate must differ in the intended variable;
if storage or a fork changes too, record the confound rather than attributing
the entire delta to the algorithm. Successive ablations measure conditional
incremental effects; they do not by themselves prove absence of interactions.

After measurement link actual per-query results, correctness and available
multi-axis readings, profile explanation where needed, run validity, explicit
limitations and verdict. Distinguish implementation/wiring failure, inadequate
evidence and a falsified hypothesis. Diagnose an underperforming implementation
before discarding it, as the experimental owner requires. Preserve rejected
outcomes and their lessons; missing L1 execution is unknown, never a copied
PASS from an earlier run. Reused load/storage observations retain their source
run and are not a newly measured improvement. Keep optional fields backward
compatible in the existing ledger if more provenance is needed.

Proposed permanent custody: `research/bifrost-vortex-nextgen-olap/` for the
curated experiment log, machine-readable ledger, compact milestone records,
methodology and reproduction links. This serves the requested future paper
because normal `$wyrd-complete` removes active packets. Choose this location
in design, then have the eventual implementation relocate/preserve the actual
evidence and repair links before completion. L1 canonical records remain on
`benchmark-records`; link their immutable identities rather than copying them
onto the code branch. Keep large raw captures out of Git per existing rules;
retain reader-ready compact summaries and identify any disposable raw capture
whose absence limits re-analysis. Do not promise unavailable raw artifacts.

Human journey: another engineer starts from the preserved method, identifies
the exact control/candidate and workload, renders the records with supported
readers, and can trace a kept or rejected optimization to the recorded result.
Verify that artifact links survive active-packet deletion, that all ledger
entries have an honest evidence/status description, and that completion's
compact record points to lasting architecture and research rather than deleted
design/tasks. This is a document/link check, not a synthetic runtime test.

## Exit

The old tree is absent, required Bifrost behavior passes, the fixed local
thresholds are met on a valid measured candidate, current L1 coverage is
reported, and research evidence survives normal completion. Independent final
change review remains maintainer-initiated and uses an immutable integrated
candidate. No automatic review or completion is authorized by this proposal.
