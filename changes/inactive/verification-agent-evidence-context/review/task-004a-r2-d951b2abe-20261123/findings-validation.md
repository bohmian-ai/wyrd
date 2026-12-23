# Independent cumulative/remediation validation

Recommendation: **FIX_REQUIRED**. R2 closes the requested listener cleanup and
both original Python findings remain closed. Independent review of the original
shared sampler change uncovered one material metadata-loss path, separately
validated below. Historical TDD compliance remains **VIOLATED / partially evidenced**.

## Subject and independent scope

Candidate: `d951b2abe590bd1cb81a956d6ac4d2b21c669fe3`.
Cumulative base: `cebcf868973965e9d22880b7dfc973dd32711fcb`.
R2 base: `19995d10769fa08b1fda4aa027dfb5156f5877e0`.
The supplied cumulative range contains 13 commits, not 15; 50 files and the
reported line counts match. Source/authority disposition is in [subject](subject.md).

Fresh `task004ar2_validation` independently inspected R2, prior finding closure,
requirement/proof applicability and prior primary/Python/TypeScript reports.
CodeGraph was consulted before source tracing; direct source/diff reads filled
its incomplete matches. Root/SDK rules, task-review/ponytail instructions,
spec-driven development, maintainer style, testing guidance, Experiment
architecture and approved specification REQ-001–009/public appendix govern.
Assigned revision 10 behavior is unchanged by revision 11's unrelated TASK-008
addition. Existing dirty approved alignment documents are not implementation.

The prior correction reports covered the native language surfaces and original
requirement/execution mapping, but did not establish an independent source audit
of the original new `hardware.rs` and `publish.rs` owners: those were unchanged
relative to their narrower correction base. This reviewer requested a bounded
fresh shared-owner specialist through root. That reviewer owns publication,
hardware, affected lifecycle/queue and consumer assertions across the original
range. Its proposed hardware-state defect was then checked independently by this
validator against shared source and the server producer/read consumer. The
orchestrator did not discover or validate the finding. The completed
[shared report](task-review-shared.md) was reconciled against the independent
queue/state/server trace below; it raises no other material unresolved path.

No additional SQL/security/tenancy specialist is warranted: the cumulative
production diff adds SDK/client sampling/publication and schema projections,
not SQL/auth/storage ownership. Existing production server consumers were traced
for this finding. Prior Python native/context and TypeScript numeric/generated
specialists remain applicable because those production files and dependencies
are unchanged since their reviewed candidates, except the separately closed
Mapping normalization. Broad rediscovery or another vote is unnecessary.

## Prior findings

| Stable finding | Disposition | Source and proof |
| --- | --- | --- |
| FIND-TASK-004A-1 | CLOSED; carried | R1's SDK-local Mapping normalization and real-server MappingProxyType start/labels/layout readback/refusal assertions remain unchanged. No R2 input/decoder change. |
| FIND-TASK-004A-2 | CLOSED; corroborated | Public get_run fixture still verifies native RunRecord/HardwareRecording/HardwareLimitation identities, actual producer/reason/measurement values, absent producer and aware observed_at. Strict focused execution passed 1/1. |
| FIND-TASK-004A-3 | CLOSED; independently verified | Candidate fixture lines 83–89 uses the stdlib server context manager with shutdown in finally. Strict ResourceWarning/unraisable run passed. Direct normal and exceptional fixture teardown checks observed closed sockets and stopped serving threads while preserving the injected assertion error. |

See [verification](verification.md) for exact execution and native binary
provenance. The fixture correction is now committed, unlike the prior candidate.
No native projection assertion was removed or weakened.

## Reconciled requirement and proof coverage

This matrix reuses prior source-backed rows only where their source and
dependencies remain valid. It is not a new obligation ledger.

| Existing task/spec coverage | Result | Implementation/assertion and evidence disposition |
| --- | --- | --- |
| TASK-004A acceptance 1; REQ-003/007/009 native Python reads | PASS | Native records/pages/CardRefs/typed parameters/exact i64/aware times and real get/search/history/artifact readbacks retain prior reviewed proof. Populated limitations have the actual native HTTP decoder fixture, freshly green; it complements the real hardware journey. |
| TASK-004A acceptance 2; REQ-001–006 Python handle/lifecycle | PASS for the language boundary | Prior native handle/context/runtime/cleanup, error/cancel/explicit-end/failed-drain/resume/process-exit and dataframe/Matplotlib/Card-holder assertions carry unchanged. R1 Mapping production fix and actual-server journey proof remain intact. Shared optional hardware state is separately FAIL below. |
| TASK-004A acceptance 3; REQ-001–009 TS values/conventions | PASS for the language boundary | Prior independent native/wrapper/type/schema audit remains applicable. Exact signed integers and output counts, omitted optionals and JSON numbers have type plus bounded native-result fixture proof, complemented by seven real server journeys. No TS/schema/generator changes since that review. |
| TASK-004A acceptance 4; exports/consumers/docs/packages | PASS | Prior export identities/authored stubs, example journeys, generated declaration/codegen and packaged import checks remain applicable. R2 changes only the Python local read fixture and evidence. |
| REQ-001/002/004/005 shared lifecycle, bounded writer, retry integrity | PASS for unaffected recording behavior | Existing shared writer, explicit completion and actual Rust/Python/TS recording/failure/resume journeys retain prior evidence. The shared specialist examines changed sampler stop/drain and publication interactions; optional hardware metadata loss is retained once below. |
| TASK-004 scenarios 2/3; REQ-006/007 publication and exact association | PASS | Fresh shared specialist traces same-client Cards publication, association reservation/release, exact retry references and existing native table ownership; no additional proposal. Original execution/assertions cover real output reuse, malformed-input refusal, changed/history reads and publication-success/association-failure. Shared/Rust source is unchanged since feature-evidence commit 10d1d8e3a. |
| TASK-004 scenario 5; REQ-008 inspectable hardware state | FAIL | Initial/new hardware state can be discarded on bounded queue refusal and never retried although later samples are accepted. See the independently confirmed finding below. Existing ordinary sampling and limitation-read assertions do not cover queue-full metadata recovery. |
| REQ-007/009 recorded-result/storage ownership | PASS, carried, except the hardware metadata defect above | No SQL fallback or new durable owner. Server continues projecting Bifrost hardware_enabled/limitations; this unchanged correct consumer demonstrates why missing client state cannot self-repair from sample rows. |

Original raw feature logs referenced in TASK-004 were independently read from
its exact task-cited scratch directory after resolving an initial lookup miss:
s2-green.log records 2/2 publication journeys, s5-green.log 1/1 hardware journey,
exp-regression2.log 19/19 Rust journeys, py-ex.log seven Python journeys and
ts-ex.log seven TS journeys. They corroborate the committed records and reviewed
assertions. This is carried execution evidence, not fresh real-server execution
or proof that every earlier language result already used the corrected API.

## FIND-TASK-004A-4 — CONFIRMED INCORRECT: hardware state can be lost under queue pressure

Source-local proposal: shared specialist **SHARED-1**. This validator independently
confirms the source path and supported-use consequence; it does not treat reviewer
agreement or passing ordinary tests as proof.

Authority: **REQ-008** requires hardware enabled state/available measurements to
remain inspectable and sampler limitations to be exposed through
`RunRecord.hardware.limitations`, while optional sampling must not fail training.
The Experiment architecture states the same metadata ownership. This finding
concerns loss of enabled/limitation metadata, not a new guarantee to retain every
optional hardware sample under queue pressure.

Locations: `crates/shared/wyrd-client/src/experiments/hardware.rs:89–93,264–276,311–334`
and `crates/shared/wyrd-client/src/experiments/mod.rs:1232–1279`.
Relevant unchanged consumers: server `components/experiments/service.rs:1050–1052`
and `1179–1183`; end ordering: shared client `experiments/mod.rs:1084–1110`.

Starting conditions/trigger: a scientist starts one supported hardware-enabled
Run, then synchronously queues a normal burst filling the 10,000-record writer
capacity before yielding. The first recording request's acknowledgement is
temporarily delayed while the sampler initializes. The bound counts both
waiting and in-flight records, so moving the first 1,000 metrics into its request
does not release capacity. Sampler initialization runs independently via
spawn_blocking and can finish while that request is outstanding. Its initial
enabled-state enqueue is therefore refused. Once recording acknowledges and the
queue drains, normal healthy host samples, including a final sample with a usable
interval, can be accepted without discovering any new limitation.

Expected: after capacity recovers, enabled metadata and any discovered limitation
state remain eligible for delivery through the existing writer. Optional sampling
still does not fail user recording, and the queue remains bounded.

Actual: `Sampler::new` sets enabled=true, and `run` queues this state only once
initially. `Writer::queue_hardware` catches enqueue failure, warns, and returns no
acceptance result. Later/final samples include state only when a newly discovered
limitation changes `self.state`; healthy samples return changed=false. No end or
drain stage forces the missing state back into the queue. Thus the Run can retain
`hardware.enabled == false` while successfully recorded hardware measurements are
queryable. Likewise a newly discovered limitation is inserted/deduplicated in
sampler state before queue acknowledgement: if that state enqueue fails and no
different limitation appears later, the stored limitation never reaches readback.

The server does not repair this: it replaces state only for request.hardware and
reads enabled/limitations from the recorded Run revision, independently of sample
names/rows. Delivery retry only retries accepted queue batches; it cannot retry a
state rejected before enqueue. Ordinary later/final sample success is therefore
not a repair. This is a supported bounded-burst/backpressure case, not concurrent
writers, host-load generation, invalid input or hypothetical corruption.

Consequence: a scientist/Agent can read a successfully ended Run whose hardware
metadata denies enabled recording or omits a real sampler limitation. All SDKs
share the affected owner. Existing happy-path final-sample tests assert enabled
state only when its first enqueue succeeds; the populated limitation fixture
tests projection after state already exists and cannot prove this producer path.

Smallest correction boundary: preserve pending hardware metadata at the existing
shared sampler/writer owner until it has been accepted locally, and retry it when
capacity becomes available, including the completion path as needed. Do not add
SDK-specific retry loops, an unbounded side queue, a second sampler, durable schema,
host-load machinery or production change merely to force a failing measurement.
Preserve nonfatal sampling and existing bounded user recording/delivery semantics.

Observable closure: deterministic existing-owner tests refuse the initial enabled
state and a later new limitation under queue pressure, release the occupied
capacity, then allow later/final sampling with no new limitation. Assert recovered
metadata is present in the actual subsequent accepted/delivered recording state,
the original metric recording remains intact, and ordinary end cannot silently
discard pending metadata. Use the narrow shared writer/sampler test seam and
existing mock recording transport; retain the actual-server hardware journey for
the SDK/server/read consumer boundary. No broad suite or benchmark is needed.

## Process and convergence

R2's recorded warning-clean RED/GREEN and fresh GREEN substantiate this fixture
correction. They do not erase original TASK-004 combined-scenario implementation
or TASK-004A post-fix TS journey assertions. Historical TDD remains violated /
partially evidenced. R1's limitation proof correctly needed no contrived RED over
already-correct code. Preserve these facts separately from behavioral acceptance.

The two original feature findings and fixture correction are complete. The new
finding is a missed original shared-owner defect uncovered by correcting
cumulative review coverage, not an incomplete R2 fix, fix-induced regression or
new product expectation. The next bounded scope is hardware-state retention and
its proof at the shared owner. No SDK redesign or repetition of closed fixes is
warranted.

Skipped broad suites/builds, provider calls, host load, benchmarks and other
platform runs. Only Linux x86_64 runtime evidence is available. A real host did
not produce the populated hardware limitation; its public native read projection
is proven through the bounded fixture. No implementation, task, authority or Git
mutation was performed by this reviewer.
