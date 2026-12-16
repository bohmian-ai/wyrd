# Real-time policy verification with CEL and cited evidence

Status: finalized

This packet covers [CEL policy checks](cel.md), citations and [evidence retrieval](retrieval.md). The maintainer requires the [competitive citation benchmark](measurement.md) as the final task. Completion requires running the comparison and reporting the results for all three hypotheses. CEL remains independent. The design is ready for a single combined specification. Implementation and paid runs require separate authorization.

## Problem

A single action can require deterministic checks over trusted structured facts and interpretation of pinned documents. The CEL branch implements the structured part but has diverged from this worktree. Today a warm extraction can still incur a workspace read, digest and fresh copy of each page or row during every evidence query.

A Verifier author can insist on at least one valid source but cannot require a location or a passage. A whole policy PDF satisfies today's required check. The model sees a precise snippet yet has to reproduce its text to leave a highlight. A consumer cannot tell from acceptance alone whether the evidence answers the question.

The existing policy QA workload asks an Agent to produce an answer. A real-time Verifier judges an action another system proposed or took. Correctly quoting a cap does not establish that the Verifier catches a payment above it, or that the caller receives the decision in time.

## Desired outcome

Bring all of the approved CEL scope into this packet, keeping its trusted-input boundary. Let the application use one Verifier for independent deterministic and document-backed checks. Reduce avoidable work while preserving evidence identity, authorization and the agreed citation capabilities. Measure whether Wyrd finds sufficient evidence quickly, judges policy compliance reliably and returns an actionable decision within the caller's operating budget. Preserve deterministic, independent scoring. The [competitive protocol](measurement.md#competitive-protocol) fixes the workload, four arms, spending limits and interpretation.

## Constraints and non-goals

Keep retrieval inside the existing authorized workspace. CEL runs independently of document retrieval and stays outside the competitive workload.

The [citation contract](../../../../architecture/wyrd-design.md#L2286-L2365) permits a whole source, a location, and an optional verbatim highlight. Wyrd checks a supplied highlight occurs exactly once in the cited text, up to 1,000 characters, without normalization. It establishes existence. Whether the passage answers a particular question is a separate benchmark property.

## Architecture and end-to-end flow

### Combined decision

The application submits the proposed action and trusted facts to one bound Verifier. The [CEL requirement](cel.md) compares typed transaction evidence with the authorized limit. In a separate requirement the Agent finds the applicable document rule through [mounted evidence](retrieval.md) and returns its judgment and citations. No model result becomes a CEL input. Each requirement keeps its evidence and failure semantics. With all mandatory requirements passed the application may proceed. Otherwise it holds the action. The application owns enforcement.

The maintainer chose to include the CEL implementation and preserve its input contract. The retrieval design reuses verified source buffers and borrows canonical text before considering any new index. Its performance is unmeasured.

### Authoring and guarantees

Extend [AgentCheck](../../../../crates/wyrd-spec/src/card/verifier/transform.rs) with optional `citation_precision` (default `source`) and `allow_uncited_inconclusive` (default false). Keep `citations_required` as the presence rule. This example opts into the narrow exception below.

```python
(
    Check.agent(analyst, inputs=inputs, workspace=workspace)
    .citations_required(True)
    .citation_precision("passage")
    .allow_uncited_inconclusive(True)
)
```

| Declaration | Required result |
|---|---|
| Omitted or false, default precision | Existing optional behavior. Classify supplied evidence and preserve the judgment with rejection details. |
| True, source | At least one accepted citation. Every supplied citation must validate. Whole originals qualify. |
| True, location | Source guarantees plus an existing typed location on every citation. A root JSON pointer naming the entire source is insufficient. |
| True, passage | Location guarantees plus a nonempty exact highlight unique at that location on every citation. |

Use the existing [validation owner](../../../../crates/wyrd-spec/src/card/verifier/validate.rs) to refuse stronger precision without required citations, unknown levels and precision requirements on transforms at the check field path. Keep defaults omitted on serialization. Compile valid settings to a single effective policy for review and settlement. This leaves historical Cards, results, tools and callers intact without a second requiredness switch. Apply to direct Verdict Agent checks in both Verifier and step checks. Code checks, actions and native transforms keep current semantics. Raw direct Verdict schemas keep their shape and must supply the selected precision themselves. No per-field guarantees or implicit exemption for a custom status. The table describes defaults before the abstention opt-in below.

Project through [wyrd-client authoring](../../../../crates/shared/wyrd-client/src/authoring/verifier.rs), Rust, [Python](../../../../sdks/wyrd-sdk-python/src/verify/definitions.rs) including authored stubs, and [TypeScript](../../../../sdks/wyrd-sdk-ts/wyrd/src/definitions.ts) as citation_precision / citationPrecision. Preserve validation and typed result round trips on existing Card and verification HTTP, CLI and MCP surfaces where shipped. Regenerate projections, examples and machine-readable descriptions. Project allow_uncited_inconclusive / allowUncitedInconclusive and the added result detail on the same surfaces. No new endpoint, tool, scope or UI workflow.

### Independent claims

Use one [Requirement](../../../../crates/wyrd-spec/src/card/verifier/mod.rs#L809) per independently judged claim. Give each an ID, precise statement, bound inputs and check. For example, verify a proposed reporting deadline and a fee cap against the same pinned policy set under two IDs. Bind the candidate values explicitly. If both originate from one generation, bind each check to its field of that step's output. A claimant cannot choose which requirements run. Each [RequirementResult](../../../../crates/wyrd-spec/src/verification/execution.rs#L638) carries its own outcome, evidence and rejections. A deadline passage cannot discharge the cap check by appearing only in the deadline result. Reusing a passage is legitimate when it supports both. Wyrd enforces attachment and authenticity, never semantic relevance by citation count.

Use `decide: all` for mandatory claims. For a repeated collection use existing step fanout and item identity. [Each Agent check](../../../../crates/vala/vala-verify/src/blocks/engine.rs#L1829-L1870) spends its own invocation and may use several model turns. Share inputs, keep capacity and call limits. Group fields when one joint judgment suffices. A single answer derived from policy plus fee schedule remains one claim. Its two required sources are checked by the benchmark's answer key. One invocation with many data keys still has a flat citation list. Defer per-field paths and one-call claim mapping until there is a concrete need for independently sourced fields under one invocation budget. Neither arbitrary data keys nor native verdict transforms supply that guarantee.

### Abstention and absence

Use existing `inconclusive` for an Agent that cannot decide. Keep required citations strict by default, including on inconclusive. Permit the opt-in only on required direct-Verdict Agent checks. Reject it elsewhere at declaration. In the shared policy distinguish optional, required for all, and required for decisive outcomes. The last policy waives only the minimum count for a schema-valid authored inconclusive with an empty citation array. Inspect the typed outcome before deciding to request correction. Never inspect custom data or free text for this decision.

| Authored result under opt-in | Engine behavior |
|---|---|
| Passed or failed | Require evidence at declared precision, including after correction. |
| Inconclusive, empty citations | Accept the abstention without a citation correction. Preserve validated data and reason. |
| Inconclusive with citations | Validate every supplied citation at declared precision. Require repair of invalid selections. Never convert a rejected list to an accepted empty list. |
| Missing input, malformed answer, exhausted invalid citations, provider or infrastructure failure | Preserve existing failure behavior. Never infer abstention from an empty list or a terminal inconclusive. |

Record a server-owned `RequirementDetail::Abstention` only on an accepted authored inconclusive under this opt-in, with or without valid citations. Reuse [detail](../../../../crates/wyrd-spec/src/verification/execution.rs#L805) so a caller without custom data can distinguish it from a runtime failure without parsing reason strings. Produce it only at final settlement, never from model-provided detail. Carry it through immediate, queued and recorded results under existing access rules. Historical absence remains unspecified. Update [drift_counts](../../../../crates/wyrd/wyrd-server/src/verification/engines.rs#L76) to count only drift reports. No new outcome or storage column. Preserve [aggregation](../../../../architecture/wyrd-design.md#L2248-L2256). An abstention counts in the pass-rate denominator, contributes no pass and never becomes an intentional skip. Other checks may still meet a configured threshold.

An abstention says the Agent could not establish an answer. An assertion that something is absent requires a separate deterministic check over a complete supplied scope, such as checking every record in a bounded supplied schedule for a code. Missing inputs, a truncated search and zero retrieved hits cannot establish absence. A false premise may have a real counterexample worth citing.

### From selected text to a recorded citation

1. Resolve the effective policy before opening the attempt. Pass it into the existing tool session and invocation-local Verdict description. Include precision in any cached schema edit identity. Keep the existing reference and nullable quote schema. In passage mode explain that null selects the exact shown text and a supplied quote narrows it. Never mutate the stored Prompt or expose benchmark hints.
2. [Workspace search and read](../../../../crates/wyrd/wyrd-server/src/verification/hosted/workspace.rs) already return text and issue one ID per shown result. Search currently returns a 160-byte window and read splits by byte budget. In passage mode return a complete short source unit when it fits, including a CSV line. For longer units use a contiguous window around the match, retaining existing leading context and extending up to 1,000 Unicode scalars within the result budget. For reads split at the earlier of the existing piece budget and 1,000 scalars, on UTF-8 boundaries. Preserve ordering, continuation, result refusal and truncation. No ellipses, stitching, invented sentence boundaries or expansion beyond authorized content. A cut passage may need a different search or read. A reference identifies exactly what was displayed.
3. Extend [EvidenceReferences](../../../../crates/vala/vala-verify/src/blocks/tools.rs) for passage checks only. Keep the canonical Citation and an optional shared exact text slice together in the private issued entry. Populate Citation.quote only at selection. Keep public tool source metadata unchanged. Never copy an entire document for a short snippet. [Artifacts.open](../../../../crates/wyrd/wyrd-server/src/verification/hosted/tools.rs) uses the same issuance rule for bounded exact text units, including without a workspace. For larger exact text units permit a model-supplied bounded highlight from the shown unit, retaining the shown text under the same charge. Never silently choose a prefix. Images, regions, projected table cells, containers and imprecise lineage cannot supply automatic passages. Do not serialize projected cells back into guessed rows or read unselected columns. Such references can satisfy their actual source or location level. For passage mode require another eligible text view. Keep canonical prompt-bound citations available with a validated explicit quote where no ID exists.
4. In [agent.rs](../../../../crates/vala/vala-verify/src/blocks/agent.rs) replace the separate quote assignments in citation_review and resolve_references with one selection rule. Resolve only an issued ID of this attempt. For passage precision, null on an eligible reference selects the shown slice. On oversized text null requests correction. An explicit highlight must be a contiguous substring of that slice and pass normal source checks. Reject empty or altered text, never replace it with a better quote. Other modes retain today's optional quote behavior. Keep direct prompt slots restricted to their reachable inputs. Run the same precision and authenticity checks in correction and [final classification](../../../../crates/vala/vala-verify/src/blocks/engine.rs), including reachability and pinned source validation via [TenantEvidence::validate](../../../../crates/wyrd/wyrd-server/src/verification/hosted/evidence.rs). Preserve final-only PR extraction validation where applicable. No reliance on a model claiming that validation ran.
5. Use existing indexed, scrubbed correction feedback within the same attempt and iteration budget. An unknown, foreign or expired ID that remains unresolved is invalid output. A selection outside the shown text is invalid selection even if it occurs elsewhere on the page. Missing precision, repeated quotes and otherwise invalid canonical evidence are citation failures. Preserve bounded rejection reasons for canonical failures. Exhausted required checks are inconclusive with no judgment accepted. Busy, cancellation, deadline and storage errors retain infrastructure semantics. Store only canonical slot, locator and quote under existing capture and access rules. No transient IDs in durable citations, no sensitive snippets in logs or correction messages.

### Resource and trust boundaries

Reserve retained UTF-8 bytes and reference metadata before copying or publishing an ID. Reuse Workspace::issue and the existing hosted attempt byte ledger for workspace-free openings. Charge each retained allocation once, roll back undelivered emissions and keep charges with the last owning handle through cancellation. Bound resolved output by existing execution and response byte limits before copying repeated selections. Preserve call counts, direct and nested tool authorization, attempt isolation, clean retries and stale-view guards. Hold the registry lock only for bounded in-memory operations. No lock spans IO or validation. Existing blocking workspace work stays off the async executor.

Reuse [Citation Index](../../../../architecture/wyrd-design.md#L3031-L3047) and original location checking. No per-hit lookups, extra extraction, new persistent index or new foreground wait on PostgreSQL, Scribe, Vault or object storage. Existing per-document cold lookup/build and authorized source acquisition remain. A stronger citation may need the existing location validator where a whole-source citation previously skipped it. Do not add a retrieval step to extract a quote. Reuse the charged shown text and the existing document-grouped validation path. Existing cache eviction and oversized-document misses remain possible. Compare waits to the same located citation with an explicit quote, including on nonresident documents. Preserve outbox staging. Additional HTTP requests and SQL/Bifrost statements per operation are zero. The benchmark's existing post-run Bifrost collection remains outside answer latency.

## Evidence and rationale

[Measurement design](measurement.md) connects the running application, hosted evidence tools, decision and independent offline checks. The [combined specification](../spec.md) retains independent evidence checks from the original QA draft. The final comparison must judge actions against policy. The earlier question labels cannot serve as action verdicts.

## Decisions and alternatives

Keep separate requirements for independently judged claims and distinguish intentional abstention from an execution problem. Reuse deterministic grading where it fits. External comparisons are required. Compare only the integrated Wyrd build against three external controls. Results describe competitive performance and cannot attribute gains to individual changes.

## Standards conflicts

The combined specification must reconcile the [existing check list](../../../../architecture/wyrd-design.md#L2172-L2199) with CEL revision 3, and explicitly identify the [CEL migration and invalidation objects](cel.md#integration-boundary) before any schema work. The source branch’s earlier approval does not authorize additional objects or alter this worktree’s architecture.

The [current owner](../../../../architecture/wyrd-design.md#L2327-L2371) specifies boolean requiredness and preserving a model quote on resolution. Passage-mode null selection, minimum precision, the explicit uncited inconclusive exception and recorded abstention detail extend that contract. The maintainer chose to extend the contract. Update the owning architecture before spec approval. Preserve optional and source behavior. No architecture edits or exception assumed here. Coordinate with [server-citation-index REQ-009/010](../../server-citation-index/spec.md) as a follow-on. Keep its three original arms selectable and preserve its independent proof obligations. [Artifact search](../../artifact-search/design/notes.md) owns future discovery. This change uses existing authorized views only.

## Final decisions

The maintainer selected upstream CEL parsing with a corrected Wyrd evaluator, a documented typed-JSON feature set and independent conformance coverage. See the [decision and caller example](cel.md#evaluator-decision) and [review findings](cel-review.md). Standard Boolean handling of ordinary errors follows the supported language semantics. No check may mask an execution stop.

1. **Retrieval scope.** Implement [bounded reuse and borrowed traversal](retrieval.md). Require evidence that matching dominates before considering a new search index.
2. **Competitive experiment.** Run the [paired four-arm comparison](measurement.md#competitive-protocol) after integration. Lead with correct, fully supported decisions within five seconds and show false releases and compliant holds alongside them. The pilot covers 72 decisions and the scored run covers 2,592.

Resolve the [CEL review findings](cel-review.md) and prove the supported semantics and resource limits. Private helper names, fixture wording and test layout remain implementation choices within the agreed contracts.

## Handoff

Carry forward the complete [CEL integration and remaining proof](cel.md), [retrieval design and validation](retrieval.md) and citation decisions below. Keep the [competitive benchmark](measurement.md) as the final planned task. Existing SDK and infrastructure performance checks cannot substitute for the competitive report.

**Claim and abstention proof.** Run two mandatory claims with one uncited decisive answer. Verify isolated evidence, correction and aggregate outcome. Keep the [strict required-empty regression](../../../../crates/vala/vala-verify/src/blocks/engine/tests.rs#L2009). Compare opt-in empty abstention, cited counterexample, uncited pass/fail, malformed and missing evidence, invalid supplied citations, pass-rate accounting and mixed drift detail. Confirm only accepted abstentions survive as such in immediate and retained results. A blanket abstainer earns zero supported answers. Separate false-premise and absent-fact rates.

**Server proof.** Demonstrate a matched page and CSV line selected by ID with null quotes, correct canonical highlights on immediate and recorded results, and no extra provider turn for valid selections. Prove unchanged defaults, invalid authoring, mixed precision, explicit narrowing, repeated text, wrong IDs, unavailable projections, Unicode boundaries, continuation, correction and exhaustion. Exercise direct, nested and workspace-free references, tenant and retry isolation, byte refusal and cleanup. Include real server and Postgres journeys through shipped SDK and agent surfaces, schema regeneration and focused repository lanes. Trace warm, cold and uncached oversized documents for added waits and duplicate extraction. No unrelated benchmark lane.
