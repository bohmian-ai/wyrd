# TASK-001 mock fidelity review

Subject: candidate a997f3a5a6e539013739f8e8c362852c005b801f; cumulative diff 5539f1bc5..a997f3a5a; original task base e262ec5d7. Approved spec revision 3; TASK-001 metadata revision 2 does not alter the assigned obligations. No predecessors or earlier review.

Scope: approved Home, Service, Model and Data page composition, wording and controls; independent evaluation of all seven declared deviations. Authority: spec.md lines 43–50 and REQ-001–004; implementation-plan.md lines 381–396; wyrd-ui/SKILL.md sections Matching an approved mock and Product boundary; applicable Card/Service/Verifier/relationship/storage sections of architecture/wyrd-design.md. Service Charts belongs to TASK-003 and is excluded here.

Evidence: inspected mock page sources and shared app.css; production page/component sources and relevant cumulative diff; supplied side-by-side images at 1440 in both modes for all four pages, Home/Service at 320 light, 390 both modes, 768 both modes and 1000 light. These existing screenshots demonstrate rendering differences but were not regenerated or independently bound to the candidate by a fresh browser run. The source independently establishes the retained proposals below. Fixture names, counts, dates, scores, prices, number of components/windows and illustrative SQL identifiers are not treated as visual defects. The mock-only preview toolbar and existing shell are excluded: the spec explicitly reuses the existing shell.

## Declared deviation decisions

| Claimed deviation | Decision | Independent basis |
|---|---|---|
| No Service header NEEDS ATTENTION pill | Accept | REQ-003 forbids turning gaps into a new health judgment; no server-owned aggregate Service health field is established. CardHeader.svelte:83 displays the actual lifecycle status instead. Requiring the client to derive a second overall health status would contradict REQ-003 and the UI product boundary. The source evidence of failed verification remains in Needs attention. |
| Always-empty Change Requests | Reject as a justified implementation deviation; contract clarification required | ServiceOverview.svelte:195–202 unconditionally renders an empty result without a source read. REQ-003 explicitly requires applicable Change Requests; mock Service.svelte:60–61 and 269–300 require change links and verification presentation. Lack of implemented association is an implementation limitation, not a contradicting spec/security rule. See MOCK-01. |
| No artifact Download | Reject | SubjectOverview.svelte:206–229 replaces the approved Download action with Size. A missing UI-host route is not contradicting authority. architecture/wyrd-design.md Heavy artifacts expressly includes downloads; existing storage download authorization and plans provide an owner to reuse. See MOCK-02. |
| No space metadata | Accept | The Card envelope is apiVersion/metadata/kind/spec/relationships/status; architecture/wyrd-design.md:423–426 and the per-kind contracts establish no space property. Spec baseline paragraph excludes fixture identities/reference placeholders as backend facts; rendering a literal default as server-managed space would fabricate such a fact. Header's exact kind/name/version identity remains present. |
| No Model verified by relationship for a Service-bound Verifier | Accept | architecture/wyrd-design.md:1598–1617 makes lineage edges originate in typed authored refs, with component binding provenance on the Service; :3307 places Model verification on its Component. REQ-004 requires actual relationships and bound evidence, not a fabricated direct Model edge. Showing server-derived component-of plus the actual Verifier in Drift respects that distinction. This does not excuse losing binding context in Drift (MOCK-04). |
| p95 not threshold-coloured | Accept | No declared p95 threshold or server p95 judgment is supplied to Home. REQ-002 requires server-owned statuses; REQ-003 and the UI product boundary prohibit a new UI judgment. The fixture's coloured slow examples do not authorize an invented threshold. Raw p95 remains visible. |
| Drift note says last 30d instead of binding cadence | Reject | SubjectOverview.svelte:119 removes the actual binding identity/cadence shown at mock Model.svelte:118. A retained-data range and an execution schedule are different facts; neither REQ-004 nor security forbids showing the actual authorized binding. See MOCK-04. |

## Proposed blocking findings

### MOCK-01 — Contract ambiguity: Service Change Request applicability and grouping

Requirement: REQ-003; maintainer mock hard rule 1. Location: crates/wyrd/wyrd-server/wyrd-ui/src/routes/t/[tenantKey]/cards/detail/ServiceOverview.svelte:195–202 and :69–89. Mock Service.svelte:60–61 and :269–300 shows populated Service change work, linked PRs spanning repositories and aggregate verification states.

The unconditional empty section does not implement that approved outcome, and the missing association is not a contradicting security rule. However, independent focused authority reconciliation establishes that the governing contract does not settle enough semantics to prescribe an implementation correction. This is SPEC_REVISION_REQUIRED, not a settled-behavior MISSING finding.

Evidence: architecture/wyrd-design.md:651–666 defines Service component composition and bindings, with no Change Request association; :3041–3085 defines Repository provider identity, selected review policy and retained review authorization; the pull_request owner at :2820–2899 defines individual PR generations and their member executions. None defines a Service-to-change association, cross-repository Change Request grouping, or exact Service version applicability. The typed-edge contract at :1598–1617 also establishes no such edge. Optional origin metadata supplies code provenance, not a rule that every PR touching that repository belongs to one Service or selected release. Design notes lines 38–43 require implementation of necessary server support but likewise do not select those semantics. REQ-003's word applicable and the mock's reference placeholders do not settle them.

Material competing interpretations:

- List independent PR reviews from a Service's source repository, with a decision needed on whether its origin commit/path or simply repository membership defines applicability.
- Include PRs from directly declared component source repositories as well, potentially associating the same PR with many Service releases.
- Use an explicit server-owned Change Request grouping spanning repositories and PRs, as CR-142 and CR-139 imply; this needs an association/membership contract rather than a name-based UI join.

These alternatives differ in durable identity, authorization, grouping, version scope and which changes appear in Needs attention. Choosing one through remediation would add material product semantics.

Minimum maintainer decision: define what a Change Request is for this existing workflow (an individual PR review or an explicit multi-PR group), how it is associated with a Service family/exact version and its components, and which existing owner supplies authorized membership plus verification status. Alternatively explicitly revise the approved scope/mock to the existing Repository workflow. Then revise the spec/owning authority and task consistently before implementation. Do not invent browser heuristics or manufacture populated changes from fixture labels. After that decision, closure must exercise associated and unrelated changes, exact-version applicability, multi-repository grouping if retained, current read restrictions, and real navigation. The honest absence of a fabricated association is preferable to fabricating results, but cannot make the unresolved approved capability PASS.

### MOCK-02 — MISSING: artifact download action replaced with unrelated metadata

Requirement: REQ-001/004 and mock hard rule 1. Location: crates/wyrd/wyrd-server/wyrd-ui/src/routes/t/[tenantKey]/cards/detail/SubjectOverview.svelte:206–229. Mock: Model.svelte:77–96.

Starting condition/trigger: open an exact Model with a completed declared artifact and sufficient current artifact access; attempt to download the file. Expected: functional Download in the final table column, under current permissions. Actual: a Size column occupies that position and there is no download action at all. Absence of a UI route is not a spec/security exception.

Evidence: static artifact table; supplied model-light-1440.png/model-dark-1440.png. Existing owner: crates/wyrd/wyrd-server/src/components/storage/routes.rs:501–523 authorizes and plans exact card/path downloads, with a local authenticated byte route at :577–631; crates/shared/wyrd-client/src/cards/handle.rs:505–523 wraps the download contract. Consequence: a Model viewer cannot retrieve its artifact from the agreed page. Smallest correction: expose the existing authorized download flow through the session BFF and restore the approved table action/columns; do not introduce another durable artifact owner or expose session credentials. Closure: successful download bytes for the exact selected version; denied/expired/unavailable action outcome; original Card content and other panels remain available.

### MOCK-03 — INCORRECT: Data primary action opens Observe instead of Query

Requirement: REQ-001/004, approved Data.svelte:32–38, mock hard rule 1. Location: crates/wyrd/wyrd-server/wyrd-ui/src/routes/t/[tenantKey]/cards/detail/+page.svelte:154 and :131–134; packages/ui/src/lib/components/CardHeader.svelte:105–113.

Starting condition/trigger: open exact Data and activate its primary header action. Expected: Open in Query into the existing query workflow with the selected Data's applicable query context. Actual: the host provides a custom primary action only for Prompt/Verifier; Data gets CardHeader's Open in Observe default, routed with workload_card_uid equal to the Data UID. Both supplied Data screenshots show the wrong action. No contradicting spec/security justification is recorded.

Consequence: the approved investigation entry point is missing and the action asks Observe for a workload identity that is not this Data's role. Smallest correction: use the existing CardHeader primary slot and shared query handoff for Data, preserving exact selection and current access. Closure: browser assertion on the label, route and selected Data query context, including a version switch.

### MOCK-04 — MISSING: Model drift no longer explains where/when its Verifier runs

Requirement: REQ-004, mock Model.svelte:115–119, mock hard rule 1. Location: crates/wyrd/wyrd-server/wyrd-ui/src/routes/t/[tenantKey]/cards/detail/SubjectOverview.svelte:119–143.

Starting condition/trigger: open a Model judged by an authorized scheduled Verifier bound on an exact Service component. Expected: name the actual Verifier, bound Service context and schedule cadence as the approved header does. Actual: generic reported by the Verifiers judging this Model · last 30d; the body names the Verifier/requirement but omits bound Service and cadence entirely. Last 30d describes the read range, not the schedule.

Evidence: production note and rendered drift body; mock source; task deviation names no contradicting spec or security rule. Consequence: a reader cannot understand the execution context or cadence of the shown evidence from the agreed panel. Smallest correction: carry/display the actual authorized binding context from existing Service/component/Trigger owners alongside honest read-range information; do not infer cadence from observed window spacing or synthesize relationships. Closure: distinct Service bindings and schedules render the correct context; missing/denied binding details remain explicit without hiding independent evidence.

### MOCK-05 — DRIFT: using shared Panel composition changes the approved dense layout

Requirement: REQ-001 and mock hard rule 1; UI skill explicitly says to extend shared components instead of replacing mock elements with their different look. Locations: Home +page.svelte:104–105, :139–170 and :308–350; ServiceOverview.svelte:105–122, :129–151, :164–189, :270–275; SubjectOverview.svelte:146–172; shared packages/ui/src/lib/components/Panel.svelte:19–25, :69–83.

Starting condition/trigger: load these populated pages, especially at 320/390/768/1000px. Expected: table/list edges and headers follow mock composition; head notes and query tools stay in the approved grouped arrangement; graph keeps its approved body inset; same data gives the same density. Actual source-backed deviations:

- Mock Home action links sit directly under the heading and span panel width. Production wraps an unmarked ul in Panel's padded body, adding 14px top/bottom; the final rule is inset. The query tool is a separate flex item after an auto-margin note, instead of the mock's grouped note/tools block. Screenshots show it wrapping to a separate left-aligned row even at 1440.
- Mock Home Services, Service By component/Verification and Data Schema tables span their panel. Production wraps tables in .scroll, so Panel's direct-table-or-.flush rule does not remove padding; the tables become inset and require scrolling earlier. Mock app.css table rows use the approved 16px cell inset from the panel edge; nested padded wrappers add another inset.
- Mock Service graph body is padding:24px 16px; production combines padded Panel body with graph padding:10px 0. With equivalent components this changes graph geometry. Node padding is 8px 10px vs approved 9px 12px and gap 4px vs 3px. The Entry node adds an unmocked result pill at ServiceOverview.svelte:108.
- Home Requests cells add a numeric count before the approved sparkline (:150–153), Service names add a version line (:147), and Recently registered includes an added @version (:231). No contradicting authority is cited for these composition changes. Real values and counts themselves are not findings.
- Model artifacts changes its note to content-addressed · recorded at registration (:207), rather than the approved content-addressed; Model drift adds a visible danger threshold line absent from the approved Model chart (:133) while its approved note/context is removed (MOCK-04). Data metadata appends generic labels/spec hash/artifact hash/updated rows absent from its approved specialized metadata (detail +page.svelte:208, CardFacts.svelte:29–40).

Evidence: mock page sources/shared app.css, shared Panel conditional CSS, production markup and supplied comparisons. Consequence: production does not match the explicitly approved layout, labels and column treatment; passing no-overflow tests does not establish parity. Smallest correction: reuse/extend the existing Panel and page composition so the reviewed source-backed differences match the mock, retaining accessible named scrolling and honest server-backed content; avoid an alternate panel framework. Restore approved columns/actions through MOCK-02/03 and context through MOCK-04, without duplicating those corrections. Closure: compare equivalent populated states at the prescribed five widths in both modes and inspect the actual images; verify labelled internal scrolling, head-tool arrangement and no page overflow. Document any remaining difference with its contradicting authority.

### MOCK-06 — INCORRECT: Home inventory order is derived in the browser

Requirement: REQ-002 explicitly assigns counts/statuses/ordering to server owners; mock hard rule 1. Location: crates/wyrd/wyrd-server/wyrd-ui/src/routes/t/[tenantKey]/+page.svelte:31, :200–215.

Starting condition/trigger: register equal/differing Card-kind totals and open Home. Expected: server-owned ordering and the approved stable legend composition. Actual: the browser sorts kinds by count descending before rendering both legend and stacked bar. The supplied images show Service before Verifier and Data before Model; the approved legend is Verifier, Service, Agent, Prompt, Model, Data. Thus the claimed mock match also varies as counts change.

Evidence: explicit .sort((a,b) => b.count-a.count), mock Home.svelte inventory section. Consequence: the display order is neither the server's returned order nor the mock's stable kind order, and cards trade legend positions as totals change. Smallest correction: remove client-side ownership of ordering and align the authoritative projection with the approved display order; retain exact counts and authorized extra Card kinds without fabrication. Closure: unequal/equal totals and changed counts demonstrate the authorized order remains intentional and is supplied by the owner, not reconstructed in the page.

## Coverage and limits

Light/dark tokens and action-first narrow Home composition are present. Exact references, Versions/YAML, scroll regions, declared/observed separation and explicit absent observations are represented in source; functional correctness and executable proof belong to the primary review. Different numbers of results or chart points, absent fixture-only Service deployment values, unsupported old SQL identifiers and missing mock-only Data component kinds are not asserted as defects. Source-authoritative field names and credential-based workload correlation take precedence over illustrative mock source labels. TDD history is outside this specialist boundary. No production files or tests were modified and no commands that build, run browser journeys or mutate generated assets were run.
