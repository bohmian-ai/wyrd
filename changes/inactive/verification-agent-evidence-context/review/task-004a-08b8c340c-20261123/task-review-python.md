# TASK-004A Python specialist review

Subject: base `10d1d8e3a8d27650892d54aec05251efc1f4dac0`, candidate `08b8c340c4d278359625eecea382fe30f609d76d`. Approved working specification revision 10 and frozen authority in subject.md govern. Findings below are proposals for independent validation. No source or authority changes, builds, or journey reruns were performed.

## Coverage

| Boundary | Source and assertions inspected | Assessment |
| --- | --- | --- |
| Canonical contracts and six layers | `wyrd-spec/src/experiment.rs:462–490,982–1120`; shared-client reexports; SDK `src/experiment.rs` wrappers and registration; `src/lib.rs:123–125`; public experiment imports and matching `__all__`; authored native/public stubs; public export test and journeys | Structurally conforms; no PyO3 added to wyrd-spec. Stub-only input aliases remain outside runtime exports as task permits. |
| RunRecord/RunSummary | PyRunSummary wraps canonical RunSummary; PyRunRecord::project:955 creates a real PyO3 subclass with summary as base; get_run:1663 projects directly | Journey asserts exact record identity, inheritance, attributes, CardRef, signed int64 bounds, parameter tags/scalar identity, UTC datetimes, optional None and empty collections. No generic full-record JSON roundtrip remains. |
| Nested records and pages | Native MetricPoint, ExperimentSource, RunCardAssociation, RunArtifact, RunTableOutput, HardwareRecording; PyPage::project:1018 and GenericAlias | Journeys assert source roundtrip, Card roles/context, artifact history/current status, native table output with pending/terminal counts, Page item types/cursor/completeness, and end RunSummary. Limitation values lack runtime proof; see PY-2. |
| Handle/lifetime/IO | PyExperimentRun:1094, queue, finish, context protocol, end; shared-client ExperimentRun::end:1078 and Drop:582; trace::block_on:93–127 | Public class is native; enter returns self. Option ownership and status cache bridge the consuming shared handle, not a second durable lifecycle. Runtime IO detaches GIL through existing wyrd-runtime bridge; queue blocking_read also detaches. No added runtime or blocking destructor. |
| Failure and recovery | Seven integration journeys, especially tests beginning at lines 381,411,462,474 | Actual assertions cover success, original application error, KeyboardInterrupt→killed, cleanup error note, cleanup-only failure, explicit end inside context, failed drain leaving remote running/pending, sequential resume, interpreter exit, sampler and queryable hardware rows. Source additionally classifies asyncio.CancelledError; this subclass itself is not separately executed. |
| Conversion/declaration owners | `_run.py` deletion; conversion-only `_convert.py`; Bifrost `_batch_ipc` reuse; existing Cards declaration owner; shared log methods | Publication journey exercises Matplotlib/pandas/polars/Arrow and Card holders. PyResult preserves helper TypeError; edge converts shared errors. Helper owns no queue/status/sampler/transport. PY-1 identifies moved Mapping normalization regression. |
| Consumers, annotations and evidence | Authored signatures; public export test:140–163; guide journey; examples/track-an-experiment/train.py; task method trace | Native return and generic Page signatures match inspected results. Task records py:lints/typecheck, export tests and seven journeys. Assertions were inspected; these recorded executions were not independently rerun here. Primary owns overall evidence/TDD reconciliation. |

## PY-1 — REGRESSION: supported Mapping inputs lose normalization

Authority: specification revision 10 public start signature promises `labels: Mapping[str, str] | None`; TASK-004A preserves supported input conveniences while replacing the facade. SDK AGENTS requires native/runtime/stub agreement. This is a supported-use regression, not new input flexibility.

Location: `sdks/wyrd-sdk-python/src/experiment.rs:74–94`, particularly nested conversion at 88, used by start_run:1605. Authored `_wyrd/experiment.pyi:738–746` retains Mapping labels. `wyrd-utils/src/py.rs:196–213` only recognizes PyDict as a map and stringifies other objects. At the base, `_run.py` explicitly forwarded `dict(labels)`.

Starting condition/trigger: a scientist calls `start_run(..., labels=MappingProxyType({'team':'growth'}))`, an ordinary read-only Python Mapping accepted by the public signature and old facade.

Expected: start through the shared client with the same labels as a dict. Actual: nested labels become a JSON string; StartOptions.labels rejects them as `WYRD_EXPERIMENT_422_INVALID_INPUT`, before connection or start IO.

The parent coordinated this bounded no-build reproduction against the installed native extension:

```sh
mise exec -C sdks/wyrd-sdk-python -- uv run python - <<'PY'
from types import MappingProxyType
from wyrd import WyrdError, experiment
from wyrd._wyrd import experiment as native
print('native_identity', experiment.ExperimentRun is native.ExperimentRun,
      hasattr(native, 'ParameterValue'), issubclass(native.RunRecord, native.RunSummary))
try:
    experiment.start_run('mapping-regression', labels=MappingProxyType({'team':'growth'}))
except WyrdError as error:
    print('mapping_error', error.code)
    print('mapping_rejection', 'expected a map' in error.message)
PY
```

Observed exit 0: `native_identity True True True`; `mapping_error WYRD_EXPERIMENT_422_INVALID_INPUT`; `mapping_rejection True`. Source places this decode before native(client)/connect, so no server/provider request or credential inspection was involved.

Sibling affected input established by source: `log_table(layout=...)` retains `PhysicalLayout | Mapping[str, Any]` in the authored public signature. Base `_run.py` forwarded `dict(layout)`; current `src/experiment.rs:1463–1466` calls decode/pyobject_to_json directly, which similarly stringifies non-dict Mapping before PhysicalLayoutWire deserialization. The analogous `set_labels` move removed explicit `dict(labels)` too; review the native BTreeMap extraction behavior when correcting this boundary rather than assuming it accepts every Mapping. No extra runtime claim about that extractor is made here.

Smallest correction: retain supported Mapping normalization at the native Python input boundary, without changing shared durable contracts or restoring a forwarding facade. Add a focused public SDK journey with non-dict Mapping start labels and readback; cover the table layout normalization if fixed alongside it. Preserve unknown-field and invalid-value refusals. This correction concerns normalizing promised map arguments, not broadening arbitrary JSON serialization.

## PY-2 — EVIDENCE_GAP: a nested HardwareLimitation value is never exercised

Authority/materiality: public read appendix requires typed producer/measurement/reason/time limitation records, optional producer, and aware Python times. TASK-004A Python final shape entries 2–3 explicitly names HardwareLimitation among real native result classes and typed nested entries. The task's acceptance entry 1 acknowledges this class has only registration/stub/export coverage on this host. This is the one required nested result class with no actual runtime value assertion; this proposal does not demand exhaustive getter tests.

Location: `src/experiment.rs:643–718` (HardwareLimitation and HardwareRecording.limitations); `tests/integration/test_experiment_tracking.py:474–502`; task entry 1 limitations. Export tests establish the class exists; ordinary journeys inspect empty limitation collections or hardware measurement names. They never establish that a returned limitation is that native class or that its fields preserve data and aware datetime.

Expected scenario: a Run read contains a stored limitation and exposes HardwareLimitation with exact producer/measurement/reason/time semantics. Missing proof: no executable assertion instantiates or reads such a result. Source appears correct; this is not a claim of broken implementation.

Smallest correction: deterministic bounded limitation read data through an appropriate existing test seam, exercising the public Python read projection and asserting class identity, actual field values, optional producer and aware observed_at. Retain the ordinary real hardware journey. No synthetic host load, platform-specific failure, benchmark, durable API or sampling implementation change is required solely to obtain data for this projection proof. Validator should reject this proposal if existing applicable execution evidence supplies the missing value-level assertion.

## Inherited lifecycle point for reconciliation

REQ-002 says same-status repeated end is idempotent and a different terminal status conflicts. Current Python finish takes the shared Option and every later end returns RUN_CLOSED; the baseline native consuming handle already did so. The task describes the handle closing after end and context skipping an already-ended owner. Primary/validator should reconcile whether REQ-002 addresses server replay or repeated calls on the same consumed SDK handle. These journeys do not test repeated end. This point is not a proposed additional retained implementation finding and does not justify adding another lifecycle cache without settling the interpretation.

## Verification limits

Only the no-build reproduction above ran independently in this specialist pass. Recorded journey/typing/export/gate outcomes were inspected as implementation evidence, not rerun. Linux x86_64 is the only recorded platform. No unrelated SDK audit, benchmark, full gate, production edit or commit was performed. Suggested scoped outcome: FIX_REQUIRED if PY-1 or PY-2 survives independent validation.
