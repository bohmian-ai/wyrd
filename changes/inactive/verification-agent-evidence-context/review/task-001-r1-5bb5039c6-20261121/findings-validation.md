# TASK-001 R1 independent validation

Disposition: **FIX_REQUIRED** for the three citation defects, FIND-TASK-001-6 through -8. The original four findings are closed. FIND-TASK-001-5 is deferred and nonblocking by subsequent explicit maintainer direction. Immutable identities, current authority hashes and prior review references are in [subject.md](subject.md). The single reconciled matrix is in [verdict.md](verdict.md).

Independently inspected the latest `005fe6dde..5bb5039c6` diff and affected source, approved revision 6 REQ-011/012, original task/R1 evidence, current citation and security authority, repository and nested rules, testing/execution guidance, and both specialist reports. Unchanged original-task evidence is carried forward only for unaffected startup/runtime registry, egress and SDK projection behavior. The citation addition is the maintainer's recorded R1.3 direction, not a newly invented review obligation. The current handoff's capacity and saved-login exclusions are honored.

## Prior finding closure

- **FIND-TASK-001-1 — CLOSED.** `ExternalMcp::authorization` now resolves once, selects the identity for that metadata, and uses official rmcp `set_metadata`, validation, configuration and exchange steps. Independently checked locked rmcp 3.3.0: configuration consumes retained metadata and exchange uses that configured client without rediscovery. The changed-authority registered journey asserts the second authority receives zero token requests; it passes freshly in the domain review.
- **FIND-TASK-001-2 — CLOSED.** Authorization discovery/parsing/configuration/exchange failures now map to static step descriptions, discarding raw provider text. The protected fixture returns a standard OAuth refusal echoing the secret and token marker; the public error excludes both and retains explicit `UpstreamFailure`. The domain review freshly ran that journey with tracing and found zero credential/token marker occurrences.
- **FIND-TASK-001-3 — CLOSED under the approved scope addition.** The user directed prompt-source citations and quote/correction behavior, superseding R1's fixture-only correction boundary. The Rust fixture consumes the policy read's actual issued reference, deliberately misquotes its prompt report, corrects on the returned message, and asserts the canonical stored quote and three model calls. Corresponding Python/TypeScript assertions project that same journey. Fresh exact Rust runs of the two previously failing authoring journeys and Mcp declaration check pass; other supplied language results remain implementation evidence.
- **FIND-TASK-001-4 — CLOSED.** The exact `production`, `allowed` and `endpoint` helpers now document their real panic preconditions with `# Panics`. No runtime change was needed.

## New findings and subsequent disposition

### FIND-TASK-001-5 — DEFERRED: verification hot-path qualification

**Subsequent maintainer decision:** “i reject a benchmark run. we will do that later.” This overrides the benchmark gate for this task. The finding is nonblocking and excluded from R2 remediation; no benchmark is to be run now. The original evidence assessment below remains historical context, not a current completion requirement. Performance is unmeasured, not verified or demonstrated regressed.

**Validator proposal: CONFIRMED by fresh focused independent validation** in [performance-validation.md](performance-validation.md). The review skill requires mandatory performance evidence; maintainer-approved repository preference #24 requires an added/moved-wait inventory plus a full clean `mise run bench:l1:<engine>` result VALID, compared with the newest same-host/same-experiment history record, for a hot-path change. Preference #16 includes verification execution and hosted executors.

**Location and trigger:** `AgentExecutor::invoke` attaches `citation_review` at `blocks/agent.rs:538–544`; Skald awaits it at `loop_runtime.rs:542–548`; `citation_reasons` awaits the real evidence reader at `agent.rs:853–856`. A caller verifying an Agent judgment now waits on intermediate citation validation as well as final engine classification. Quoted/located File or Artifact sources reach `TenantEvidence::located` and `stored` object-length/byte reads. Whole-source quotes newly require that extraction. File metadata and Artifact manifests are execution-cached; this finding does not allege fresh metadata SQL on every correction.

**Expected:** candidate-bound full clean `bench:l1:verification` VALID evidence, a comparison to the newest compatible history record, and every added/moved PostgreSQL/Scribe/object-store/Vault wait mapped to its sanctioned owner boundary. **Actual:** R1.3 and the handoff supply functional/static checks but none of that required qualification. The independent checker also found no R1/candidate record in the registered benchmark-records worktree's verification history. The explicit capacity and identity test exclusions do not waive this separate requirement.

**Consequence:** performance acceptance cannot be established. This is missing proof, not a demonstrated slowdown or an unsanctioned-wait defect. **Smallest correction:** provide the existing runner's full clean qualification and comparison for the eventual fixed candidate, with the wait inventory. No new benchmark, cache redesign or production change is required by this finding alone; smoke/subset/allow-dirty results do not establish closure.

### FIND-TASK-001-6 — INCORRECT: the correction hides rejected citations after the twentieth

**CIT-001: CONFIRMED.** Current `architecture/wyrd-design.md:1892–1897` and the R1.3 direction require one safe correction identifying every refused citation by index and reason.

**Location:** `blocks/agent.rs:873–874,949–963`, `MAX_LISTED_CITATIONS` and `.take(MAX_LISTED_CITATIONS)`. **Starting conditions/trigger:** a direct-Verdict judge returns 21 structurally valid citations to absent locations with turns remaining. Citation arrays have no twenty-item limit, and 21 short reasons fit the existing correction byte ceiling. **Expected:** the one message identifies all 21 positions and reasons. **Actual:** only twenty appear; the remainder becomes a count with no position/reason. This follows directly from the limit branch; the existing three-item assertion does not cover it.

**Consequence:** supported larger answers cannot receive the promised complete correction and can waste later model turns on omitted errors. **Smallest correction:** fix the existing citation correction construction to identify every rejection while respecting applicable correction bounds, without a second loop or new public citation limit. Add the 21-item case to the existing reviewer integration fixture and assert one message, every position/reason and no reference/quote/evidence echo. This branch is source-confirmed; no new dynamic reproduction was run in review.

### FIND-TASK-001-7 — INCORRECT: overlapping occurrences pass as a unique quote

**CIT-002: CONFIRMED.** Current `architecture/wyrd-design.md:1868–1875` requires exactly one exact occurrence and rejects repeated text; it does not permit counting only non-overlapping occurrences.

**Location:** `wyrd-loader/src/extract.rs:626` and `blocks/agent.rs:844`. **Starting conditions/trigger:** the supported JSON source `{"text":"banana"}` is cited at `/text` with quote `ana`. **Expected:** rejection because the string begins at two positions. **Actual:** both occurrence-count paths use `str::matches(...).count()`, which skips overlaps and returns one; `Citation::quote_rejection(1)` accepts it. Loader-backed text and string-valued pull-request pointers share this error.

**Consequence:** a repeated passage is recorded as a unique highlight. **Smallest correction:** use consistent exact occurrence counting that includes overlapping starts, preserves Unicode boundaries and existing case/normalization behavior, and keeps the quote limit. Reuse the existing quote-validation owner rather than maintaining divergent counters. Extend the loader assertions and real hosted JSON citation proof with this overlap case. This is a source-confirmed implementation defect, not merely missing test coverage; no dynamic overlap reproduction was run during review.

### FIND-TASK-001-8 — INCORRECT: ordinary text sources count their own lines twice

**CIT-003: CONFIRMED.** The same citation authority accepts a valid bounded quote appearing once in a supported File/Artifact's cited text.

**Location:** `TenantEvidence::located`, `hosted/evidence.rs:221–227`; loader `units` at `extract.rs:562–565` and `quoted` at `:628–643`. **Starting conditions/trigger:** an uploaded Text File or text Artifact contains `Unique sentence.` once, and a judge quotes it for the whole source or line 1. **Expected:** acceptance and stored quote. **Actual:** extraction `units` already emits `lines(source)` for Text/Markdown/HTML/CSV, then `located` appends the same UTF-8 lines again. Both relevant quote-count branches traverse duplicate units and report two occurrences. `quote_rejection` rejects the valid quote as repeated.

**Consequence:** ordinary file quotes cause futile correction turns and inconclusive required-citation judgments. The duplication predated this change but was harmless to boolean `locates`; the new occurrence-count consumer makes it a current regression. Existing host tests use no quotes and the new sharing-policy quote targets inline JSON, bypassing this producer seam.

**Smallest correction:** ensure the existing host producer supplies each textual location once while preserving canonical extraction and raw-line capabilities. Do not weaken quote uniqueness or introduce another validator. Add focused real hosted uploaded-text/Artifact proof for unique whole-source and line-range quotes, plus an actually repeated quote that remains rejected. This complete producer-to-consumer trace independently confirms the defect; no new file-quote exploit/test was executed in review.

## Validation coverage and rejected concerns

Both selected specialist reports are present. The material credential boundary and material citation addition warranted separate review; no additional deployed-recovery, new-schema or coordination specialist is necessary. A separate fresh checker validated the validator-discovered performance gap. All retained new defects have independent discovery and source validation.

The latest schema-valid held answer is correctly returned when later malformed output or final-turn tool calls exhaust the budget; no finding is retained for those paths. Optional citations, native transforms, final requiredness, per-attempt references, schema narrowing, generated TypeScript and authored Python projections, and ordinary correction/storage assertions were inspected. The quoted schema's nullable model field and optional wire field are consistent; hand-written schema limitations and pull-request in-loop exclusion remain accepted limits, not remediation.

No finding requires reopening the expressly excluded three verification-capacity or eight identity-login tests. No repeated metadata query defect or measured performance regression is inferred from the missing qualification. No new product requirement, speculative hardening, broad refactor, historical RED reconstruction or additional independent bug is added.

## Fresh execution and process

Validator runs, sequential through `mise`:

```sh
mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc "mise run db:migrate:all:inner && WYRD_LOG=info,wyrd_server=debug cargo nextest run --locked -p wyrd-ai --test integration -P journey --run-ignored=all -E 'test(=authoring::local_artifacts_reuse_and_keep_versions) | test(=authoring::multi_component_service_verifies_each_subject) | test(=authoring::pg_tests::definitions_register_all_kinds)'"
mise exec -- cargo nextest run --locked -p wyrd-skald-agent --test integration -E 'test(=structured_output::a_reviewed_answer_is_corrected_inside_the_budget) | test(=structured_output::an_exhausted_review_returns_the_last_valid_answer)'
```

Both migration owners pass. Authoring **3/3 PASS**, run `92d7f779-0197-444a-930f-32996f054688`. Skald **2/2 PASS**, run `e3095c4f-7907-4340-88bb-23a9d63dbd76`. The domain report records two freshly passing exact security journeys and its tracing marker check. Broader Rust/Python/TypeScript, lint/type/codegen/docs/dependency results remain supplied task evidence rather than new validator reruns. Later fixture changes do not authorize claiming the unrerun Rust groups freshly passed; final targeted building-block proof is recorded separately.

TDD remains **VIOLATED** for original redirect handling and the disclosed quote field/schema, occurrence matching, host validation and required-citation rule written alongside tests. The correction turn's recorded test-first evidence remains distinct. No production changes or fabricated RED are requested to repair history. Source and current authority inputs were left intact.
