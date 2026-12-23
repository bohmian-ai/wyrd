# Shared client publication, sampling and lifecycle review

Reviewer: fresh `task004_shared_boundary` (`invariant-rev`).
Base: `cebcf868973965e9d22880b7dfc973dd32711fcb`.
Candidate: `d951b2abe590bd1cb81a956d6ac4d2b21c669fe3`.

Scope is the original TASK-004 shared-client boundary, introduced by
`5862ec754` and `a0dfda4d5`. Later SDK corrections do not change this owner.
The cumulative range is independently inspected here because correction-stage
reviews treated these implementations as unchanged. This report does not
restart Python/TypeScript projection discovery or assess R2 fixture closure.

## Authority and navigation

Read task-review skill, root AGENTS, applicable Rust/error/style/index guides,
spec-driven development and testing guidance; original TASK-004 and approved
revision 11 spec's unchanged revision 10 REQ-001–009 and tracking appendix;
wyrd-design Client model/Experiment and bifrost-design Experiment tracking
history. No nested AGENTS applies to the changed shared-client files or Rust SDK.
CodeGraph was consulted before source tracing; path queries sometimes returned
unrelated symbols instead of complete target files, so uncovered sections were
read directly. Source files match the committed candidate, and HEAD remains it.

`Experiments::start_run/resume_run` opens `ExperimentRun`; its shared `Writer`
owns bounded delivery, retry identity and terminal drain. `publish.rs` reserves
association room before ordinary `Cards::upload_artifact/declare` and returns
an exact CardRef. `log_table` reuses Bifrost catalog/Arrow ingest and existing
Run output reports. `hardware::Sampler` runs baseline/sample work off async
workers, queues state/samples through Writer, and stops before end drains.
`authoring::CardDefinition::kind` supports Data-kind validation. Rust SDK
reexports the owner; Python/N-API call it. No server SQL or durable storage owner
is introduced by these shared changes.

## Scoped requirement coverage

| Existing promise/scenario | Assessment | Source and assertions/evidence |
| --- | --- | --- |
| REQ-001/002/004/005: explicit handle, bounded delivery/retry, failed drain, drop/end | PASS within scoped changes | mod.rs retains shared writer and sending slot; end stops sampler before closing/draining; failed writer returns error before HTTP end. Drop aborts tasks without blocking. Existing Rust stop/resume and real language lifetime journeys remain; new final-sample/drop/disabled unit assertions inspect sampler termination and recorded batches. No second recording controller introduced. |
| REQ-006: Artifact publication/exact Card links and partial failure | PASS | publish.rs validates path/encoding/context/kind; Cards OnceCell reuses same authenticated client and established declaration/upload. Reservation counts pending publication against capacity; release on cancellation/failure; successful publication queues without a second fallible capacity check, returning exact ref even when later delivery fails. Rust publication journey reads current/history refs, unchanged-content version reuse, directory paths and refusals with unchanged registry count. Refused-association journey preserves published exact ref, resumes and attaches without new version. |
| REQ-006/009: native tables, bindings, identity, retry/completeness | PASS; predecessor owner preserved | log_table already exists at base; changed sampler/publication integration preserves sending serialization, output bindings, managed stamps, fixed identity Blooms, compatible registration, slice transport and failed-writer marking after partial/uncertain delivery. Rust table reuse/custom-layout-resume/incompatible-definition journeys remain and were recorded green. No Parquet publication, raw dataframe mirror or alternate storage. |
| REQ-008/009: portable sampling values and ordinary readback | PASS for normal available-capacity path | hardware.rs preserves host/core/interface/process identity, memory bytes, interval network/disk deltas, CPU minimum baseline, nonfinite/unavailable limitations, and recorded limitation retention on resume. Baseline/sample calls use spawn_blocking; ordinary hardware journey reads actual Bifrost rows/metadata and validates dimensions/units/intervals. Disabled start creates no sampler. |
| REQ-008: enabled/limitation metadata survives supported queue pressure | FAIL: SHARED-1 | Initial state and changed limitations are consumed without enqueue acknowledgment. Full queue can permanently lose enabled/limitation metadata; subsequent/final unchanged samples do not retry it. See proposal below. |

## Proposed blocking finding SHARED-1

Classification: **INCORRECT**. Root/validator stable ID: **FIND-TASK-004A-4**.
Requirement: spec REQ-008 requires enabled state and available measurements to
remain inspectable, unavailable measurements/failures represented by limitations;
TASK-004 scenario 5; wyrd-design Experiment hardware enabled/limitation metadata.

Locations:

- `crates/shared/wyrd-client/src/experiments/hardware.rs:311–334`: initial
  `enabled=true` state queued once; subsequent/final state sent only when sample
  reports a newly discovered limitation.
- `hardware.rs:264–276`: limitation is inserted and deduplicated locally before
  knowing whether its state was accepted by Writer.
- `crates/shared/wyrd-client/src/experiments/mod.rs:1259–1281`: failed capacity
  admission drops state/samples and returns no acceptance result.
- `mod.rs:1244–1246`: capacity includes in-flight records until acknowledgment.
- Unchanged consumer `wyrd-server/src/components/experiments/service.rs:1050`
  replaces stored hardware state only on request.hardware; `:1180` projects
  enabled/limitations from the recorded Run revision, not hardware sample rows.

Supported scenario: scientist enables hardware and immediately queues a batch
that fills the bounded metric writer before asynchronous sampler initialization
runs. A delayed recording acknowledgment leaves those records counted in-flight
while the sampler queues its initial state. Queue admission refuses it. After
normal acknowledgment frees room, healthy interval samples have no newly added
limitations, so they queue measurements without state. Final sampling after a
valid CPU interval likewise has changed=false. Run can finish with actual
hardware rows yet hardware.enabled=false. Alternatively a limitation first
observed while full is marked locally recorded, dropped from enqueue, then
suppressed on recurring samples, including final sampling.

The bounded writer explicitly supports queue saturation; this requires no host
load or unsupported multiple-writer use. A local warning does not preserve the
public enabled/limitation metadata. It is a source-traced defect, not an assertion
that a new execution reproduction was run. The separate ponytail validator
independently confirmed queue, final sample and server projection paths.

Smallest correction: shared Sampler/Writer admission seam retains pending hardware
metadata until locally accepted, retrying after capacity recovers and during
finalization as needed. Keep the writer bounded, keep optional hardware nonfatal,
preserve explicit user-record delivery errors and stop-before-drain lifecycle.
No SDK rewrite, server schema/endpoint or new storage owner is required. Do not
pretend a refused state was delivered or clear pending state before acceptance.

Observable closure: deterministic owner-level queue pressure/delayed-ack test
establishes initial metadata refusal, frees capacity, then checks recovery without
requiring a new unrelated limitation; repeat for an already discovered recurring
limitation. Assert no queue overflow and unchanged user-record failure handling.
A focused real Rust SDK/server/Postgres readback should establish enabled=true,
retained limitation and truthful terminal recording after recovery through the
shared owner; use the existing experiment journey and local dependency fault
mechanisms, no synthetic load. Other SDKs consume this shared fix; their unrelated
full suites need not rerun solely for its internal metadata retry. Test fixture/
helper/signature choices remain implementer-owned.

Existing test owners/runners: `experiments::hardware::tests` and
`experiments::tests` inline modules in wyrd-client, selected through
`mise exec -- cargo nextest run --locked -p wyrd-client --features internal --lib
-E 'test(/experiments/)'`; select each actual new test exactly after its name
exists. The journey owner is `sdks/wyrd-sdk-rust/tests/integration/experiment_tracking.rs`,
with existing `test:rust-sdk:journey` environment mechanics and a focused nextest
selector under `scripts/postgres/with-test-postgres.sh`. Do not run the full
19-test suite to prove this single correction. Owning Rust format/lints and
checks required by the actual fix apply; no schema generation is needed if the
wire contract stays unchanged.

## Execution evidence, limits and process

Inspected actual original log files under the task-cited scratch directory
`/tmp/claude-1000/-home-thorrester-Documents-GitHub-wyrd-worktrees-verdict-response-mapping/ad7a5f57-58ba-4e9f-bf73-b04bc250f48c/scratchpad/`
(note the hyphen in `wyrd-worktrees-verdict`, not a path separator). Fresh
`Path.exists/stat/read_text` confirms these accessible files, sizes 3352/3158/5028
bytes respectively:
`s2-green.log` has 2/2 publication/refused-association journeys passing;
`s5-green.log` has 1/1 real hardware journey passing; `exp-regression2.log` has
19/19 Rust SDK journeys passing including publication, hardware, table reuse,
custom-layout resume, incompatible outputs, retry/resume and tenant separation.
Inspected their current assertions and verified shared/Rust source has no diff
from feature-evidence commit `10d1d8e3a` to candidate. Those logs corroborate
committed task execution records; they are carried execution evidence, not a
fresh run at d951b2abe. Existing tests do not exercise hardware metadata enqueue
rejection/recovery, so ordinary green evidence does not refute SHARED-1.

No Cargo build/test, benchmark, provider or host-load command ran in this review.
Only existing Linux x86_64 execution is established; recorded maintainer acceptance
of portable predecessor reuse for macOS arm64/Linux arm64 remains a limit, not
fresh platform qualification. New png/jpeg decoder dependencies are narrow to
image validity; existing sysinfo is reused with its network feature; no client
server-tier dependency or extra language runtime is added.

Historical TDD noncompliance remains separate: original task records combined
Python/TS implementation after initial missing-surface RED, rather than
per-scenario RED. Rust publication/hardware recorded expected missing-behavior
RED/GREEN; later source inspection cannot fabricate further history.

Recommendation for this boundary: **FIX_REQUIRED** for SHARED-1. Other assessed
shared publication/lifecycle paths have no additional material blocking proposal.
