# TASK-005-R1 domain review

Subject: prior candidate `b4e1ed3632c8190681773f67fa1d6f3e615e316b` to
candidate `2461eb4c8bd63fa960c3633ee1ce826a5a5cd581`. The direct diff includes
all seven remediation commits, including `1c6ea93bf`. Cumulative original base:
`512b8cbbab58d2043be9fb2c37a1506756d6d189`.

Scope: prior FIND-TASK-005-6 through -8, material new external-source admission,
dynamic citation custody and affected durable consumers. I read the prior
validation and remediation, the original task at candidate HEAD, relevant
committed requirements and architecture, current workflow and contributor rules,
actual source/test assertions and the diff. CodeGraph preceded code tracing.
Unchanged transfer/authorization findings retain their prior evidence.

The reviewed committed spec is revision 9, the task labels itself revision 10,
and the unrelated working-tree spec is newer. The original review's governing
maintainer decisions persist: Agent-only tools, accepted authority through the
run deadline and next-run grant revocation. No proposed finding demands a new
surface or mid-run grant refresh. No production source was changed; no tests
were rerun in this review. HEAD remained pinned at report completion.

## Closure and affected-boundary evidence

| Prior finding / boundary | Source and assertion evidence | Assessment |
| --- | --- | --- |
| FIND-6 source admission | `HostedTools::open` builds a fresh Invocation and ExternalFiles map at tools.rs261–275. `remote` authorizes the exact external tool, calls the pinned registered Mcp under the accepted tenant, then admits embedded resources with exact Mcp/tool/URI/size/digest at 878–932 and 1804–1843. `open` resolves a handle only from that Invocation's map at 688–705. | Missing external-source implementation is corrected; required cross-tenant negative proof remains below. |
| FIND-6 actual bounded content | Registered-server Python journey3023–3063 obtains report.csv as an embedded resource, asserts exact provenance/digest, proves fetch alone sends no file bytes, then opens the projected score column and observes cells in the provider request. Later-run reuse3065–3076 refuses `external_source` without cells. Unit test2029 onwards proves another map cannot resolve the handle and bytes remain charged. | Positive/foreign-run proof credible; no cross-tenant hosted proof supplied. Structural isolation is supported; no leakage defect alleged. |
| FIND-7 text citations | `open` invokes cite_units for native exact-original Text content; consume admits the exact Artifact/file into the execution map, references are scoped to the attempt, resolve_references converts them to canonical slots/locators, and CheckOutput.consumed widens only issued-reference reachability. TenantEvidence::validate rereads the original. Python journey2192–2310 asserts accepted CSV text line, expired/invented/unopened refusal, and an old reference retaining the original after scratch overwrite. | Substantial closure for text, but image/table citation delivery and durable mapping remain incomplete. |
| FIND-7 engine outcome | engine.rs942–961 merges consumed declarations into returned outcome.evidence. Slot generation avoids pinned and declared names, and same exact original reuses its slot. | Runtime engine outcome supports the source mapping. Direct service discards it before persistence; see DOMAIN-R1-2. |
| FIND-8 retention/limitations | Before scratch overwrite, text references validate by rereading the durable original; overwrite removes original mapping/new references and returns COPY_UNRETAINED. External open returns EXTERNAL_UNRETAINED. Python2301–2310 asserts original identity, limitation/ref absence after overwrite and acceptance of the earlier reference;3057–3058 asserts external lifetime limitation. | The previous evidence gap closes for that bounded custody/limitation scenario. Actual compaction remains TASK-007. Durable citation custody is separately incomplete under FIND-7. |
| Preserved tenant/credentials/download path | Acquisition still uses exact tool permission and registered transport; native originals use audited Card read. No new URL fetch or secret owner; earlier verified staging/no-clobber cleanup paths remain unaffected. | Prior passing evidence carried forward. |

## Proposals for fresh validation

### DOMAIN-R1-1 — remaining FIND-TASK-005-7, MISSING: image/table opens issue no citation

Authority: REQ-015 returns actual pixels/ordered cells with exact locations and
citations; approved Artifact tool design, “Approved open input and output,”
requires server-issued references and names visual plots and selected rows in
the observable journey. R1 item 7 requires consumed exact-source citation
acceptance. This is the original finding's consumer seam, not new scope.

Location: hosted/tools.rs774–776 and803–828; registry/inspection.rs346–390;
vala-verify blocks/agent.rs497–503 and789–817, citation_review908–978.

Starting condition/trigger: a named-Verdict, citation-required check discovers
a previous Run's PNG/PDF/TIFF plot or opens CSV/XLSX cells with table selection,
and bases its judgment on that returned image/table.

Expected: it can cite the consumed image/page/region/table selection through
the same exact-source citation owner; an unopened/invented source remains
refused.

Actual: `open` only calls cite_units for
`(Some(original), OpenedContent::Text(text))`. Image/Table content has no
reference field and invokes neither reference issuance nor consume. The Agent
is nevertheless switched to reference-based verdicts whenever it declares
ArtifactsOpen. There is therefore no issued reference for the image/cells it
actually consumed. A different text open is a different consumption path and
does not establish a citation to the selected plot/table. The new judge test
selects CSV as text at Python2223; it does not cover either failing variant.

Consequence: the central “see plot/read cells and support judgment with exact
evidence” journey remains unavailable for the visual/tabular readers even
though those formats now render successfully.

Smallest correction: issue consumed-selection references at the existing
open/evidence/citation owner for image and table results, with appropriate
existing locators and native original identity. Extend the real citation-required
journey to visual and ordered-cell selections, verify accepted exact consumed
locations, and keep unopened/foreign/invented references refused. Do not create
a parallel citation system.

Independent focused check requested by root for the validator's proposal:
**CONFIRMED** against the caller-to-result consumer trace above.

### DOMAIN-R1-2 — remaining FIND-TASK-005-7, MISSING: direct result loses consumed slot identity

Authority: REQ-015 exact source identity/citations, REQ-016 retained references;
approved Artifact tool design line53 requires hosted verifiers to record
dynamically consumed sources in existing custody with original locators.
R1#7 calls for existing evidence admission/citation ownership, not merely
ephemeral validation. Existing source recording is an approved requirement;
this proposal does not mandate a particular new field or schema.

Location: `components/verification/service.rs:746–753`;
`verification/results.rs:181–189`; `blocks/tools.rs:941–948,995–997`;
`blocks/engine.rs:942–961`; TASK-005215–219 acknowledges the loss.

Starting condition/trigger: a direct verification check opens dynamically
discovered native evidence, issues a `consumed_<n>` reference and returns an
accepted citation. A later reader inspects the recorded verification to resolve
that citation to its exact original.

Expected: recorded source custody preserves the association between the
accepted consumed slot and original Card/file, so the stored citation remains
an exact resolvable source reference.

Actual: the engine does merge the association into outcome.evidence, but
run_direct filters evidence to target.spec.inputs before staging; dynamic
consumed slots are necessarily absent from those declared inputs. StoredOutput
holds requirements/steps and intentionally omits evidence. ToolCallRecord keeps
arguments plus output digest/size, not returned reference-to-slot bindings.
An artifacts.open argument may identify a Card/path, but it does not say which
consumed_<n> the accepted citation names. Multiple files, repeated opens and
existing declared names prevent treating the argument log as an authoritative
slot mapping. The new journey only inspects the immediate RequirementResult;
it never reads details() to resolve the accepted consumed citation.

Consequence: a successful accepted citation can become a bare execution-local
slot name in the durable verification record. The maintainer-reported risk is
real; recording argument identity elsewhere does not preserve the association
the citation requires.

Smallest correction: preserve the consumed-slot/original association through
the existing result/input custody recording and read owners. Choose the
smallest existing-owner representation consistent with repository authority;
this review does not prescribe storing it as a new result field. A focused
direct verify → recorded details/readback journey must resolve accepted
consumed citations to exact original Card/file after completion and scratch
cleanup. Keep declared inputs, source authority and existing attachment behavior
unchanged unless an actually affected shared-owner correction requires it.

The implementer's unconfirmed question is not treated as approval for a new
contract. The requirement to retain exact source identity already exists. If
the only viable correction would change a separately locked persisted contract,
route that concrete contract conflict for approval rather than accepting loss
as closure or inventing a new field in review.

### DOMAIN-R1-3 — remaining FIND-TASK-005-6, EVIDENCE_GAP: cross-tenant handle refusal not exercised

Authority: REQ-015 invocation/tenant-bound external source; R1#6 explicitly
requires foreign tenant/invocation handles to return no bytes. Root AGENTS and
TESTING require the negative user-visible journey at the shipped boundary.

Location: Python test_verifier_building_blocks.py3023–3076; TASK-005 scenario6
R1 limitation; tools.rs261–275 and688–705.

Starting condition/trigger: tenant A obtains an external embedded-resource
handle; an Agent admitted under tenant B attempts artifacts.open using A's
handle.

Expected proof: the actual hosted B execution receives a source refusal and
neither selected bytes nor cells/media reach B's model.

Available proof: a later run in the same tenant is refused; isolated in-process
maps resolve only their own handles. Fresh per-Invocation ownership is strong
structural evidence and no cross-tenant leak was found. However neither test
drives the required second tenant through registered hosted execution, so it
does not prove tenant selection/wiring and refusal at the real consumer seam.
The implementation explicitly records that omission.

Smallest correction: extend the existing registered-server journey with two
real tenant contexts and the foreign-handle open; assert refusal plus no model
content delivery. No production changes are justified solely by this proof gap.
Preserve existing acquisition permission and same-attempt positive selection.

## Verification handoff

These are source/assertion and implementation-record assessments. I did not
run Cargo, Python or broad checks, so no new runtime result is claimed.
Recorded 21 artifact Python journeys, hosted/loader/vala and integration results
support passing rows only. No historical RED or benchmark is requested.

The narrow existing Python registered-server and citation-required journeys
own the proposed closure checks. Run each affected actual node ID through the
existing Postgres wrapper and py:setup; use affected Rust owner tests only for
pure reference/mapping logic, not as a substitute for the real persisted or
cross-tenant journeys. Apply normal changed Rust/Python/contract/documentation
checks. Fresh validator must reconcile these proposals and preserve stable
finding IDs; the report itself is not the final verdict.
