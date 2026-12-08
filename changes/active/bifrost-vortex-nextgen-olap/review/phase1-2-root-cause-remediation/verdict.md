# Phase 1–2 root-cause remediation review

## Verdict and deliverables

**Proposal update after reference-system research:** the empty-grant/revocation
recommendation is withdrawn. The linked design now recommends reusing the
existing per-statement pinned cut and Scribe capture/revision boundary,
optimizing local acquisition and preserving remote capture. This requires an
explicit revision of original item 11's mechanism; it is not approved here.
The full benchmark and production acceptance outcomes remain mandatory. Later
independent cache/bulk source tracing also confirmed that the existing local
empty shortcut can omit a first small acknowledged writable batch; the design
and remediation section 5 include that lifecycle within FIND-R12-05. This
follow-up source evidence is distinct from the original immutable review and
does not create a new acceptance PASS.

Formal immutable-task acceptance: **BLOCKED**. A concurrently authored
`design/notes.md` appeared after the initial subject pin. The tracked diff and
all originally pinned untracked content remain byte-identical when that new
document and this review's output directory are excluded. Vortex is unchanged.
The skill requires a stable complete subject; this report does not convert
that changed subject into an acceptance PASS.

Technical reconciliation: **FIX_REQUIRED** for the settled source defects and
proof gaps; **SPEC_REVISION_REQUIRED** for the material distributed coherence
contract within `FIND-R12-05`. All eleven prior findings remain retained, with
correction and proof boundaries independently validated in
[findings-validation.md](findings-validation.md). No new finding ID is added.

The requested deliverable is
[phase1-2-R2-production-closure.md](phase1-2-R2-production-closure.md). It is a
correction proposal, not an unconditional implementation-ready packet while
the coherence decision remains open. The maintainer clarified that **no work
is deferred**: finding 05 must close inside this plan, and the overall plan
must deliver the full ClickBench and production-readiness outcome. The
follow-on [coherence design](../../design/distributed-persisted-only-proof.md)
develops that decision; it is a proposal, not a reviewed implementation or an
approved protocol. No production source, benchmark, commit, or push was made.

## Immutable subject and authority

Both reviewed candidates were `WORKING_TREE`, initially pinned in
[subject.json](subject.json):

| Repository | Base HEAD | Tracked diff SHA-256 | Initial untracked SHA-256 |
|---|---|---|---|
| Wyrd | `57448e8f80db17c5e0c61e89e9fab1d5166e1595` | `201597a37413453de7bd53ac739566bde1be859bf47e5b92b7ea8a7541a11336` | `b863834abb5c8c388860125dce07236ede943af1ca0332b2c31f561d21804ff6` |
| Vortex | `06d8267928d3e5f179d555926ede2752cb470acd` | `2988f67081187cc1abffd05fde830724086f1a5c62bfccb0c5fe3b7c24c9cacc` | `e669b1d8c03314048477c1d25ec2f4562e82bf976c0c9567f1a67ba5bebc2827` |

Repository roots are recorded in subject.json. Reviewers inspected cumulative
tracked diffs and the new source files directly. The supplied re-audit names
the same HEADs but omits its content hashes and intermediate candidate
snapshots; a precise prior-candidate delta/TDD sequence cannot be reconstructed.
No ancestry or patch correspondence is claimed. Other sibling dependency
repositories were not changed or independently reviewed by this task.

The governing phased contract is the structural plan and original remediation,
not the superseded older plans. They have no numbered approved revision;
this review uses the supplied revisions as the task contract and records their
content identity rather than inventing retroactive approval:

| Contract/source | SHA-256 at initial pin |
|---|---|
| `structural-plan.md` | `bf88f217f63e403f90b81dae157af18f667ffb485cb3d3b4af78c336a3ee555c` |
| `specs/phase1-2-remediation.md` | `63e2baccc5040b82f08d653c4a1a799f8d62959650c172119461a65e66357489` |
| `review/codex-phase1-2-reaudit.md` | `98b9973d1d8b04d62f3dfc430b7eab3faec1542f8b7e840622f129e930a77186` |
| Root `AGENTS.md` | `f90bb4c8a727da97b42c8ae5b206b1504224bbebd839483d377c35480985790a` |
| `architecture/bifrost-design.md` | `4ffec5eec2751bf2ff90f62865f7b6ce3ead799a51fc5256238ec0a19f920f30` |

Applicable authority also includes both repositories' root AGENTS, Wyrd
`changes/spec-driven-development.md`, implementation execution, maintainer
style, Rust guide, TESTING, and Bifrost architecture table/bulk,
planning/source authority, distributed execution, admission/memory and
resource/failure sections. No narrower AGENTS govern the assigned changed
source directories. The final design additions are review outputs/proposals
written after source validation; they do not alter reviewed source identity or
approve new behavior.

## Independent boundary assignments

| Reviewer | Assigned boundary and report |
|---|---|
| `bulk_review` | Allocation aliases, preallocation, Vortex retention, run/cursor residency, worker cleanup, sorted rollover and bulk fixtures; [bulk report](task-review-bulk.md). |
| `cache_review` | Shared cache representation, identity/reservations, cancellation, FlatDict consumers and real prepared metadata; [cache report](task-review-cache.md). |
| `layout_dispatch_review` | Primary remaining requirement/repository coverage: compression and dictionary representation, distributed proof, parity/type/geometry/custom-time evidence, dispatch/profile/authority wrappers and rustdoc; [behavior report](task-review-behavior.md). |
| `ponytail_rev` | Fresh validation of every finding, requirement coverage, specialist sufficiency, added evidence within existing findings and contract ambiguity; [validation](findings-validation.md). |
| `packet_reader` | Independent comprehension pass over agreement and proposed task, without source or author conversation; returned explanations/limits and checked the changed distributed-decision wording. No additional durable report required. |

Bulk and cache reviewers provide the materially required lifecycle,
concurrency and persistent-data expertise; the primary covers remaining
repository and dispatch rules. Separate vote-only repo/maintainer/security
reviewers would repeat those bounded assignments. No public authentication
change is implemented here. Root orchestrated and authored the proposed packet;
it did not substitute for independent discovery or validate its own findings.

## Reconciled coverage matrix

`FAIL` means an implementation or proof obligation is unmet, not necessarily
that every underlying production behavior is wrong. Runtime claims without
candidate-bound execution remain unaccepted. Implementation and assertion
locations below are expanded in the validation report; file locations are
navigation references, not proof of execution.

| Existing requirement | Implementation / assertion evidence | Result and retained findings |
|---|---|---|
| Original 1, V2 front-code parity | Vortex dict lowering; Wyrd edition tests at 707–752 cover projection/equality/LIKE, not SDK/ORDER BY | FAIL evidence; 10 |
| Original 2, retained bulk reservations | `bulk/writer.rs:283,769–829`; IPC split at 96–100; Vortex queue at writer 709–730 | FAIL; 01/09 |
| Original 3, merge-worker settlement | Guard join/Drop at `bulk/writer.rs:372–404`; sibling completion assertions at 1459–1511 | UNRESOLVED execution; structural closure carried |
| Original 4, immutable cache and FlatDict use | `vortex_scan.rs:292,338–356`; `range_cache.rs:1788–1811` | FAIL; 02/03 |
| Original 5, bounded admission/cancellation | In-flight/reconciliation machinery exists; production wrappers at `file_cache.rs:1327` omit token, wait at 693 | FAIL; 04; existing admission assertions reusable, execution absent |
| Original 6, bounded merge residency | Lazy frontier/cursor release exist; aliases, keys and decode bound remain wrong in `cluster_sort.rs` | FAIL; 01 |
| Original 7, two layers and win gates | Vortex Flat pooled wrapper exists; V1/V2 unwrap after raw cache; cascade 441–446 gates Pco only | FAIL; 02/06 |
| Original 8, exact slice admission | Vortex dict writer 189,400–411,484 implements exact/fallback path; boundary/prefix/rejected-output assertions absent | FAIL evidence; 10 |
| Original 9, uniform parent-row geometry | Time strategy corrected; edition tests 422/584 compare N+1 offsets to N parents | FAIL proof; 10 |
| Original 10 / Phase 1 prepared metadata | Persisted i128 exists; prepared builder at `vortex_scan.rs:1502,1608–1618` omits real zones/bounds and field identity | FAIL; 07 |
| Original 11, distributed persisted-only proof | Tail default epoch 102–110 + server 289–308 preserve local-only condition; synthetic test has no producer revocation | FAIL; 05; material coherence decision required inside this plan |
| Original 12, equal-key boundaries | Writer 688–750 and server journey physical order/disjointness at 2037 | UNRESOLVED execution; structural closure carried, fix setup under 09 |
| Original 13, warm dispatch | Optional profile/lane/frame paths exist; focused disabled/eligible/pending assertions absent | FAIL evidence; 10 |
| Original 14, rustdoc | Original named omissions repaired; new helpers at tail 273/283 and edition 227 remain undocumented | FAIL; 11 |
| Phase 2 code/type/custom-time contract | Codes shrink to U8/U16; complex fixture checks primitives/layout IDs; bulk fixtures use `time_column: None` | FAIL; 08/10 |
| Phase 1/2 performance and integrated execution gates | No current candidate-bound result supplied or run here | UNRESOLVED; not a new finding under prior explicit execution deferral |

The validator rejected adding a separate profiling defect: original item 13
explicitly authorizes disabled allocation avoidance; installed production
recorders still enable emission. The packet instead requires proof that
enabled terminal emission and authority/terminal safety survive the bypass.

## Convergence and next boundary

This review does not establish an exact count of failed implementation rounds.
The supplied original packet and re-audit do establish incomplete repeated
closure. Most remaining defects are incomplete original fixes; invalid new
fixtures are repair-induced proof regressions; U32 code drift is a missed
original obligation. There is no need to add new product expectations to
retain the eleven findings. Source cannot establish agents' intent.

The common failures are substituting logical wrapper lifetime for physical
retention, insertion for consumption, token comparison for producer coherence,
and nearby assertions for the required consumer path. The next bounded scope
is one correction at each existing owner carried through its actual consumers,
with retained-peak and real-file/SDK evidence. Retain source-backed worker
cleanup and sorted rollover rather than restart them. Settle the distributed
transition contract within the current plan; normal discovery is not its final
substitute. No Phase 3 progression is authorized.

## Verification and process limits

Behavioral verification: source defects and missing assertions independently
validated; compilation, runtime functional behavior, performance, and final
production readiness are not established. The source-visible fixture errors
remain defects even though Gate 1 execution was deferred. No tests, builds,
benchmarks or profiles were run. This task adds no mandatory benchmark gate.
Existing final acceptance measurements are retained, not waived.

TDD compliance: unestablished; no historical RED is claimed and no historical
violation is manufactured from missing records. Compilation/setup errors are
not behavioral RED. Correct existing behavior needs no production churn to
recreate history.

Before a later immutable acceptance review, pin its current complete subject,
include both repository identities and actual execution evidence, and include
the approved coherence contract. The current packet supplies the correction
and proof proposal; it does not implement, approve, merge, push or deploy it.
