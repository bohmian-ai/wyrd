# TASK-005-R2 domain boundary review

Reviewed subject: the user-requested uncommitted candidate on
`2461eb4c8bd63fa960c3633ee1ce826a5a5cd581`. Root records the frozen relevant
file-set fingerprint as
`60c579e6df0c5b59c2c95ee054a083b6facead217980ded9f3f7b6f401816edd`.
Read the actual worktree diff, working TASK-005 execution evidence and both new
`recorded-desk{,-check}.yaml` fixtures. No reviewed implementation was changed.

Scope: closure of FIND-TASK-005-6 and FIND-TASK-005-7, external-handle tenancy,
issued citations and source locators, dynamically recorded evidence through
direct/queued writers and shared readback, historical outputs, and source
format agreement. Memory/result-byte accounting belongs to the invariant
specialist and fresh validator.

Authority: original committed approved specification revision 9 REQ-013 and
REQ-015–016, original task/revised R2 assignment labelled revision 10, and the
explicit 2026-11-26 maintainer approval to persist original mappings for both
consumed and engine-created attachment slots. The separately dirty newer spec
does not silently change this bounded review. Agent-only tools and accepted
authority through the deadline/next-run grant revocation remain settled.

Read prior validation and revised remediation, root/nested contributor rules,
testing/workflow/maintainer references and relevant Artifact inspection,
retained visibility and exact-source/citation architecture. CodeGraph preceded
source tracing. Existing unrelated download/CI/format proof is carried forward;
this is not a new full task discovery pass.

## Boundary assessment

| Existing finding / affected seam | Source and actual assertions inspected | Assessment |
| --- | --- | --- |
| FIND-6 foreign-tenant hosted refusal | `test_a_reviewer_consumes_an_external_run_through_its_registered_server` now bootstraps tenant B through the real test server, configures B's own gateway and registered Mcp/Verifier, then runs B's actual hosted Agent with tenant A's admitted file handle. Assertions at Python3203–3234 check `external_source`, verify B's model was asked, and exclude cells/text markers and image media from all resulting requests. Existing same-attempt positive selection and later-run refusal remain. | The expressly missing second-tenant journey is supplied. No production change was necessary or claimed. FIND-6 closes at this boundary. |
| FIND-7 image/table reference issuance | `Invocation::open` at tools.rs777–782 invokes the common `cite` for any exact original. `cite` at 812–849 collects Image.reference, each TableRow.reference or TextUnit.reference and issues the matching selected locators through the same workspace/EvidenceReferences owner. The new saved-citation journey opens actual plot pixels and ordered CSV cells and accepts region/line citations. | The former text-only issuance cause is corrected. No parallel reference owner was added. |
| Exact selected source/consumption | Loader CSV records now use their physical starting line (`csv::Position::line`), including a multiline-record unit fixture; image selection keeps source page/crop; XLSX rows keep workbook sheet pointer. References resolve into the existing consumed slot of the exact original. Native source authorization and original matching precede issuance. External and changed scratch originals remain explicitly unretained/uncitable. | Exact source identity and supported location vocabulary preserved. Coarseness discussed below is not a new blocker. |
| Direct recording | service.rs743–754 partitions the engine's returned evidence into declared input declarations and engine-added declarations. The former still writes the input record; the latter remains in `outcome.evidence` for the existing ResultPayloadBuilder. No declared input is renamed or overwritten. | Prior destructive filtering cause is corrected. |
| Queued recording | runner.rs565–575 removes declared input slots from completed outcome evidence, leaving engine-added associations for the same existing output builder. Queued input recording and selected-result identity/offer mechanisms remain existing owners. | Shared added-evidence recording representation is consistent with direct execution. No new SQL/store/commit-boundary owner introduced. |
| Stored output and historical readback | `StoredOutput` at results.rs181–198 adds optional nonempty `evidence`; build_as serializes the remaining exact declarations. `InputResolver::result` at inputs.rs610–632 merges that map with resolved declared evidence, preserving declared entries on collision. Historical outputs without the key use the existing path. Compact outcome decoding keeps its ordinary shape; details keeps evidence. Writer unit assertions cover omitted key and exact nonempty map. | Authorised persisted mapping correction follows existing asynchronous recording/read owners. Wider internal output is not an unapproved scope change. |
| Real saved details consumer | `test_saved_citations_resolve_to_their_exact_originals` at Python2317–2422 starts a real recording Run, discovers its output, opens a crop and projected CSV rows, and reads mounted notes through the engine-selected attachment. It accepts two distinct consumed slots plus one attachment slot, then polls/reloads saved details. It compares saved citations and resolves every slot to exact Card version/UID and file path; declared judge input stays identical and no extra slot appears. | The prior ephemeral-only test gap closes for real direct execution and shared persisted readback. |
| Source format agreement | `TenantEvidence::located` at evidence.rs222–228 resolves the original inventory file and uses its shared `listed` format, matching open's stored-format/path-extension policy. Raster sources use pages rather than attempting UTF-8 line extraction; existing declared media read semantics remain unchanged. | The recorded Run-logged-PNG diagnosis is explained by the actual old producer/consumer mismatch, and correction uses the inventory format owner. |

## Scope of proof and locator limitations

The new real journey covers the exact direct persistence failure: its produced
PNG has the ordinary Run publication metadata, references are accepted, the
saved output is reread, and both consumed and attachment mappings resolve
without inspecting tool logs. The shared builder and InputResolver implement
the same representation for queued results; the changed runner preserves the
engine-added map instead of duplicating declared inputs. Recorded existing
details-reader journeys and focused Rust writer/reader/runner selections support
the affected shared paths. This report does not claim that a new queued
added-slot journey was executed or invent one as an additional product promise.

PDF crop coordinates are rendered pixels, so the issued locator is the PDF
page. XLSX's canonical extraction is sheets containing flat cells; a selected
table row is issued its sheet pointer, while the tool result preserves sheet,
source row number, columns and actual selection. Those are valid existing
locators under `Locator`/`locates`; they do not falsely claim that rendered
pixel coordinates are PDF page coordinates. The approved task requires suitable
source locations and exact original identity, not a new PDF-coordinate transform
or XLSX row-locator type. I retain these disclosed precision limits rather than
turning them into a new requirement or blocking correction. The tested PNG crop
and CSV row retain precise region/line locations.

No domain finding is proposed. In particular, saving engine-added evidence is
explicitly authorised, and a new SQL migration, public field or parallel store
is neither required nor introduced by these changes. Issued IDs and source
maps still come from server-owned execution context; the caller cannot choose
another principal, tenant or arbitrary source mapping through this path.

## Verification limits and handoff

Inspected actual candidate assertions and the working task's in-place R2
command/result records: 9 artifact Python journeys, 5 details-reader journeys,
103 focused Rust tests and the reported checks. These are implementation
executions; I ran no new runtime tests and changed no implementation. No
historical RED or benchmark is required. The uncommitted generated-doc drift
claim is for root/validator reconciliation; this domain report does not demand
a commit to make an explicitly requested worktree review possible.

The fresh validator must independently reconcile closure and any result-byte
or resource issues raised by the invariant specialist. The domain conclusion
is limited to the boundaries above and does not waive that separate accounting
invariant. HEAD remained the specified base at report completion; root owns the
final frozen-file fingerprint check.
