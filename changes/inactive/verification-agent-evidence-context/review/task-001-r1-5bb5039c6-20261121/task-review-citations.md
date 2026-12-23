# Citation boundary remediation review

Reviewed immutable candidate `5bb5039c6f36a50b5c0a0f1a33d0885094a3e02a` against prior candidate `005fe6dde788ddd8364d5f294b5cbba0ee59655a`, with original base `958d367f31700be3a896d9f12a17770afe77a211` available as cumulative context. HEAD remained the candidate; reviewed source had no working-tree differences. This report owns the materially added citation behavior and affected consumers, not the external-MCP credential findings.

## Authority and scope

Read the task-review skill; applicable root, Python, TypeScript and docs rules; spec-driven-development, testing and maintainer guidance; relevant agentic/Rust skills; current `architecture/wyrd-design.md` citation and structured-output sections; the revision-6 packet and original task R1.3 evidence; and prior finding/remediation context. CodeGraph was used before source lookup, followed by focused reads for omitted source. Repository-local rules supersede generic skill examples.

The citation behavior is a **maintainer scope addition recorded in R1.3**, not an independently discovered original-task requirement: a judge may directly cite its prompt-bound sources; quotes are optional and validated exactly once at the cited text; rejected citations receive one safe correction message while turns remain; required citations make any remaining rejection inconclusive. User-accepted limitations remain excluded: hand-written response schemas need their own quote field, pull-request citations are not corrected inside the loop, and an uncorrecting judge may spend the existing turn budget. The review does not reopen the expressly excluded verification-capacity and saved-login failures.

## Traced behavior and evidence

- `AgentExecutor::bind` narrows prompt-bound direct citation slots and combines that canonical form with issued-reference citations only for a named-Verdict workspace/fs check. It edits a per-invocation schema through the existing prepared-schema owner. `resolve_references` retains the supplied quote on the canonical citation while its ToolSession still exists.
- `AgentExecutor::invoke` adds `citation_review` only to direct-Verdict checks, reusing the existing Skald final-answer loop. `citation_reasons` is shared with final engine classification. The reviewer resolves attempt-local references, classifies citations, and returns one correction; the generic loop appends it after the rejected assistant answer and spends its ordinary iteration budget.
- On the last iteration, no new review is requested. A final malformed response after a schema-valid held answer returns the latest held answer. A repair followed by tool calls on the last iteration also returns the held answer at `loop_runtime.rs:743–756`. These paths match the explicit latest-schema-valid-answer contract; no finding is proposed for them.
- The final engine classifies canonical citations again. With `citations_required`, either no accepted citations or any rejected citation yields the existing inconclusive path; optional citations retain the authored judgment and separate rejected list. Native verdict transforms retain their existing path.
- `TenantEvidence::validate` checks pinned sources, optional locations and quote occurrence counts. `Citation::quote_rejection` enforces non-empty text, 1,000 Unicode scalars and exactly one occurrence without echoing the quote in its reason. JSON/pull-request text and loader-backed file text are the relevant counting producers.
- The authored Python `Citation` TypedDict and generated TypeScript `Citation` interface expose optional nullable `quote`, matching the Rust serde field. Existing serialization owners carry the value; no separate SDK validation was added. Updated reference docs describe direct prompt citations, quote validation, correction turns and stricter requiredness.
- Actual assertions inspected: loader exact/case/repeated/empty/container/line-range cases; spec quote round-trip and direct-vs-reference schema cases; Skald corrected and budget-exhausted outputs; Vala one-message invalid-reference/location repair; Rust/Python/TypeScript sharing-policy journeys that first misquote `report`, then assert three judge calls and stored `Synthetic` quote. The reported all-language journey execution results are task-record evidence. No fresh Cargo run was performed by this specialist because Cargo access was coordinated through the root.

These assertions establish ordinary inline-JSON correction and common locator handling. They do not cover more than twenty rejected citations, overlapping exact matches, or a quoted ordinary text File/Artifact. Those omissions correspond to concrete source defects below rather than standalone requests for more tests.

## Proposed findings for independent validation

### CIT-001 — INCORRECT: correction omits rejected citations after the twentieth

- **Authority:** current `architecture/wyrd-design.md:1892–1897` and R1.3 require one correction message listing every refused citation by index and reason; the user handoff says rejected citations are sent back in one message.
- **Location:** `crates/vala/vala-verify/src/blocks/agent.rs:875–876,949–964`, `MAX_LISTED_CITATIONS` and the `.take(MAX_LISTED_CITATIONS)` correction construction.
- **Supported starting state and trigger:** a direct-Verdict judge returns 21 structurally valid citations to absent locations, with model turns remaining. Citation arrays have no twenty-item limit in the Verdict schema. The corresponding short index/reason entries easily fit the existing correction byte ceiling.
- **Expected:** one message identifies all 21 refused positions and their reasons, allowing the judge to correct them together.
- **Actual/source proof:** only the first 20 appear; the last is replaced by “and 1 more citations,” with neither its position nor reason. The existing three-citation integration assertion cannot catch this branch.
- **Consequence:** the promised complete correction is unavailable for supported larger answers, and the judge can spend additional model turns discovering omissions.
- **Smallest correction boundary:** correct the citation-review message construction at its existing owner so it identifies every rejected citation while respecting applicable response/correction bounds; do not create another loop or silently introduce an unapproved public citation limit. Prove the 21-item case with one message, all indices/reasons, and no reference/quote/evidence echo through the existing reviewer integration fixture.
- **Execution limit:** source-proven branch, not dynamically reproduced during this review.

### CIT-002 — INCORRECT: overlapping exact occurrences are treated as a unique quote

- **Authority:** current `architecture/wyrd-design.md:1868–1875` requires a quote to occur exactly once, with no normalization, and rejects repeated quotes.
- **Location:** `crates/shared/wyrd-loader/src/extract.rs:626` and `crates/vala/vala-verify/src/blocks/agent.rs:844`, both using `str::matches(quote).count()` as the occurrence count.
- **Supported starting state and trigger:** a JSON input has `{"text":"banana"}` and the judge cites `/text` with quote `ana`. The same issue applies to located text units and string-valued pull-request pointers.
- **Expected:** rejection because the exact quote begins at two distinct positions in that text.
- **Actual/source proof:** Rust's `str::matches` counts non-overlapping matches, so `ana` in `banana` produces one. `quote_rejection(1)` accepts the citation and its supposedly unique highlight.
- **Consequence:** Wyrd records an ambiguous highlight as unique, violating the explicit quote validation promise.
- **Smallest correction boundary:** count exact occurrences including overlaps at the quote-counting owner and keep all text-validation paths consistent; preserve Unicode character boundaries and existing case/normalization behavior. Add the overlap case to the existing loader/unit assertions and exercise the host-backed JSON citation consumer rather than changing the acceptance rule to non-overlapping matches.
- **Execution limit:** source-proven counting semantics, not dynamically reproduced during this review.

### CIT-003 — INCORRECT: ordinary text files duplicate units and reject valid unique quotes

- **Authority:** current `architecture/wyrd-design.md:1868–1875` accepts a non-empty, bounded quote occurring exactly once at the cited location or whole source. File/Artifact evidence is a supported source, not an inline-JSON-only feature.
- **Location:** `crates/wyrd/wyrd-server/src/verification/hosted/evidence.rs:222–234` (`TenantEvidence::located`), combined with `crates/shared/wyrd-loader/src/extract.rs:562–565,628–643` (`units` and `quoted`).
- **Supported starting state and trigger:** an uploaded Text File or text Artifact contains `Unique sentence.` once. A judge supplies quote `Unique sentence.` either for its whole source or its valid line-1 locator.
- **Expected:** the quote is accepted and retained; a required-citation check can stand on this otherwise valid evidence.
- **Actual/source proof:** `located` first takes `units(Extraction::run(...), bytes)`. For Text/Markdown/HTML/CSV, `units` already returns `lines(source)`. `located` then unconditionally appends `lines(text)` again for UTF-8 bytes. Both whole-source counting and line-range counting traverse the duplicate units, count the one physical sentence twice, and `quote_rejection` refuses it as repeated. The pre-existing duplication was harmless to boolean `locates` but becomes observable with this newly added count. Existing file/Artifact tests use `quote: None`; the new quote journey uses inline JSON and bypasses this branch.
- **Consequence:** valid quotes on ordinary supported file sources cannot be accepted, leading to futile correction turns and inconclusive required-citation judgments.
- **Smallest correction boundary:** ensure the existing host location producer supplies each textual location once, preserving its canonical extraction and raw-line capabilities; do not weaken quote uniqueness or add an alternate validator. Add focused uploaded-text/Artifact journey assertions for whole-source and line-range quotes, including an actually repeated sentence that stays rejected.
- **Execution limit:** source-proven producer/consumer trace, not dynamically reproduced during this review.

## Hot-path waits and qualification

This change reaches live verification execution. New pre-final review invokes `EvidenceReader::validate` on each non-last schema-valid model answer, while final engine classification still validates again. Whole-source citations that now carry quotes additionally require their text to be loaded. The host's located-unit cache is local to one `validate` call, so later review passes and final classification re-extract file content.

- **Uploaded File location metadata:** `file_object` is cached per execution and ordinarily resolved at admission. This change does not add a fresh inventory lookup for every correction.
- **Artifact metadata:** `inventory` caches the resolved exact Card/manifest per execution (`evidence.rs:530–550`); later uses perform the caller's local `card:read` decision and return the cache. No repeated manifest SQL lookup is asserted here. Permission checks remain sanctioned.
- **Stored bytes:** each distinct quoted/located File or Artifact per validation call reaches `stored`, awaiting `object_len` and `get_object_bounded`. New earlier review repeats these pre-existing evidence-read waits before final classification; the exact-once quote behavior also brings them to whole-source quoted citations. Temporary memory charging is nonblocking; file extraction uses `spawn_blocking`.
- **No added PostgreSQL write, Scribe durability, or Vault wait** appears in the citation diff. Other than these evidence reads/permission checks, the correction adds model/gateway iterations already bounded by the declared Agent budget.

The approved quote/correction contract necessarily sanctions evidence validation and bounded model turns. Whether the repeated storage work meets the existing performance requirement needs the mandatory full clean `bench:l1:verification` qualification and latest same-host/experiment comparison required by maintainer memory preference #24; R1.3 supplies no such result. The validator/performance checker owns the final classification of that proof gap. This report does not prescribe a cache redesign or benchmark waiver.

## Process and limits

Preserve **TDD: VIOLATED** for quote/schema, matching, host validation and requiredness, plus the original redirect handling; the correction turn's recorded RED/GREEN remains separate. No historical RED reconstruction is requested.

No source, architecture, task evidence, generated artifacts or commits were changed; this report is the only write. No full suite, cross-platform run, live model, new exploit, benchmark or Cargo command was executed by this specialist. The three proposed defects require independent validation before retention.
