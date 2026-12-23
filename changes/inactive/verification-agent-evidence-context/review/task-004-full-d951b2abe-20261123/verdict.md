# TASK-004 full implementation review

**Behavioral verdict: FIX_REQUIRED.** Independent validation retains seven
blocking findings. Passing experiment journeys do not cover these approved
inputs, retrieval operations, or lifecycle branches. **TDD: VIOLATED**, recorded
separately; remediation does not require retrospective RED or production churn.

## Immutable subject and authority

- Repository: `/home/thorrester/Documents/GitHub/wyrd-worktrees/verdict-response-mapping`.
- Base: `cebcf868973965e9d22880b7dfc973dd32711fcb`.
- Candidate: `d951b2abe590bd1cb81a956d6ac4d2b21c669fe3`.
- Scope: the complete original TASK-004 implementation, including TASK-004A/R1/R2
  corrections in the supplied range. Earlier task reviews were not acceptance
  inputs and no prior findings were carried forward.
- Actual range: 13 commits, 50 files, +9147/−155. The request's commit-count typo
  does not change the explicit immutable subject. Reviewers inspected git log
  and the actual base-to-candidate diff.
- Contract: `SPEC-verification-agent-evidence-context`, approved current revision
  11, with TASK-004's revision-10 assignment REQ-001–009 and public tracking and
  hardware appendices. Candidate-tracked spec is revision 9. Working authority
  revisions retain these assignments; the revision-11 external smoke belongs to
  TASK-008. The working projection clarification and TASK-004A supply the
  maintainer-directed native Python/structural TypeScript contract.
- Task: `../../tasks/TASK-004-experiment-recording-sdks.md`, all five scenarios;
  committed TASK-004A records supply implementation evidence, not a narrower
  replacement acceptance scope.
- Governing owners: root and applicable SDK/docs AGENTS; spec-driven development;
  TESTING; maintainer style and relevant agent-doc guides; architecture
  `wyrd-design.md` Experiment/Artifact and recording contracts,
  `bifrost-design.md` tracking/durability contracts, and security permission and
  current-authority contracts.

Reviewed source remained at the candidate. Existing working architecture and
change-packet edits were preserved and excluded from its implementation diff.
Authority blob identities at review: spec
`c32116cb83a0008711dc545a780f0b9f182dbfdb`, TASK-004
`5cd946bfe4eee3c673e5b8ad9354076b01114fe1`, security posture
`d3e040de56a07cb634707bd0d3bb93539c12e9a4`.

## Independent assignments

| Reviewer | Concrete responsibility | Report |
|---|---|---|
| behavior-rev | All original requirements/scenarios, Rust journeys, docs/examples, cross-task seams and unassigned rules | [Primary](task-review-behavior.md) |
| Python specialist | Native inputs/reads, exports/stubs, managed exceptions/cancellation and Python lifetime | [Python](task-review-python.md) |
| TypeScript specialist | Native/public projection, bigint/JSON/optionality, Arrow boundary, callback cleanup and Node lifetime | [TypeScript](task-review-typescript.md) |
| Shared invariant/maintainer specialist | Publication/retry, sampler/writer handoff and shutdown, owner/dependency reuse and added waits | [Shared client](task-review-shared.md) |
| ponytail-rev | Fresh independent coverage, proof and finding validation across all selected reports | [Validation](findings-validation.md) |
| Focused independent reader | Validator-discovered portable table/schema obligation | [Table inputs](task-review-table-inputs.md) |
| Reactivated Python specialist | Separate source check of validator-discovered repeated public-handle end | [Repeated end](task-review-repeat-end.md) |

Python/TypeScript specialists are necessary for runtime lifetime and value
boundaries; shared review combines invariant and maintainability expertise at
the single changed owner. A separate SQL/security/domain reviewer was omitted:
this range adds no durable SQL, tenant capability, credential, or permission
owner; the primary/shared reviewers traced reuse of existing authorized resource
owners. A separate process-recovery reviewer was omitted because there is no new
server recovery topology; shared review owns local sampler/delivery failure and
publication recovery. The validator independently checked these assignments.
CodeGraph was consulted before source tracing; targeted source reads filled
omitted or unrelated graph results. Root orchestrated and wrote the verdict;
it did not act as discovery reviewer or validate findings.

## Reconciled acceptance matrix

Locations below are repository-relative. Detailed assertions, commands and
source traces are in the linked reports. FAIL applies to the identified branch,
not to every behavior covered by a requirement.

| Requirement / task scenarios | Implementation, assertions and execution | Result |
|---|---|---|
| REQ-001; 1/4: identity, independent Runs, parent and sequential resume | Shared `experiments/mod.rs` start/resume; Rust `experiment_tracking::{trial_records_and_reads_back,trials_are_independent_and_parents_are_explicit,stopped_trial_resumes_and_ends_once}` assert exact identities, parents and accepted history. Fresh real-server Rust run passes; Python/TS managed/resume journeys pass. | PASS |
| REQ-002; 1/4: normal/error/cancel/explicit completion and replay | Shared consuming end, Python native context methods, TS withRun; actual journey assertions preserve original errors, failed-drain running state, killed cancellation, early explicit completion and child exit. Python/TS repeated public-handle end fails locally despite server replay support: FIND-TASK-004-7. | FAIL |
| REQ-003; 1: values and supported normalization | Shared validation/native classes and actual SDK assertions cover scalar/JSON separation, signed64 edges, unknown fields and competing options. Python read-only recording mappings fail before enqueue: FIND-TASK-004-2. | FAIL |
| REQ-004; 1/3/4: immutability/retries/snapshot history | Shared writer and publication reservations; Rust refused-records, stopped/resume and refused-association journeys assert unchanged history, exact recoverable reference and no new version on attach retry. Fresh Rust run passes; Python/TS snapshot histories and failed-drain assertions pass. | PASS |
| REQ-005; 1/4/5: delivery, final drain and honest recording state | Rust running-readability/bounded-query/revised-facts journeys pass, as do delivery-fault/resume assertions. Hardware final enqueue silently drops at accepted queue capacity: FIND-TASK-004-5, shared with REQ-008. | FAIL |
| REQ-006; 2/3: publication and supported table/plot inputs | Shared `publish.rs`, native table owner and real publication journeys prove ordinary exact Cards, text/JSON/files/directories, image bytes, snapshots, typed nulls, layout and destination reuse. TS multi-batch Table fails (3); Rust/TS plot-file input is absent (4); portable TableData is absent across SDKs (6). | FAIL |
| REQ-007; 1–3: read/search/correlation/download | Native Python records and TS lossless overlays, Rust bounded/search/relational/tenant journeys, native limitation and TS boundary/type fixtures cover implemented reads. Required tracking download operation absent across SDKs: FIND-TASK-004-1. | FAIL |
| REQ-008; 5: hardware fields, baseline, limitations, disable/resume/stop | Shared `hardware.rs`, exact sampler/unit tests and real SDK hardware journeys cover ordinary observations, metadata, separate storage, disabled state and resume. Independently reproduced saturated final sample loss has no recorded limitation: FIND-TASK-004-5. | FAIL |
| REQ-009; 2/5: storage/query ownership and completeness | Predecessor Bifrost/table-output core is reused; Rust revised-facts/table/bounded queries and Python/TS SQL readback assert actual typed values and output counts. No SDK durable store or new server storage owner. | PASS |
| Docs/examples, generated/native projections, owner rules | Tested public guide files, native exports/stubs, TS type fixture and schema/generator paths inspected. Current and recorded checks support conforming projections; no separate blocking rule defect retained beyond validated findings. | PASS within verification limits below |

## Retained findings and handoff

The authoritative details and validation decisions appear once in
[findings-validation.md](findings-validation.md). Retained IDs:

1. FIND-TASK-004-1 — tracking Artifact download missing across SDKs.
2. FIND-TASK-004-2 — Python supported recording Mapping inputs rejected.
3. FIND-TASK-004-3 — TypeScript multi-batch Arrow Table rejected.
4. FIND-TASK-004-4 — Rust/TypeScript plot-file input missing.
5. FIND-TASK-004-5 — saturated final hardware sample lost without recorded limitation.
6. FIND-TASK-004-6 — portable table input missing across SDKs.
7. FIND-TASK-004-7 — repeated same-status Python/TypeScript handle end fails.

One cohesive remediation:
[TASK-004-R1-complete-recording-contract.md](TASK-004-R1-complete-recording-contract.md).
No implementation, merge, commit, push, deployment or automatic next review is
initiated. This is a first full review, so earlier TASK-004A rounds do not imply
unsuccessful full TASK-004 remediation or a convergence limit.

## Verification and limits

- Fresh Rust experiment journeys: **19/19**, actual SDK → server → repository
  Postgres, nextest `00e9f40c-6d31-45ae-b69b-9b88189e5dec`.
- Fresh TypeScript experiment journeys: **7/7**, actual SDK/server/Postgres;
  boundary fixture **1/1**, and TypeScript compilation passes.
- Fresh shared-client unit slice: **16/16**; additional exact named selectors
  **8/8**, nextest `af68f22a-4aaf-4d0e-a5d9-4855d6a116c6` and
  `730da4e9-bdd2-444b-ab8f-ef1887f771be`.
- Fresh Python focused native-read/export selection: **3 passed**, 33 deselected.
  The seven Python real-server journey assertions and recorded executions were
  inspected; the full Python journey was not rerun during this review.
- Reviewers/validator independently reproduced Mapping rejection and hardware
  saturation at the real native boundary; TS representation probes checked actual
  wrapper IPC/path conversion. These transport fixtures are not server readback
  substitutes. Structural missing APIs and the repeated-end path were traced in
  source. Exact execution/probe details are in the reports.
- Original fmt/lint/type/codegen/napi/pack and guide execution results remain
  recorded implementation evidence; broad gates, package rebuilds and generation
  were not rerun. Original temporary logs were unavailable; fresh executions are
  distinguished above. Existing built native modules were used for SDK probes.
- Only Linux x86_64 ran. TASK-004 records maintainer acceptance of reused portable
  sampling without separate macOS arm64/Linux arm64 runs; no parity execution is
  claimed. Populated native hardware limitations use a fixture, not an induced
  real-host limitation.
- Shared review audited added publication, blocking-work dispatch and shutdown
  waits. No verification/gateway/Oracle/Scribe hot handler gains a wait; existing
  resource owners retain permission, upload and ingest boundaries. No benchmark
  or synthetic host load was authorized or run.

TDD remains **VIOLATED**: initial Python/TS wrapper RED was followed by grouped
scenario implementation, and some TASK-004A TS assertions followed fixes. The R1
limitation fixture passed on already-correct code and is verification-only, not a
manufactured RED. These historical facts remain even after behavioral repair.
