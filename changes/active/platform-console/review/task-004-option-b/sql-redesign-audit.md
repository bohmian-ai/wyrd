# TASK-004 — Backend SQL audit and Option B redesign

**Disposition: REJECTED — FIX_REQUIRED. Hold TASK-005.**

Replace the product SQL implementation at its owners. Preserve the existing authenticated query infrastructure, bounded execution, typed HTTP surfaces, and useful behavioral coverage. The finalized design packet already establishes the required behavior. The remediation needs to restore that design without introducing another SQL abstraction framework.

There is one architectural decision requiring explicit resolution before implementation. The cleanest group-members query needs native Variant array cardinality. The pinned DataFusion fork does not provide it, and Wyrd's current architecture prohibits adding a Wyrd-local Variant function. I recommend implementing that capability in the DataFusion fork, subject to approval of the dependency change.

**This is a static audit and proposed redesign.** No builds, tests, Cargo, pnpm, scripts, benchmarks, or EXPLAIN executions were performed. No repository files were modified. The workspace is read-only, so the complete report and proposed remediation amendments are provided below.

---

# 1. Authority and acceptance criteria

The following are the governing sources for this redesign.

| Reference | Authority |
|---|---|
| [UI architecture](changes/active/platform-console/design/ui-architecture.md) | Investigation behavior, independent requests, Verify budgets, caching, pagination and SQL ownership |
| [Backend reads](changes/active/platform-console/design/backend-reads.md) | Observe, Execution and Trace projections, analytical budgets and optional reads |
| [Product reads](changes/active/platform-console/design/product-reads.md) | Home, starter dashboards, selection and execution budgets |
| [Approved specification](changes/active/platform-console/spec.md) | READ-1–3, Q-1–6, DATA-1, PERF-1–2 |
| [RUM SQL](crates/wyrd/wyrd-server-analytics/src/rum/sql.rs) | Product SQL implementation precedent |
| [RUM service](crates/wyrd/wyrd-server-analytics/src/rum/service.rs) | Authorization, execution, pagination and typed projection precedent |
| [Option B remediation](changes/active/platform-console/review/task-004-option-b/remediation.md) | Five ordered remediation slices |
| [Bifrost architecture](architecture/bifrost-design.md) | Analytical ownership, visibility, Variant semantics and execution boundaries |

The specification incorporates the design packet's numerical budgets as enforceable limits through READ-1. They are acceptance ceilings, not measured results.

## 1.1 Source notation

The audit uses these abbreviations for line references.

| Prefix | File |
|---|---|
| V | [verification/control/search.rs](crates/wyrd/wyrd-server-verification/src/control/search.rs) |
| OS | [observe/sql.rs](crates/wyrd/wyrd-server-analytics/src/observe/sql.rs) |
| O | [observe/service.rs](crates/wyrd/wyrd-server-analytics/src/observe/service.rs) |
| A | [analytics/service.rs](crates/wyrd/wyrd-server-analytics/src/analytics/service.rs) |
| F | [query/floor.rs](crates/wyrd/wyrd-server-analytics/src/query/floor.rs) |
| C | [query/collect.rs](crates/wyrd/wyrd-server-analytics/src/query/collect.rs) |
| R | [rum/sql.rs](crates/wyrd/wyrd-server-analytics/src/rum/sql.rs) |
| RS | [rum/service.rs](crates/wyrd/wyrd-server-analytics/src/rum/service.rs) |
| B | [Option B remediation](changes/active/platform-console/review/task-004-option-b/remediation.md) |

All budgets below use the tuple **HTTP / browser waves / Bifrost statements / engine waves**.

---

# 2. Executive audit findings

The fundamental problem is SQL ownership and the absence of a shared, checked analytical selection model.

| Finding | Severity | Primary owner |
|---|---|---|
| Recursive Variant cardinality search in group membership | Blocker | Verification and DataFusion |
| Three independently authored execution-selection queries plus Home's fourth implementation | Blocker | Analytics query |
| Verify review dependencies inferred from raw SQL substrings | High | Predicate compiler |
| Observe silently discards invalid structured selections | Blocker | Observe |
| Trace results omit non-root Services | High | Observe |
| Exact log lookup accepts a two-second window | High | Observe |
| Trace correlation lacks authoritative whole-trace bounds | High | Observe and wire contract |
| Overview runs unnecessary percentiles for three sections | High | Observe |
| Metrics collapse incompatible identities and discard grouping keys | Blocker | Observe |
| Histogram compatibility and cumulative semantics are incomplete | Blocker | Observe |
| Attribute discovery samples arbitrary records | High | Observe |
| Facet continuation permits offsets and silent restart | High | Observe and Verification |
| Nanosecond windows become microsecond SQL binds | High | Analytics query |
| Missing or malformed projected data becomes successful zero or disappears | Blocker | Analytics query |
| Keyed collection repeats execution setup and reconstructs JSON cells | High | Analytics query |
| Existing EXPLAIN evidence analyzes a surrogate query | Blocker | Verification tests |
| Measurement excludes catalog activity it must detect | Blocker | Verification tests |

Several existing implementations have the correct **relational idea**. Their ownership, projection, validation, or proof is defective. Replacing the rejected SQL should preserve those correct ideas.

---

# 3. Complete read-budget inventory

## 3.1 Verify

Authority: `ui-architecture.md:369–440`, `spec.md:70–82`, `backend-reads.md:22–48`.

| Interaction | HTTP | Browser | Bifrost | Engine |
|---|---:|---:|---:|---:|
| Search page | 1 | 1 | 1 | 1 |
| Timeline and verdicts together | 1 | 1 | 1 | 1 |
| Top Verifiers alone | 1 | 1 | 1 | 1 |
| Complete summary | 1 | 1 | ≤2 | 1 |
| One facet | 1 | 1 | 1 | 1 |
| F compatible facets | 1 | 1 | ≤F | 1 |
| Default entry, status and verdict open | 3 | 1 | ≤5 | 1 |
| Entry with facets closed | 2 | 1 | ≤3 | 1 |
| Page, sort or regroup | 1 | 1 | 1 | 1 |
| Collapse facet | 0 | 0 | 0 | 0 |

The Verify table explicitly specifies HTTP, browser waves and statements. The single analytical wave follows from the independent queries and shared counting rules.

Displayed Verifier names may require one batched registry lookup per applicable operation. Count it separately.

## 3.2 Execution

Authority: `backend-reads.md:146–221`.

| Interaction | HTTP | Browser | Bifrost | Engine |
|---|---:|---:|---:|---:|
| Completed direct execution with definition | 2 | 2 | 4 | 4 |
| Running ungrouped execution, definition and invocations | 3 | 2 | 3 | 2 |
| Running status poll | 1 | 1 | 1 | 1 |
| Waiting poll with approvals | 1 | 1 | 2 | 2 |
| Additional invocation or publication page | 1 | 1 | 2 | 2 |
| Direct details after loaded status | 1 | 1 | 3 | 3 |
| Selected input slot | 1 | 1 | 1 | 1 |
| Group-member page | 1 | 1 | **1** | **1** |
| Selected drift requirement | 1 | 1 | ≤2 | ≤2 |
| Review association | 1 | 1 | 1 | 1 |
| Queued PR report including finding | 5 | 3 | ≤9 | ≤7 |
| Publication and supported text preview with approvals | 2 | 2 | ≤4 | ≤4 |
| Local graph or inspector changes | 0 | 0 | 0 | 0 |

The execution owner retains its existing branch-specific authorization accounting. The group-member budget cannot be increased to two statements as an implementation convenience.

## 3.3 Observe and Trace

Authority: `backend-reads.md:50–144`.

| Interaction | HTTP | Browser | Bifrost | Engine |
|---|---:|---:|---:|---:|
| Eight Overview sections | 8 | 1 | 8 | 1 |
| Both Overview selectors | 1 | 1 | 2 | 1 |
| Logs page and timeline | 2 | 1 | 2 | 1 |
| Log detail | 1 | 1 | 1 | 1 |
| Logs with selected deep-linked record | 3 | 1 | 3 | 1 |
| Traces page and complete summary | 2 | 1 | ≤5 | ≤2 |
| Spans page and complete summary | 2 | 1 | ≤4 | 1 |
| Trace search page alone | 1 | 1 | ≤2 | ≤2 |
| Span or log page alone | 1 | 1 | 1 | 1 |
| Shared trace summary | 1 | 1 | ≤3 | 1 |
| One facet or attribute discovery | 1 | 1 | 1 | 1 |
| F compatible facets | 1 | 1 | ≤F | 1 |
| Trace waterfall page | 1 | 1 | 1 | 1 |
| Trace with exact selected span | 2 | 1 | 2 | 1 |
| Load More or another uncached span | 1 | 1 | 1 | 1 |
| Loaded view changes, zoom or close | 0 | 0 | 0 | 0 |

## 3.4 Metrics

Authority: `backend-reads.md:76–82,114–121`, B:1206–1325.

| Interaction | HTTP | Browser | Bifrost | Engine |
|---|---:|---:|---:|---:|
| Names and recorded points | 2 | 1 | 2 | 1 |
| Names alone | 1 | 1 | 1 | 1 |
| Recorded points alone | 1 | 1 | 1 | 1 |
| Ungrouped numeric chart | 1 | 1 | 1 | 1 |
| Grouped chart or histogram | 1 | 1 | ≤2 | ≤2 |
| Individually labeled series | 1 | 1 | ≤3 | ≤2 |
| Group keys | 1 | 1 | 1 | 1 |
| Cadence, when requested | 1 | 1 | 1 | 1 |
| Empty group selection | 1 | 1 | 1 | 1 |

The ceiling is 20 plotted series, falling back to the top ten when more than 20 exist, with a 16 MiB plot ceiling.

## 3.5 Home

Authority: `product-reads.md:85–126,156–172`.

| Interaction | HTTP | Browser | Bifrost | Engine |
|---|---:|---:|---:|---:|
| Open with starters | 5 | 2 | 5 | 2 |
| Open with saved dashboard | 5 | 2 | 3+D | max(2, ceil(D/4)) |
| Empty or refused selection | 4 | 1 | ≤3 | ≤2 |
| Change range with selection and inventory cached | ≤3 | 1 | 3+D | max(2, ceil(D/4)) |
| Services ranking and trends | 1 | 1 | ≤2 | ≤2 |
| Recent failures | 1 | 1 | 1 | 1 |
| Starter execution alone | 1 | 1 | 2 | 1 |
| Saved dashboard execution alone | 1 | 1 | D | ceil(D/4) |
| Presentation-only change | 0 | 0 | 0 | 0 |

`D` counts distinct executable reads after binding and deduplication. Empty Services saves one statement. When `D=0`, omit dashboard execution.

All domains add one preceding session request and browser wave on cold entry. Fresh cache hits cost zero. Existing permission checks and prescribed metadata work are measured separately.

---

# 4. The RUM precedent

The canonical model is already present.

## 4.1 What RUM gets right

| Source | Pattern to adopt |
|---|---|
| R:18–37 | Table and scope constants, small `Statement { sql, params }` |
| R:54–115 | Typed cursor positions instead of interchangeable strings |
| R:118–148 | One struct owns an application's validated selection and binds |
| R:151–184 | Opaque cursor validation against the original selection |
| R:193–244 | Group membership and continuation are expressed at the appropriate relational stage |
| R:259–296 | Deterministic multi-column continuation |
| R:320–355 | Grouped continuation using aggregate ordering |
| R:451–514 | Direct analytical statements and meaningful aggregation stages |
| RS:892–916 | Authorization and source resolution precede execution |
| RS:1277–1371 | Independent section outcomes |
| RS:1441–1488 | Lookahead, execution and collection ownership |
| RS:1495–1529 | Typed projection |
| RS:2101–2205 | Central column extraction |

The important characteristics are immediately recognizable:

- SQL lives in `sql.rs`.
- One struct owns the validated query context.
- Methods describe the requested product operation.
- Every statement has explicit parameters.
- The service executes, projects and assembles the response.
- Pagination follows the actual ordering tuple.

## 4.2 What should remain specific to RUM

RUM has its own authorized application context. Verify and Observe must retain authenticated caller admission.

Do not copy RUM's microsecond binding into nanosecond telemetry operations. Do not copy permissive count conversion where TASK-004 requires checked projections.

The precedent establishes structure and ownership. The approved read contract determines semantics.

---

# 5. Endpoint-by-endpoint audit — Verify and Execution

## 5.1 Verify search

**Budget:** `1/1/1/1`.

**Current implementation:** V:147–370, 1301–1397, 1399–1501, 1589–1745.

The implementation builds a selected execution population from inputs, status events, checkpoints and results. It applies structured filters, optional predicates, grouping, ordered continuation and a lookahead row. It optionally resolves Card labels in a batch.

### Findings

1. **The service method owns the entire SQL construction lifecycle.** It mixes validation, authorization context, cursor decoding, SQL, Workbench transfer, collection, label resolution and cursor construction.
2. V:175–278 manually assembles two versions of essentially the same query.
3. V:255–263 reconstructs the cursorless selection by subtracting a clause count. This is dependent on construction order.
4. V:1301–1313 uses `lower.contains(...)` against raw predicate text. A literal such as `status = 'head'` activates a review join.
5. V:1319–1397 independently implements the same checkpoint-selection model three times.
6. V:246–247 fabricates five null review columns when enrichment is omitted. A projection dependency should be explicit.
7. V:294–295 silently drops malformed rows.
8. V:1639–1641 reduces time precision.
9. V:1722–1725 fabricates `pending` and `direct` when required fields cannot be decoded.
10. V:153–155 clamps invalid page limits instead of validating them.

**Retain:** deterministic ordering, nullable sort handling, exact IDs, bounded lookahead and batched labels.

**Replace with:** `VerifySql::page`, shared selected-result SQL, typed continuation and checked projection.

## 5.2 Verify summary — timeline

**Budget:** `1/1/1/1`, shared with verdicts.

**Current implementation:** V:379–503, 1168–1191.

The query groups by `date_bin` and nullable verdict. Rust derives aligned execution counts and failure rates.

### Findings

- The grouped population is the correct starting point.
- SQL selection is reconstructed independently from search.
- Predicate compilation is repeated across summary statements.
- Bucket generation silently stops at 1,000 elements.
- Invalid bucket timestamps disappear.
- Counts can silently become zero.
- `pass`, `passed`, `fail`, `failed`, `error` and `errored` are treated as interchangeable verdict values.

The actual [VerificationVerdict](crates/wyrd-spec/src/verification.rs#L164) enum contains `passed`, `failed` and `inconclusive`. Execution lifecycle errors belong to `VerificationExecutionStatus`.

The current SQL cannot correctly distinguish every terminal execution without a verdict from unfinished work.

**Replacement:** one grouped query over bucket, selected verdict and lifecycle classification where needed. Rust exhaustively maps the correct enums.

## 5.3 Verify summary — verdicts

**Budget:** zero additional statements when timeline is requested. Otherwise `1/1/1/1`.

**Current implementation:** V:402–419, 440–493.

The existing implementation derives verdict totals from the timeline result.

**Finding:** this is a correct reuse of a grouped population. Retain it.

When verdicts are requested alone, omit unnecessary bucket computation and aggregate by verdict directly.

## 5.4 Verify summary — top Verifiers

**Budget:** one independent analytical statement in the summary wave.

**Current implementation:** V:420–437, 505–534, 1199–1222.

The SQL groups by Verifier UID, orders failed count, total count and UID, and limits to 20.

### Findings

- Independent execution and batched label resolution are appropriate.
- `verdict IN ('fail', 'failed', 'error')` does not correspond to the actual verdict enum.
- Its interpretation of failure differs from the timeline.
- It recompiles the selection.
- Malformed UIDs and counts can disappear during projection.

**Replacement:** use the shared failure definition, one UID aggregation and one optional batch lookup.

## 5.5 Verify facet values

**Budget:** `1/1/F/1`.

**Current implementation:** V:545–660, 1230–1267, 1516–1581.

The implementation performs one aggregation per field and removes the field's structured selection.

### Findings

- The predicate is compiled once during preliminary checking and again for every field.
- Duplicate requested fields can issue duplicate statements.
- Cursor validation does not require the corresponding field to be requested.
- The cursor contains an offset.
- The context includes the field's own selection, causing unnecessary invalidation.
- The cursor does not include the limit.
- Counts are grouped before pagination, but continuation uses `OFFSET`.
- Invalid limits are clamped.
- The `__null__` verdict transport convention leaks into SQL selection logic.

**Replacement:** one validated population, one statement per distinct requested field, typed `(count,value)` continuation after grouping.

## 5.6 Execution input slot

**Budget:** `1/1/1/1`.

**Current implementation:** V:704–741.

```sql
SELECT to_json(inputs -> $2) AS slot_value,
       subject_kind, subject_name, subject_version, subject_card_uid
FROM bifrost.verification.execution_inputs
WHERE execution_id = $1
LIMIT 1
```

This is already close to the desired shape.

### Findings

- V:727 silently converts malformed JSON into a successful string.
- A named input must be distinguished from internal group or schedule selectors.
- Missing fields and recorded JSON null require separate handling.
- The explicit parent check at V:725 must remain in addition to analytical row visibility.

**Replacement:** retain the single-slot projection, validate the allowed input form, decode strictly and preserve recorded null.

## 5.7 Execution group members

**Budget:** exactly `1/1/1/1`.

**Current implementation:** V:750–933.

This is the clearest example of the rejected design.

The current checkout contains six named CTEs:

1. `parent`
2. `probe`
3. `parent_total`
4. `page_ordinals`
5. `page_refs`
6. `members`

The recursive `probe` performs up to 32 binary-search iterations against a theoretical array range ending at 4,294,967,296. It then unions a special parent record with member records and sorts them. Rust separates the records and sorts the members again.

### Findings

- V:783–814 implements a storage-format operation through recursive SQL.
- V:795–809 repeatedly evaluates indexed Variant expressions.
- V:815–820 reconstructs cardinality through a scalar subquery.
- V:821–833 introduces separate stages for a bounded ordinal range and extraction.
- V:834–850 contains the correct exact-pair join buried inside unnecessary machinery.
- V:851–861 uses a tagged union and manually aligned null columns to retain the parent.
- V:865–910 requires an additional Rust row protocol.
- V:924 sorts again.
- A wrong origin or missing slot can collapse into a successful empty selection.
- V:919 authorizes the explicit parent after decoding member data. Analytical visibility must already restrict every contributing scan.

The current checkout no longer contains the earlier `strpos` membership implementation. That historical approach is explicitly listed for deletion at B:327–333.

**Critical finding:** B:317 is itself responsible for the recursive approach. It mandates bounded indexed existence probes. That instruction must be replaced at its source.

The exact replacement is in Section 8.

## 5.8 Execution drift

**Budget:** `1/1/≤2/≤2`.

**Current implementation:** V:941–1052, 1358–1397.

The first statement resolves an execution, binding and selected result. The second finds up to 30 predecessors from the same binding.

### Findings

- Two separate copies of selected-result SQL.
- The first query obtains the selected window but does not establish that the requested requirement belongs to that result.
- The historical output join uses `result_id` alone, although the output table carries both identities.
- The history query serializes every requirement from each selected output.
- V:1010–1044 walks arbitrary JSON and silently discards malformed structures.
- Missing output may remove a predecessor through the inner join.
- The predecessor tuple itself is correct and should be retained.
- Precision loss in the continuation timestamp can affect strict ordering.

**Replacement:** exact selected execution and requirement first, then a bounded selection of 30 predecessor pairs joined to their exact outputs. Decode the retained requirement contract once at the Verification owner.

## 5.9 Execution review association

**Budget:** `1/1/1/1`.

**Current implementation:** V:1059–1099.

The implementation left-joins a retained input to `pull_request_reviews` using execution ID and Verifier UID.

### Findings

- The immutable association is the correct source.
- The endpoint currently accepts only execution ID. It cannot independently verify an expected repository, PR and generation supplied by an investigation link.
- It does not explicitly restrict the source to a pull-request execution.
- `LIMIT 1` conceals unexpected multiplicity.
- Missing generation defaults to an empty string.
- A left join followed by rejection of a missing review can be expressed as a direct inner join.

The GitHub table distinguishes `full_name` from `repository_policy_ref['name']`. Preserve their separate meanings.

**Replacement:** select the immutable association by exact execution and Verifier, enforce retained parent identity, and validate any supplied review context against the recorded association.

---

# 6. Endpoint-by-endpoint audit — Observe and Trace

## 6.1 Shared Observe SQL

**Current implementation:** OS:15–415.

The file contains constants, helpers, schemas, predicates, facet expressions and cursor support. The actual endpoint SQL is predominantly embedded in `observe/service.rs`.

That reverses the RUM ownership pattern.

### Cross-cutting findings

| Location | Defect |
|---|---|
| OS:24–50 | Duplicate timestamp and parameter helpers |
| OS:70–151 | Independently maintained string column schemas |
| OS:190–235 | Invalid status and kind selections silently discarded |
| OS:243–251 | Saturating duration conversion conceals invalid values |
| OS:254–262 | Generic trace/span filters can reach unsuitable signal schemas |
| OS:254–262 | Encoding the stored ID in predicates can impede native identity pruning |
| OS:285–334 | Dynamic keys interpolated into SQL after manual string checks |
| OS:340–415 | Generic string cursor positions with incomplete operation-specific validation |
| O:59–83 | Execution wrapper duplicates Verification |
| O:1983–2174 | Duplicated buckets and permissive projections |

The most serious behavior is an invalid filter producing a broader successful query.

## 6.2 Overview — all eight sections

**Budget:** each section `1/1/1/1`; complete Overview `8/1/8/1`.

Authority: `backend-reads.md:85–90`, B:1152–1204.

| Section | Current SQL | Audit and replacement |
|---|---|---|
| Requests | O:114–181 | Computes count, errors and all three percentiles. Select count and errors only. |
| Error rate | O:114–181 | Repeats the same expensive percentile work. Return counts and derive percentage once. |
| Latency | O:114–181 | Computes all measurements. Select p50, p95 and p99 only. |
| Trace totals | O:182–199 | Correct span, distinct trace and error aggregation. Replace generic totals map with typed fields. |
| Log totals | O:200–222 | Builds span filters before compiling log filters. Compile only the relevant signal. Return typed log counts. |
| Services | O:223–241 | Duplicates Home ranking. Use a shared named-operation ranking builder. |
| Service count | O:242–256 | Correct distinct nonempty names. Replace generic map and optional first-row extraction. |
| Failures | O:257–272 | Latest error spans. Add deterministic trace and span identity tie-breakers and use the common span projection. |

The server already accepts nested filters. The UI currently sends first-value, top-level selectors in `spa/features/observe/ObservePage.tsx:379–393`.

The required request is:

```json
{
  "from": "2026-12-23T12:00:00Z",
  "to": "2026-12-23T18:00:00Z",
  "section": "requests",
  "filters": {
    "services": ["checkout", "payments"],
    "environments": ["production", "staging"]
  }
}
```

Preserve every selected value.

## 6.3 Overview selectors

**Budget:** `1/1/2/1`.

**Current implementation:** O:281–314.

Two independent distinct-value queries run concurrently, bounded at 200.

### Findings

- The statement count and parallel execution are appropriate.
- The queries belong in `ObserveSql`.
- `try_join!` makes the selector response fail as a unit.
- Projection silently drops malformed values.

Retain one optional request. Do not preload selectors with Overview.

## 6.4 Logs search

**Budget:** `1/1/1/1`.

**Current implementation:** O:320–430.

The list applies an absolute time window, structured filters and a timestamp/row-ID continuation.

### Findings

- `coalesce(body_text, to_json(body))` reads sensitive structured bodies across the result page.
- Native `body_text` is already stored separately from Variant bodies. See [logs/records.rs](crates/vala/bifrost-storage/src/tables/logs/records.rs#L32).
- Workbench transfer is reconstructed by slicing the WHERE clauses.
- The page and cursor machinery duplicates Verify and Spans.
- Malformed rows disappear through `filter_map`.
- The keyset wraps stored IDs in `encode` instead of comparing native binary identities.

**Replacement:** project summary fields and recorded text preview only. Defer structured payload and attributes to exact detail.

## 6.5 Logs timeline

**Budget:** `1/1/1/1`.

**Current implementation:** O:436–484.

One statement groups by interval and normalized severity.

The relational structure is appropriate.

### Findings

- Duplicate time/filter construction.
- The severity definition must agree with filtering and display.
- Missing counts and timestamps are silently normalized.
- The Rust bucket grid can diverge from the SQL origin.

**Replacement:** reuse `ObserveSql`'s log selection and shared `BucketInterval`.

## 6.6 Log detail

**Budget:** `1/1/1/1`.

**Current implementation:** O:490–534.

The query searches a two-second interval around the supplied record timestamp.

### Findings

An exact log identity is `(time_unix_nano, wyrd_row_id)`. Searching ±1 second accepts an incorrect timestamp for a known row ID.

The server should resolve the exact pair:

```sql
WHERE time_unix_nano = $1::timestamptz
  AND wyrd_row_id = decode($2, 'hex')
```

The detail owns the authorized structured body, attributes and relationships. A malformed or unrelated identity must fail explicitly.

## 6.7 Trace search

**Budget:** `1/1/≤2/≤2`.

**Current implementation:** O:541–696, 2099–2117.

The query first qualifies trace IDs using matching spans. It then aggregates all available spans of those IDs, including spans outside the search window.

This is the correct fundamental approach.

### Findings

- O:615–635 joins qualifying traces to whole-history spans.
- O:640–641 joins the qualifying relation again just to obtain matching counts.
- O:626 computes duration through epoch arithmetic and floating conversion.
- O:601 defaults a malformed duration cursor to zero.
- O:646–654 duplicates the final query for Workbench.
- O:2102–2103 creates `services` from `root_service` alone.
- The query does not return all distinct participating Services.
- No static inspection can establish actual file pruning for the full-history join.

**Replacement:** carry the matching count into the whole-trace aggregation, collect distinct nonempty Services there, order globally and page once.

The intended implementation costs **one statement in one wave**, below the allowed ceiling, contingent on correct pruning.

## 6.8 Trace summary

**Budget:** `1/1/≤3/1`.

**Current implementation:** O:857–1012.

Three concurrent statements calculate:

1. Matching span counts and errors by bucket.
2. Whole-window matching spans, distinct traces and errors.
3. Whole-trace duration percentiles by bucket and overall.

The three-query design is justified.

### Findings

- The third statement independently authors trace qualification.
- It duplicates whole-trace duration calculation.
- Duration calculation uses floating epoch conversion.
- `try_join!` discards successful summary sections when one fails.
- O:930 defaults a missing aggregate row to `(0,0,0)`.
- The response lacks independent section problems.
- Per-bucket and overall percentiles correctly use grouping sets. Retain that approach.

**Replacement:** one shared qualifying-traces definition, one shared duration definition, three independent outcomes assembled into a typed response.

## 6.9 Spans search

**Budget:** `1/1/1/1`.

**Current implementation:** O:702–847.

It selects matching spans, globally orders them by start or duration and breaks ties with trace and span IDs.

### Findings

The underlying population and ordering are appropriate.

The implementation repeats:

- Filter binding.
- SQL direction and comparison handling.
- Cursor decoding.
- Multi-key continuation.
- Cursorless SQL construction.
- Lookahead and truncation.
- Tolerant row conversion.

**Replacement:** retain a single ordered selection with typed `SpanMark` and common page handling.

## 6.10 Observe facet values

**Budget:** `1/1/F/1`.

**Current implementation:** O:1019–1130, OS:285–334.

### Findings

- O:1077–1080 accepts a decimal offset and silently restarts at zero when parsing fails.
- O:1087 uses SQL `OFFSET`.
- Repeated fields can issue repeated work.
- The full predicate is validated before dispatch and recompiled for each facet.
- Unsupported structured fields may disappear rather than refusing the request.
- Dynamic attribute names are interpolated into SQL.
- Generic `->>` coercion permits distinct native values to become the same displayed string.
- The cursor does not bind tenant, population, field, search or ordering.

This endpoint violates both the pagination and filter contracts.

**Replacement:** use the same grouped keyset implementation as Verify, with Observe-specific field expressions.

## 6.11 Observe attribute keys

**Budget:** `1/1/1/1`.

**Current implementation:** O:1137–1195, 2051–2071.

```sql
SELECT to_json(attributes), to_json(resource_attributes)
FROM ...
WHERE ...
LIMIT 200
```

Rust parses the first 200 rows, searches keys and infers observed types.

### Findings

This is an arbitrary sample.

A relevant key on record 201 is invisible. A key can be reported as numeric when later authorized records contain strings. Name search happens after sampling. Native Variant type information can also be lost through JSON conversion.

The design explicitly requires observed native types and mixed-type handling.

**Replacement:** perform one authorized, range-pruned discovery read over the applicable attribute columns. Aggregate key/type information using actual Variant values. Bound the returned key set.

The current fork does not expose a general Variant object-key enumeration SQL function. Section 10.5 addresses the implementation consequence.

## 6.12 Trace spans page

**Budget:** `1/1/1/1`.

**Current implementation:** O:1683–1793.

Correct existing behavior includes native trace-ID equality, 10,000-row paging, one lookahead and highlight-only predicates.

### Findings

- The cursor context contains only the trace ID.
- Highlight timestamps are reduced to microseconds.
- Partially supplied highlight bounds are silently ignored.
- The response omits the whole-trace bounds needed by correlated logs.
- The projection silently replaces a missing end timestamp with start time.
- The current UI computes trace bounds from loaded pages and applies an arbitrary time margin.

**Replacement:** calculate whole-trace bounds before continuation and limit in the same statement. Return them with the page.

## 6.13 Exact span detail

**Budget:** `1/1/1/1`.

**Current implementation:** O:1800–1850.

The exact binary `(trace_id, span_id)` lookup is correct.

### Findings

- It duplicates the waterfall projection.
- It uses the same permissive extraction helpers.
- An exact selected span's recorded bounds should be consumed directly by span-scoped logs.

Retain this endpoint as an independent operation. Never require the selected span to appear on an already loaded waterfall page.

---

# 7. Endpoint-by-endpoint audit — Metrics and Home

## 7.1 Metric names

**Budget:** `1/1/1/1`.

**Current implementation:** O:1201–1250.

```sql
SELECT metric_name,
       min(metric_type),
       min(unit),
       min(aggregation_temporality),
       count(*)
FROM bifrost.metrics.points
...
GROUP BY metric_name
```

### Findings

This query can manufacture a metric identity that never existed.

For example, a gauge measured in seconds and a histogram measured in milliseconds can independently contribute different minimum fields.

`is_monotonic` is missing entirely.

**Replacement:** group by the complete metric identity. Return every distinct authorized identity with its count.

## 7.2 Recorded metric points

**Budget:** `1/1/1/1`.

**Current implementation:** O:1256–1376.

### Findings

- The selection uses only `metric_name`.
- Different metric identities can be combined.
- `wyrd_row_id` is returned under the name `series_key`.
- A record identity and a series fingerprint are different values.
- `CAST(int_value AS DOUBLE)` loses exact integers for sufficiently large observations.
- Temporality and monotonicity are omitted.
- Cursor context cannot bind an exact metric identity.

The physical [metrics points schema](crates/vala/bifrost-storage/src/tables/metrics/points.rs#L117) provides the necessary fields.

**Replacement:** return recorded row identity and series identity separately. Preserve original numeric representation and the complete metric identity.

## 7.3 Metric series

**Budget:** ungrouped numeric `1/1/1/1`; grouped or histogram `1/1/≤2/≤2`.

**Current implementation:** O:1385–1637, 2178–2406.

This is the other major implementation requiring replacement.

### SQL findings

| Location | Defect |
|---|---|
| O:1404 | `group_by.first()` discards every subsequent grouping key |
| O:1420 | Null groups collapse into literal `"(none)"` |
| O:1422 | Histogram detection is mixed into group selection without complete identity validation |
| O:1442–1452 | Empty results invent `gauge` |
| O:1461–1464 | Mutable default identity and raw aggregation string |
| O:1477 | A missing series ID falls back to a display label |
| O:1518–1521 | Repeated `lag()` expressions with incomplete partition and ordering |
| O:1529–1538 | Every numeric aggregate is computed regardless of request |
| O:1529–1530 | Minimum type and unit collapse incompatible identities |
| O:1550–1568 | Histogram discovery can perform an unnecessary scalar aggregation first |
| O:1591 | Unsupported aggregation silently becomes average |
| O:1608–1610 | Only one grouping column reaches the response |

### Rust aggregation findings

| Location | Defect |
|---|---|
| O:2203–2210 | Missing identity and temporality become defaults |
| O:2216 | Missing histogram sum becomes zero |
| O:2220–2222 | Compatibility checks lengths and count decreases without confirming bound values |
| O:2233 | Negative histogram sum differences are clamped |
| O:2257–2264 | Incompatible bucket counts can be ignored while sum and count still accumulate |
| O:2270 | Cumulative nonmonotonic sums are treated as ordinary observations |
| O:2308, 2325 | Unsupported operations default to average |
| O:2334–2362 | Invalid values silently disappear from arrays |
| O:2370 | A numeric index is converted through formatting and string parsing |

A histogram with bounds `[1, 10]` is incompatible with one using `[5, 100]`, even though the bucket arrays have the same length.

The current code can combine them.

**Replacement:** complete metric selection, typed grouping tuples, SQL aggregation for scalar measurements and one checked Rust histogram accumulator.

## 7.4 Metric group keys

**Budget:** `1/1/1/1`.

**Current implementation:** O:1643–1673.

The query reads 100 arbitrary point attribute maps and extends a set of two predefined fields.

### Findings

- Arbitrary sampling.
- Name-only selection.
- No exact metric identity.
- Resource attributes omitted.
- Discovery depends on scanning payload JSON rather than native attributes.
- The response has no indication of incomplete discovery.

**Replacement:** reuse the attribute discovery owner with an exact metric population. Request it only when the grouping control opens.

## 7.5 Home Services and trends

**Budget:** `1/1/≤2/≤2`.

**Current implementation:** O:1859–1972.

The main ranking uses the correct population, ordering and limit. The second statement computes trends for ranked names. Ranking survives a failed trend read.

### Findings

- O:1866–1878 duplicates Overview Services.
- O:1915 repeats the operations predicate instead of reusing `NAMED_OPERATIONS`.
- O:1882 silently drops malformed ranked Services.
- O:1924–1930 silently drops malformed trends.
- O:2078 turns missing error percentage into zero.
- Workbench metadata represents the ranking alone.

**Replacement:** one shared Service ranking statement and one dependent trend statement. Keep independent ranking delivery.

## 7.6 Home recent failures

**Budget:** `1/1/1/1`.

The UI reuses Verify search, as required.

The current Home selection includes `fail`, `failed` and `error` spellings in `HomePage.tsx:82–156`.

**Replacement:** select the ten newest actual failed judgments using the canonical verdict semantics. Preserve selected result identity and resolve distinct Verifier labels once.

Do not add a Home-specific execution query.

## 7.7 Home starter operations

**Budget:** one of two concurrent starter statements.

**Current implementation:** A:2962–2978, 3003–3031.

The SQL counts named server, consumer or root spans across all Services.

The population is correct. The predicate is independently copied from Observe.

**Replacement:** reuse the named-operation SQL definition and the dashboard's existing range and bucket parameters.

## 7.8 Home starter verification outcomes

**Budget:** one of two concurrent starter statements.

**Current implementation:** A:2978–3002.

The query:

1. Selects executions with results in the requested completion range.
2. Repeats the completion-range subquery to select checkpoint candidates.
3. Selects checkpoint result IDs.
4. Joins results again.
5. Discards null joined results.
6. Groups selected completions by verdict.

### Findings

- Three textual references to the results relation.
- Duplicate completion-range subqueries.
- A left result join followed by an effective inner-join condition.
- A separate implementation of checkpoint selection.
- An unnecessary repeated checkpoint condition.
- The completion-time dimension itself is correct.

**Replacement:** drive from range-qualified results, join authorized input identity and shared winning checkpoint selection, and aggregate by completion bucket and verdict.

A result completed in the window must remain eligible even when its input was recorded before the window.

## 7.9 Dashboard selection and execution

**Current implementation:** A:1630–1646, 2413–2454, 2572–2630, 2653–2811, 2812–2955, 3061–3079.

Preserve:

- Saved revision resolution.
- Existing authorization.
- Batched chart pins.
- Batched query pins.
- Deduplication after binding.
- Four concurrent reads.
- Cancellation on drop.
- Independent panel results.
- 5,000 rows per panel.

Correct:

- Starter preset requests can currently be combined with generic batches, family populations or scope, undermining the named preset's exact behavior.
- A missing pinned chart revision can abort the entire operation at A:2831–2839.
- Deduplication serializes the executed query again when reassembling each panel at A:2900–2935.
- Unset, explicitly empty and refused selections must remain distinct.

The dashboard executor is valuable existing infrastructure. Retain it.

---

# 8. Authoritative SQL architecture

## 8.1 Ownership

Use this minimal structure.

```text
wyrd-server-analytics/src/
├── query/
│   ├── mod.rs
│   ├── floor.rs
│   ├── collect.rs
│   └── executions.rs
├── observe/
│   ├── sql.rs
│   └── service.rs
├── analytics/
│   └── service.rs
└── rum/
    ├── sql.rs
    └── service.rs

wyrd-server-verification/src/control/
├── search.rs
└── sql.rs
```

The two new files have demonstrated responsibilities:

- `query/executions.rs` owns the selected-result relation shared across crates.
- `control/sql.rs` owns Verify-specific SQL, following the RUM pattern.

Keep reusable small query primitives in the existing analytics query module. Avoid introducing a generic SQL framework or query-builder dependency.

## 8.2 Canonical ownership table

| Concept | Single owner |
|---|---|
| Statement and positional binds | `analytics::query` |
| Timestamp, integer, string, float and list parameters | `analytics::query` |
| UTC interval resolution and grid | `query::floor::BucketInterval` |
| Predicate parsing, field resolution and typing | `query::floor` |
| Selected execution and checkpoint semantics | `query::executions` |
| Caller admission and bounded collection | `query::collect::BoundedQuery` |
| Checked keyed-row extraction | `analytics::query` |
| Verify fields, projection and ordering | `control::sql::VerifySql` |
| Observe populations and endpoint statements | `observe::sql::ObserveSql` |
| Metric identity and aggregation enum | `wyrd-spec::observe` |
| Checked histogram accumulation | Observe service |
| Dashboard definitions and execution | Analytics service |
| Applied investigation identity | TanStack Router |
| Remote data, freshness and cancellation | TanStack Query |

## 8.3 Minimal Rust shape

These are proposed interfaces, not additional framework layers.

```rust
pub struct Statement {
    pub sql: String,
    pub params: Vec<QueryParam>,
}

pub struct CompiledPredicate {
    pub sql: String,
    pub columns: BTreeSet<String>,
}

pub struct VerifySql<'a> {
    range: QueryRange,
    filters: &'a VerifyFilter,
    predicate: CompiledPredicate,
}

pub struct ObserveSql<'a> {
    range: QueryRange,
    signal: ObserveSignalKind,
    filters: &'a ObserveFilter,
    predicate: CompiledPredicate,
}
```

Reuse an existing validated range type where compatible. The exact internal type name is implementation-owned.

Each operation's method returns a statement or a small operation-specific plan containing the statement, page metadata and optional Workbench transfer.

```rust
impl VerifySql<'_> {
    fn page(&self, page: &VerifyPage) -> Result<VerifyPageSql, WyrdError>;
    fn timeline(&self) -> Statement;
    fn verdicts(&self) -> Statement;
    fn top_verifiers(&self) -> Statement;
    fn facet(&self, field: VerifyFacetField, page: &FacetPage) -> Statement;
}
```

Exact execution reads do not need an artificial time range. Their builders should accept the exact identifiers directly.

## 8.4 One predicate interpretation

Replace the duplicated logic at F:475–539, 616–795, 853–1182 and 1230–1419 with a single parser and domain-validation traversal.

```rust
pub fn compile_predicate_with_columns(
    expression: &str,
    schema: &PredicateSchema,
) -> Result<CompiledPredicate, WyrdError>
```

The existing `compile_predicate` delegates to it.

The traversal:

1. Checks the raw 8,192-byte limit.
2. Parses one expression.
3. Validates each allowed operation.
4. Resolves authorized column names.
5. Collects referenced columns.
6. Determines the expression type.
7. Requires a boolean result.
8. Returns normalized SQL and resolved references.

Validation failure produces zero analytical submissions.

Replace `needs_reviews` substring matching with an explicit dependency calculation:

```rust
let review_required =
    projection.requires_review()
    || group_by == Some(VerifyGroupBy::PullRequest)
    || !filters.pull_requests.is_empty()
    || predicate.columns.iter().any(is_review_column);
```

Use exhaustive typed field mappings wherever the wire contract defines an enum.

An SQL literal such as `'head'` never becomes a column dependency.

## 8.5 One UTC bucket owner

Use existing `BucketInterval` at F:357–456.

```rust
impl BucketInterval {
    pub fn starts(
        &self,
        from: DateTime<Utc>,
        to: DateTime<Utc>,
    ) -> Result<Vec<DateTime<Utc>>, WyrdError>;
}
```

Requirements:

- Nanosecond RFC3339 binds.
- Exact same UTC origin in Rust and SQL.
- Checked arithmetic.
- Explicit refusal on invalid or oversized grids.
- Zero for successful empty count buckets.
- Null for missing samples or denominators.
- Explicit problems for failed reads.

Keep the dashboard's existing `ResolvedRange::bucket()` behavior for authored dashboard execution. The packet specifically requires the approximately 120-bucket model for Verify and Observe. The dashboard owner currently targets up to 200 points.

## 8.6 One collector and checked projection

C:240–286 and C:295–369 have duplicated execution setup.

Retain the two public methods. Consolidate their internals behind one private execution path. Use the closed collection modes already specified by B:1588–1623.

Preserve the existing stream protocol at C:398–531, including:

- Cancellation before dispatch.
- Stream-drop cancellation.
- Deadlines.
- Terminal validation.
- Exact byte accounting.
- Row ceilings.
- Arrow EOS and clean EOF.
- Settlement.

Replace permissive projections with checked required and nullable extraction.

| Input defect | Required behavior |
|---|---|
| Missing required count | Projection error |
| Negative unsigned count | Projection error |
| Invalid timestamp | Projection error |
| Invalid required identifier | Projection error |
| Missing nullable value | `None` |
| Unknown enum | Typed failure |
| Invalid JSON representation | Projection error |
| Empty successful result | Correct domain-specific empty response |

A malformed result must never turn into a successful empty investigation.

---

# 9. Group members — definitive redesign

## 9.1 The actual problem

The immutable authority is [inputs.rs:87–152](crates/wyrd/wyrd-server-verification/src/inputs.rs#L87).

```rust
pub struct SlotSelection {
    pub reference: SourceText,
    pub executions: Vec<SourceRef>,
}

pub struct SourceRef {
    pub execution_id: ExecutionId,
    pub result_id: Option<VerificationResultId>,
}
```

The operation must preserve:

- Array position.
- Repeated execution references.
- Exact selected result IDs.
- Recorded absence.
- Unavailable pinned results.
- Total membership even on an empty page.

The query needs one missing primitive: **the length of a Variant array**.

## 9.2 Alternatives

| Approach | Statements | Assessment |
|---|---:|---|
| Recursive SQL binary search | 1 | Reject. Complex and costly |
| `strpos` against serialized JSON | 1 | Reject. Incorrect identity and ordering model |
| Read entire slot into Rust and batch results | 2 | Violates the approved ceiling and bounded projection |
| Return entire array from one query | 1 | Violates bounded collection and evidence projection |
| `array_length(variant)` | 1 | Unsupported by the pinned fork |
| Cast Variant to a native list | 1 | Does not decode a Variant array into its members |
| Persist a separate cardinality or membership table | 1 | Additional durable contract and historical compatibility problem |
| Native Variant array cardinality in DataFusion | 1 | **Recommended, subject to the architecture decision below** |

## 9.3 Architecture decision

[architecture/bifrost-design.md:1486–1510](architecture/bifrost-design.md#L1486) explicitly establishes that Wyrd uses the pinned fork's Variant implementation as supplied and adds no Wyrd-local Variant function.

The pinned DataFusion implementation provides `variant_get`, `variant_get_text`, JSON parsing and JSON serialization. Native array length accepts native Arrow list types.

Therefore:

**SPEC_REVISION_REQUIRED for a Wyrd-local Variant UDF.**

The recommended dependency-level implementation belongs here:

| Property | Proposed value |
|---|---|
| Crate | `datafusion-functions-variant` in the pinned DataFusion fork |
| Source | `datafusion/functions-variant/src/length.rs` |
| SQL signature | `variant_array_length(v VARIANT) -> BIGINT` |
| Arrow output | Nullable `Int64` |
| Registration | `datafusion/functions-variant/src/lib.rs::all_default_variant_functions()` |
| Existing registration consumer | `datafusion/core/src/execution/session_state_defaults.rs:105–107` |
| Wyrd integration | Pin the approved fork revision consistently across Oracle leader and worker paths |
| Public predicate grammar | Unchanged |
| Wyrd-local session registration | None |

The pinned fork's function registration currently lives at `functions-variant/src/lib.rs:81–93`.

The underlying Arrow Variant list representation exposes its stored element count. Reading that count is constant time after obtaining a validated list view.

There are two important qualifications:

- A production DataFusion UDF includes signature handling, null handling, extension validation, array/scalar behavior and tests. I would not promise that the full implementation is 25 lines.
- The current dynamic `variant_get_text` path uses full Variant validation in `functions-variant/src/get.rs:520–551`. Constant-time cardinality does not automatically guarantee constant-time extraction per member. Verify that separately before claiming page-proportional CPU.

## 9.4 The replacement SQL

The following is the proposed production shape **after the native length capability is available**.

It is 25 lines, uses one CTE, one bounded ordinal relation and one exact evidence join.

```sql
WITH parent AS (
    SELECT subject_kind, subject_name, subject_version, subject_card_uid,
           variant_get(inputs, 'slots', $2, 'executions') AS members
    FROM bifrost.verification.execution_inputs
    WHERE execution_id = $1 AND origin = 'group'
)
SELECT page.subject_kind, page.subject_name, page.subject_version,
       page.subject_card_uid, page.total, page.ordinal,
       page.execution_id, page.result_id,
       CASE WHEN r.result_id IS NOT NULL THEN 'completed' END AS status,
       r.verdict
FROM (
    SELECT p.subject_kind, p.subject_name, p.subject_version,
           p.subject_card_uid, variant_array_length(p.members) AS total,
           n.ordinal,
           variant_get_text(p.members, n.ordinal, 'execution_id') AS execution_id,
           variant_get_text(p.members, n.ordinal, 'result_id') AS result_id
    FROM parent p
    LEFT JOIN (SELECT unnest(range($3, $4)) AS ordinal) n
      ON n.ordinal < variant_array_length(p.members)
) page
LEFT JOIN bifrost.verification.results r
  ON r.execution_id = page.execution_id
 AND r.result_id = page.result_id
ORDER BY page.ordinal
```

Bindings:

| Parameter | Value |
|---|---|
| `$1` | Exact parent execution ID |
| `$2` | Validated slot name |
| `$3` | Checked absolute starting ordinal |
| `$4` | Checked exclusive end, `offset + limit` |

`$3` and `$4` are bound integers, with `1..=50` required for the limit.

The derived ordinal relation contains at most 50 rows regardless of group size.

### Required extraction semantics

The fork's dynamic path extraction must propagate a null ordinal to SQL null. If that behavior is unavailable, guard the two member expressions with `CASE WHEN n.ordinal IS NOT NULL`. Preserve the same relational shape.

### Why the left joins matter

| Recorded state | Returned behavior |
|---|---|
| Existing slot with zero members | Parent metadata, total 0, no items |
| Offset beyond total | Parent metadata, correct total, no items |
| Missing slot or malformed array | Explicit failure |
| Member without selected result | Preserve execution ID and ordinal, explicit null result |
| Pinned result unavailable | Preserve both IDs, null status and verdict |
| Pinned result visible | Return that exact verdict |
| Same execution appears twice | Preserve both positions |
| Newer result exists | Ignore it |
| Unauthorized parent | No disclosure |

Rust recognizes the null-ordinal row as the empty-page representation. It validates the recorded parent, total, ordinal sequence and typed identities. It does not reconstruct membership.

**No recursive SQL. No serialized membership. No checkpoint lookup. No second analytical statement. No second sort in Rust.**

---

# 10. Clean query designs

The following statements establish the intended SQL structure. Braced expressions denote Rust-owned, validated SQL fragments. They are never browser-provided SQL.

## 10.1 Shared selected execution relation

There is an additional architecture discrepancy worth recording.

The current Bifrost architecture at lines 496–560 describes the narrower `executions` lifecycle table and `execution_history`. The current registered implementation still has `execution_inputs`, `execution_events`, `execution_outputs` and `results` in [verification/mod.rs](crates/vala/bifrost-storage/src/tables/verification/mod.rs).

Option B explicitly targets the current registered relations and their checkpoint behavior.

Do not invent a physical `bifrost.verification.executions` table or migrate storage inside TASK-004. Reconcile any required physical contract change independently with the architecture owner.

The following shared SQL uses the existing projection surfaces and Option B's selected-result semantics.

```sql
WITH checkpoint AS (
    SELECT execution_id,
           last_value(status ORDER BY occurred_at, event_id)
               FILTER (WHERE event = 'status') AS status,
           last_value(value -> 'terminal' ->> 'result_id'
                      ORDER BY sequence, event_id)
               FILTER (WHERE event = 'checkpoint') AS result_id
    FROM bifrost.verification.execution_events
    WHERE event IN ('status', 'checkpoint')
      AND {event_scope}
    GROUP BY execution_id
),
executions AS (
    SELECT i.execution_id, i.recorded_at, i.origin,
           i.verifier_card_uid, i.binding_id, i.group_id, i.run_id,
           i.subject_kind, i.subject_name, i.subject_version,
           i.subject_card_uid, i.service_name,
           r.result_id, r.verdict, r.started_at, r.ended_at,
           r.window_start, r.window_end,
           {lifecycle_status} AS status,
           {duration_ms} AS duration_ms
    FROM bifrost.verification.execution_inputs i
    LEFT JOIN checkpoint c ON c.execution_id = i.execution_id
    LEFT JOIN bifrost.verification.results r
      ON r.execution_id = i.execution_id
     AND (i.origin = 'direct' OR r.result_id = c.result_id)
     AND {result_scope}
    WHERE {input_scope}
)
```

The actual projected input dimensions follow the requested operation.

This is a shared SQL definition with four explicit selection modes.

| Mode | Driving scope |
|---|---|
| Recorded | `i.recorded_at >= $1 AND i.recorded_at < $2` |
| Completed | `r.ended_at >= $1 AND r.ended_at < $2` |
| Exact | `i.execution_id = $1` |
| Binding history | `i.binding_id = $1`, strict predecessor selection |

For Verify's recorded range, retain the sanctioned lower bounds on event occurrence and result completion. Do not add an upper completion bound that would discard a selected result completed after the input range.

For completion-driven queries, start from results in the completion range and join the exact winning identity. Avoid adding the recorded-input range of the Verify list.

Group members never use this current-selection relation.

### Authorization condition

These builders execute through the authenticated caller's existing analytical admission. Oracle must apply table, row, recorded-parent and sensitive-column visibility before caller expressions and aggregation. An explicitly authorized Rust projection remains necessary for dedicated execution reads.

## 10.2 Verify list

```sql
{executions}
SELECT {execution_columns}
FROM executions e
{required_review_join}
WHERE {applied_filters}
  AND {continuation}
ORDER BY {optional_group_order},
         {sort_column} {direction} NULLS LAST,
         execution_id {direction}
LIMIT {limit_plus_one}
```

Generate optional clauses only when requested. Omit the group prefix entirely for ungrouped reads.

The builder owns:

- Exhaustive sort and grouping enum mapping.
- Typed nullable cursor positions.
- One actual production statement.
- One cursorless Workbench transfer derived from the same selection.
- Outer `row_limit = limit + 1`.

An actual page of 50 submits 51.

## 10.3 Timeline and verdicts

```sql
{executions}
SELECT date_bin($3::interval, recorded_at, $1::timestamptz) AS bucket,
       verdict,
       {lifecycle_classification} AS lifecycle,
       count(*) AS executions
FROM executions
WHERE {applied_filters}
GROUP BY 1, 2, 3
```

Rust processes this bounded result once.

- Generate the synchronized timeline.
- Derive verdict totals.
- Separate unfinished from terminal-without-verdict lifecycle states.
- Derive the failure rate using the agreed denominator.
- Return null when the denominator is absent.

Where the approved response's legacy `error` field requires interpretation, fix its documented mapping at the wire owner. Do not manufacture a fourth `VerificationVerdict` variant.

For verdicts alone:

```sql
{executions}
SELECT verdict, count(*) AS executions
FROM executions
WHERE {applied_filters}
GROUP BY verdict
```

## 10.4 Top Verifiers

```sql
{executions}
SELECT verifier_card_uid,
       count(*) AS total,
       count(*) FILTER (WHERE {failure_condition}) AS failed
FROM executions
WHERE {applied_filters}
GROUP BY verifier_card_uid
ORDER BY failed DESC, total DESC, verifier_card_uid ASC
LIMIT 20
```

The owner supplies one failure definition consistent with the timeline and Home.

## 10.5 Shared facet query

```sql
WITH values_by_count AS (
    SELECT {field_expression} AS value, count(*) AS frequency
    FROM {authorized_population}
    WHERE {range_and_filters_except_this_field}
      AND {complete_applied_where}
      AND {eligible_value}
      AND {optional_search}
    GROUP BY 1
)
SELECT value, frequency
FROM values_by_count
WHERE frequency < $last_count
   OR (frequency = $last_count AND value > $last_value)
ORDER BY frequency DESC, value ASC
LIMIT {limit_plus_one}
```

Omit the continuation predicate for page one.

The cursor binds:

```text
tenant
domain and signal
field
absolute range
normalized self-excluded structured filters
complete applied WHERE
search
limit
ordering
frequency and value
```

Validate all fields and cursors before scheduling work. Deduplicate fields in first-occurrence order. Enforce nine distinct fields per batch and a value limit of 1–100.

The nullable Verify verdict needs a typed null bucket. Keep its wire encoding at the boundary.

## 10.6 Input slot

```sql
SELECT subject_kind, subject_name, subject_version, subject_card_uid,
       to_json(variant_get(inputs, $2)) AS slot_value
FROM bifrost.verification.execution_inputs
WHERE execution_id = $1
  AND origin IN ('direct', 'submitted')
```

Use the existing input semantics for additional origins if the owning execution contract explicitly supports named declarations there.

The important requirement is selecting the actual named declaration without returning the complete input map.

## 10.7 Drift

Statement one resolves the exact selected result, binding, recorded window and requested requirement.

```sql
{executions_for_exact_id}
SELECT e.execution_id, e.result_id, e.binding_id,
       e.ended_at, e.window_start, e.window_end,
       e.subject_kind, e.subject_name,
       e.subject_version, e.subject_card_uid,
       o.output -> 'requirements' AS requirements
FROM executions e
JOIN bifrost.verification.execution_outputs o
  ON o.execution_id = e.execution_id
 AND o.result_id = e.result_id
WHERE {optional_exact_result_pin}
```

Validate the requested requirement against typed retained data.

Statement two selects prior evidence:

```sql
{executions_for_binding}
SELECT p.execution_id, p.result_id, p.ended_at,
       p.window_start, p.window_end,
       o.output -> 'requirements' AS requirements
FROM (
    SELECT execution_id, result_id, ended_at, window_start, window_end
    FROM executions
    WHERE result_id IS NOT NULL
      AND (ended_at < $2::timestamptz
        OR (ended_at = $2::timestamptz AND execution_id < $3))
    ORDER BY ended_at DESC, execution_id DESC
    LIMIT 30
) p
LEFT JOIN bifrost.verification.execution_outputs o
  ON o.execution_id = p.execution_id
 AND o.result_id = p.result_id
ORDER BY p.ended_at, p.execution_id
```

The outer ordering operates on at most 30 selected rows.

Use typed requirement decoding. Missing retained evidence must remain distinguishable from a measured null score. Do not silently shift the history window to compensate for missing outputs.

## 10.8 Review association

```sql
SELECT i.subject_kind, i.subject_name,
       i.subject_version, i.subject_card_uid,
       p.repository_policy_ref['name'] AS repository,
       p.full_name, p.generation, p.pr_number, p.head_sha
FROM bifrost.verification.execution_inputs i
JOIN bifrost.github.pull_request_reviews p
  ON p.execution_id = i.execution_id
 AND p.verifier_card_uid = i.verifier_card_uid
WHERE i.execution_id = $1
  AND i.origin = 'pull_request'
```

Validate any expected repository, PR and generation against this exact association before disclosure.

No additional repository lookup is needed.

---

# 11. Observe SQL redesign

## 11.1 Common population definitions

Keep the existing named operation definition in one place.

```sql
service_name IS NOT NULL
AND service_name <> ''
AND (kind IN (2, 5) OR parent_span_id IS NULL)
```

Each builder selects only its own required columns.

The normal telemetry population is:

```sql
FROM bifrost.traces.spans
WHERE start_time_unix_nano >= $1::timestamptz
  AND start_time_unix_nano < $2::timestamptz
  AND {authorized_applied_filters}
```

Log and metric populations use `time_unix_nano`.

Use native binary comparisons:

```sql
trace_id = decode($n, 'hex')
```

Avoid transforming the stored column in identity predicates.

## 11.2 Overview

Use a closed Rust match on `ObserveOverviewSectionKind`.

The SQL projection for each section remains obvious.

| Section | Projection | Grouping |
|---|---|---|
| Requests | `count(*)`, `count(*) FILTER (WHERE status_code = 2)` | Bucket |
| Error rate | Same two counts | Bucket |
| Latency | Approximate p50, p95, p99 in milliseconds | Bucket |
| Trace totals | `count(*)`, `count(DISTINCT trace_id)`, error count | None |
| Log totals | Count and error count | None |
| Service count | `count(DISTINCT service_name)` | None |
| Services | Operations, errors, error percentage, p95 | Service |
| Failures | Exact error-span summaries | Ordered and limited |

Requests and ErrorRate may reuse the **same statement builder**. They retain independent endpoint requests because independent delivery is a settled requirement.

Latency alone uses the three percentile expressions.

```sql
SELECT date_bin($3::interval, start_time_unix_nano,
                $1::timestamptz) AS bucket,
       approx_percentile_cont(duration_nano, 0.50) / 1000000.0 AS p50_ms,
       approx_percentile_cont(duration_nano, 0.95) / 1000000.0 AS p95_ms,
       approx_percentile_cont(duration_nano, 0.99) / 1000000.0 AS p99_ms
FROM bifrost.traces.spans
WHERE {span_population}
  AND {named_operations}
GROUP BY 1
```

Use typed section-specific responses in `wyrd-spec`. Remove `BTreeMap<String,u64>` totals.

## 11.3 Overview selectors

```sql
SELECT DISTINCT {selector_column}
FROM bifrost.traces.spans
WHERE {range}
  AND {selector_column} IS NOT NULL
  AND {selector_column} <> ''
ORDER BY {selector_column}
LIMIT 200
```

The column is selected by a closed Rust enum. Execute Service and environment selection concurrently.

## 11.4 Logs

Search:

```sql
SELECT wyrd_row_id, time_unix_nano,
       severity_text, severity_number, service_name,
       body_text, trace_id, span_id
FROM bifrost.logs.records
WHERE {log_population}
  AND {timestamp_and_row_id_continuation}
ORDER BY time_unix_nano DESC, wyrd_row_id DESC
LIMIT 51
```

Timeline:

```sql
SELECT date_bin($3::interval, time_unix_nano,
                $1::timestamptz) AS bucket,
       {normalized_severity} AS severity,
       count(*) AS records
FROM bifrost.logs.records
WHERE {log_population}
GROUP BY 1, 2
```

Detail:

```sql
SELECT {log_summary}, body, attributes,
       resource_attributes, scope_name, run_id, subject_card_uid
FROM bifrost.logs.records
WHERE time_unix_nano = $1::timestamptz
  AND wyrd_row_id = decode($2, 'hex')
```

Convert binary identities for the wire using the established projection support.

## 11.5 Trace search

Two meaningful relational stages suffice.

```sql
WITH qualifying AS (
    SELECT trace_id,
           count(*) AS matching_spans,
           min(start_time_unix_nano) AS first_match
    FROM bifrost.traces.spans
    WHERE {matching_span_population}
    GROUP BY trace_id
),
whole AS (
    SELECT s.trace_id,
           min(s.start_time_unix_nano) AS started_at,
           max(s.end_time_unix_nano) AS ended_at,
           q.matching_spans,
           count(*) AS spans,
           count(*) FILTER (WHERE s.status_code = 2) AS errors,
           first_value(s.name ORDER BY {root_order}) AS root_name,
           first_value(s.service_name ORDER BY {root_order}) AS root_service,
           array_agg(DISTINCT s.service_name)
             FILTER (WHERE s.service_name <> '') AS services
    FROM bifrost.traces.spans s
    JOIN qualifying q ON q.trace_id = s.trace_id
    GROUP BY s.trace_id, q.matching_spans
)
SELECT {whole_trace_projection}
FROM whole
WHERE {continuation}
ORDER BY {whole_trace_sort} {direction}, trace_id {direction}
LIMIT {limit_plus_one}
```

`first_match` is needed by the summary builder and can be omitted from the search projection.

The root order is:

```sql
CASE WHEN parent_span_id IS NULL THEN 0 ELSE 1 END,
start_time_unix_nano,
span_id
```

Duration ordering must use the exact difference between nanosecond endpoints. Use the engine's validated integer nanosecond representation, with checked subtraction. Avoid an epoch floating-point round trip.

Return distinct Service names sorted deterministically. Sorting each already aggregated set in Rust is acceptable. Reordering trace rows after pagination is forbidden.

### Required physical proof

The full-history side must prune by qualifying trace identity. A one-statement query can still scan an unacceptable amount of data.

If the proposed plan fails that proof, fix the responsible execution or pruning owner. Never restrict the whole-history population to the original search range to make the plan cheaper.

## 11.6 Trace summary

Statement one:

```sql
SELECT {bucket} AS bucket,
       count(*) AS matching_spans,
       count(*) FILTER (WHERE status_code = 2) AS errors
FROM bifrost.traces.spans
WHERE {matching_span_population}
GROUP BY 1
```

Statement two:

```sql
SELECT count(*) AS matching_spans,
       count(DISTINCT trace_id) AS matching_traces,
       count(*) FILTER (WHERE status_code = 2) AS errors
FROM bifrost.traces.spans
WHERE {matching_span_population}
```

Statement three:

```sql
WITH qualifying AS (
    {shared_qualifying_trace_selection}
),
durations AS (
    SELECT s.trace_id,
           {bucket_of_first_match} AS bucket,
           {whole_trace_duration_ns} AS duration_ns
    FROM bifrost.traces.spans s
    JOIN qualifying q ON q.trace_id = s.trace_id
    GROUP BY s.trace_id, q.first_match
)
SELECT bucket,
       approx_percentile_cont(duration_ns, 0.50) / 1000000.0 AS p50_ms,
       approx_percentile_cont(duration_ns, 0.95) / 1000000.0 AS p95_ms,
       approx_percentile_cont(duration_ns, 0.99) / 1000000.0 AS p99_ms
FROM durations
GROUP BY GROUPING SETS ((bucket), ())
```

Each qualifying trace contributes one duration. Context spans never increase matching counts.

Run the three statements concurrently and settle their outcomes separately.

## 11.7 Spans

```sql
SELECT {span_summary}
FROM bifrost.traces.spans
WHERE {matching_span_population}
  AND {continuation}
ORDER BY {start_or_duration} {direction},
         trace_id {direction},
         span_id {direction}
LIMIT {limit_plus_one}
```

No CTE is required.

## 11.8 Trace detail

```sql
SELECT {span_summary},
       end_time_unix_nano,
       {waterfall_annotations},
       CASE WHEN {highlight_selection} THEN true ELSE false END AS matched,
       min(start_time_unix_nano) OVER () AS trace_start,
       max(end_time_unix_nano) OVER () AS trace_end
FROM bifrost.traces.spans
WHERE trace_id = decode($1, 'hex')
```

Place page continuation and limit **outside** that selection.

```sql
SELECT {trace_page_columns}
FROM ({authorized_trace_with_bounds}) trace
WHERE {start_and_span_id_continuation}
ORDER BY start_time_unix_nano, span_id
LIMIT 10001
```

This preserves whole-trace bounds even when only the first page is loaded.

The exact selected span remains a direct lookup:

```sql
SELECT {span_summary}, {authorized_detail}
FROM bifrost.traces.spans
WHERE trace_id = decode($1, 'hex')
  AND span_id = decode($2, 'hex')
```

Review the physical plan for the window aggregates. Verify that the trace-ID restriction reaches the underlying scan.

## 11.9 Attribute discovery

The pinned Variant SQL implementation has no verified object-key/type enumeration primitive.

Do not introduce fictional SQL such as `variant_keys()` and treat it as executable.

The cleanest available implementation to evaluate within the existing contract is:

```sql
SELECT attributes, resource_attributes, scope_attributes
FROM {authorized_signal}
WHERE {absolute_range}
```

Use only the attribute columns supported by that signal and authorized for the caller. Fold native Variant fields as authorized Arrow batches arrive, accumulating distinct requested keys and their observed types.

Requirements:

- One Oracle statement.
- No arbitrary first-100 or first-200 sample.
- No conversion of complete attribute objects to JSON strings for discovery.
- Bounded working state and response.
- Search applied during discovery.
- Explicit failure when applicable collection or resource limits prevent a trustworthy response.
- Stable, deterministic output.
- Manual expressions remain available after a discovery failure.

This is the one operation where a SQL statement with a small result limit cannot establish completeness without an engine aggregation capability.

A native engine-side discovery aggregate would reduce transferred data, but it requires a separate authorization and architecture decision. Do not smuggle it into generic SQL cleanup.

---

# 12. Metrics redesign

## 12.1 Complete metric identity

Use Option B's proposed wire type.

```rust
pub struct ObserveMetricIdentity {
    pub metric_name: String,
    pub metric_type: String,
    pub unit: Option<String>,
    pub temporality: Option<String>,
    pub is_monotonic: Option<bool>,
}
```

Use the actual recorded type and temporality values consistently.

The underlying series identity remains `series_id`. It additionally accounts for attribute sets and histogram bounds as defined by [Bifrost architecture:445–469](architecture/bifrost-design.md#L445).

These are distinct concepts:

| Identity | Purpose |
|---|---|
| Metric identity | Select a compatible measurement population |
| Series ID | Track consecutive observations of one recorded series |
| Group tuple | Combine series for the requested chart |
| Recorded row ID | Page individual points |
| Display label | Render a human-readable series |

Never substitute one for another.

## 12.2 Names

```sql
SELECT metric_name, metric_type, unit,
       aggregation_temporality, is_monotonic,
       count(*) AS point_count
FROM bifrost.metrics.points
WHERE {metric_population}
  AND {optional_name_search}
GROUP BY metric_name, metric_type, unit,
         aggregation_temporality, is_monotonic
ORDER BY point_count DESC,
         metric_name, metric_type, unit,
         aggregation_temporality, is_monotonic
LIMIT {limit}
```

No `min(metric_type)`. No fabricated identity.

## 12.3 Recorded points

```sql
SELECT wyrd_row_id, series_id, time_unix_nano,
       metric_name, metric_type, unit,
       aggregation_temporality, is_monotonic,
       service_name, int_value, double_value,
       histogram_count, histogram_sum
FROM bifrost.metrics.points
WHERE {metric_population}
  AND {optional_exact_identity}
  AND {continuation}
ORDER BY time_unix_nano DESC, wyrd_row_id DESC
LIMIT {limit_plus_one}
```

A name-only selection requiring disambiguation must carry compatibility evidence inside the statement. For such requests, use an identity relation with at most two distinct identities before paging. An exact identity takes the simple path shown above.

Do not add a metadata preflight.

## 12.4 Group selection

For two requested keys, the resulting SQL should visibly resemble:

```sql
SELECT service_name AS group_0,
       variant_get(attributes, $4) AS group_1,
       count(*) AS population
FROM bifrost.metrics.points
WHERE {exact_metric_population}
GROUP BY 1, 2
ORDER BY population DESC, group_0 ASC, group_1 ASC
LIMIT 21
```

Generate one validated expression per grouping key.

Native Variant grouping and ordering must be verified against the pinned implementation. Where it requires scalar extraction, use the agreed typed scalar representation with explicit native type distinction. Never collapse null into a string or conflate numeric and text values.

The selected tuple travels back into the plot operation through bound values and null-safe equality.

```sql
WHERE (group_0 IS NOT DISTINCT FROM $5
   AND group_1 IS NOT DISTINCT FROM $6)
   OR (group_0 IS NOT DISTINCT FROM $7
   AND group_1 IS NOT DISTINCT FROM $8)
```

This predicate has at most 20 selected tuples. Bind scalar values according to their supported types.

The existing `BTreeMap<String,String>` group representation at `wyrd-spec/src/observe.rs:826–828` cannot distinguish null from a literal string. Correct it at the wire owner.

## 12.5 Numeric plots

Gauge and delta sum:

```sql
SELECT {bucket} AS bucket,
       {group_columns},
       {requested_aggregate} AS value
FROM bifrost.metrics.points
WHERE {exact_selected_population}
GROUP BY {bucket_and_groups}
```

Compute only the requested aggregate.

Cumulative sums require one additional meaningful stage:

```sql
WITH samples AS (
    SELECT {bucket} AS bucket,
           {group_columns},
           {numeric_value} AS value,
           lag({numeric_value}) OVER (
               PARTITION BY {metric_identity}, series_id
               ORDER BY time_unix_nano, wyrd_row_id
           ) AS previous
    FROM bifrost.metrics.points
    WHERE {exact_selected_population}
)
SELECT bucket, {group_columns},
       {requested_aggregate_of_delta} AS value
FROM samples
GROUP BY {bucket_and_groups}
```

The delta expression for monotonic sums is:

```sql
CASE
    WHEN previous IS NULL THEN NULL
    WHEN value < previous THEN value
    ELSE value - previous
END
```

For cumulative nonmonotonic sums:

```sql
value - previous
```

Neither path contributes an invented first sample. Preserve complete scalar aggregation without downloading a 20,000-row sample.

## 12.6 Histograms

Use one bounded statement for the selected members of a compatible histogram population.

```sql
SELECT {bucket} AS bucket,
       {group_columns},
       series_id, time_unix_nano, wyrd_row_id,
       aggregation_temporality,
       explicit_bounds, bucket_counts,
       histogram_count, histogram_sum
FROM bifrost.metrics.points
WHERE {exact_selected_population}
ORDER BY series_id, time_unix_nano, wyrd_row_id
```

The existing collector enforces the byte limit.

The Rust owner performs checked accumulation.

| Requirement | Behavior |
|---|---|
| Bounds | Strictly increasing and finite |
| Counts shape | Exactly `bounds.len() + 1` |
| Population | Sum of bucket counts equals recorded count |
| Compatibility | Equal explicit bound values |
| Cumulative baseline | First observation contributes no delta |
| Reset | Validate before subtracting |
| Accumulation | Update counts, total and sum atomically |
| Average | Combined sum divided by combined count |
| Quantiles | Interpolate over combined compatible counts |
| Absent sum | Explicitly unavailable for sum or average |
| Histogram min/max | Typed refusal |
| Unsupported metric form | Typed refusal |

Keep one fallible accumulator. Remove scalar aggregation from the histogram fallback path.

## 12.7 Aggregation enum

Adopt B:1210–1226:

```rust
pub enum ObserveMetricAggregation {
    Avg,
    Sum,
    Min,
    Max,
    P50,
    P95,
    P99,
}
```

The current `aggregation: Option<String>` documents `rate`. Option B's approved correction omits it.

Remove `rate` consistently from this remediation's generated contract and controls, subject to confirming that no separate approved operation promises it. Never silently reinterpret it as average.

## 12.8 Execution waves

```text
Exact ungrouped numeric
    └── aggregate

Grouped / histogram
    └── select and validate compatible population
          └── plot

Individually labeled
    └── select series
          ├── plot
          └── batch labels
```

Stop after an empty selection.

For label retrieval, use the authorized `bifrost.metrics.series` projection where applicable, deduplicating repeated hourly records by series identity. Do not query one label per group.

The current TASK-004 wire does not expose every individual-series or cadence operation described by the packet. Preserve the budget when those controls require them. Do not issue speculative discovery reads.

---

# 13. Home SQL redesign

## 13.1 Services

```sql
SELECT service_name,
       count(*) AS operations,
       count(*) FILTER (WHERE status_code = 2) AS errors,
       approx_percentile_cont(duration_nano, 0.95)
           / 1000000.0 AS p95_ms
FROM bifrost.traces.spans
WHERE {range}
  AND {named_operations}
GROUP BY service_name
ORDER BY errors DESC, operations DESC, service_name ASC
LIMIT 12
```

Compute error percentage from checked counts in Rust.

Use this same statement builder for Overview Services with the applicable filters.

## 13.2 Trends

```sql
SELECT service_name,
       date_bin($3::interval, start_time_unix_nano,
                $1::timestamptz) AS bucket,
       count(*) AS operations
FROM bifrost.traces.spans
WHERE {range}
  AND {named_operations}
  AND service_name IN ({ranked_service_parameters})
GROUP BY 1, 2
```

Only the selected names are bound. Skip the statement when ranking is empty.

A failed trend query or projection preserves the ranking with `trends_problem`.

## 13.3 Starter operations

```sql
SELECT date_bin($3::interval, start_time_unix_nano,
                $1::timestamptz) AS bucket,
       count(*) AS operations
FROM bifrost.traces.spans
WHERE {range}
  AND {named_operations}
GROUP BY 1
ORDER BY 1
```

No restriction to the twelve displayed Services.

## 13.4 Starter outcomes

```sql
{completion_selected_results}
SELECT date_bin($3::interval, ended_at,
                $1::timestamptz) AS bucket,
       verdict,
       count(*) AS executions
FROM selected_results
GROUP BY 1, 2
ORDER BY 1, 2
```

The shared completion selection uses exact winning pairs and completion-time bounds.

No copied checkpoint expression in `home_starters_definition()`.

## 13.5 Home execution lifecycle

```text
Home opens
 ├── GET analytics/home
 │     ├── unset       → POST named starter preset
 │     ├── saved       → POST displayed dashboard revision
 │     ├── saved empty → no execution
 │     └── refused     → independent error
 ├── POST verification/search
 ├── POST analytics/home/services
 │     └── one dependent trend statement
 └── cards.inventory
```

The four initial requests start together. The starter or saved dashboard waits only for the Home selection.

---

# 14. Proof against the three maintainer criteria

The following is the static design proof. Runtime acceptance still requires the measurements in Section 16.

## 14.1 Criterion one — easy to follow

| Endpoint family | Relational structure | Why it is understandable |
|---|---|---|
| Verify search | Selected executions → filter → order → page | Each stage matches the investigation |
| Verify timeline | Selected executions → group by interval | One grouping operation |
| Verify top | Selected executions → group and rank | Direct count and TopK |
| Facets | Self-excluded population → group → keyset | One visible continuation rule |
| Input | Exact execution → slot | Direct projection |
| Group | Parent → bounded positions → exact result | No membership reconstruction |
| Drift | Exact selection → preceding 30 | Two distinct authorized reads |
| Review | Exact execution → immutable association | Direct identity join |
| Overview | One named aggregation per section | No unrelated measurements |
| Logs | Population → page or histogram | Standard search design |
| Traces | Qualifying IDs → whole traces → page | Membership and displayed meaning are explicit |
| Spans | Filter → order → page | No intermediary relations |
| Trace detail | One trace → bounds → page | Context preserved |
| Metrics | Select identity/groups → aggregate | Grouping and sample semantics separated |
| Home | Rank → trends | One dependent batch |
| Starters | Two independent aggregates | No custom execution model |

A maintainer should be able to identify the population, projections and continuation in a short reading of each method. The proposed design eliminates recursive SQL, substring membership, string-based dependency detection and artificial parent-row protocols.

## 14.2 Criterion two — maintainable

The redesign establishes these structural invariants:

1. One checkpoint-selection implementation.
2. One predicate parser and typed validation path.
3. One set of parameter helpers.
4. One UTC bucket iterator for Verify and Observe.
5. One bounded query execution path.
6. One checked product-row conversion owner.
7. One named-operations definition.
8. One metric identity definition.
9. One exact historical group interpretation.
10. One operation-specific statement builder consumed by production and EXPLAIN.

Rust exhaustiveness protects section kinds, supported operations, sort fields, grouping choices, facet fields, metric aggregation and lifecycle classifications.

Raw SQL column strings are still resolved by DataFusion at runtime. Rust cannot provide compile-time verification of arbitrary SQL text. Use typed enum-to-column mappings and real production-shape plan checks for that boundary. Claiming complete compiler-checked SQL would be inaccurate.

## 14.3 Criterion three — conventional TanStack alignment

The finalized design has a clean division of responsibility.

```text
Validated Router search state
           ↓
Canonical applied investigation
           ↓
TanStack Query options and keys
           ↓
Typed HTTP request with AbortSignal
           ↓
Rust validation and authorization
           ↓
Product SQL statement
           ↓
Bounded Bifrost execution
           ↓
Typed response and independent section outcomes
```

The browser owns navigation and presentation. Rust owns the analytical operation.

### Exact route and Query ownership

All keys below include the existing session prefix:

```ts
['tenant', tenant, viewer]
```

`P` represents the normalized committed filters, absolute window and applied predicate. `Page` adds ordering, grouping, limit and continuation.

| Query identity suffix | HTTP operation | Dependency |
|---|---|---|
| `['verify','search',P,Page]` | POST `/verification/search` | Applied population |
| `['verify','summary',P,series]` | POST `/verification/summary` | Applied population |
| `['facet',fieldIdentity]` | POST `/verification/values` | Expanded field |
| `['execution',id,'state',resultId]` | GET `/verification/executions/{id}` | Exact identity |
| `['execution',id,'input',slot]` | GET `.../inputs/{slot}` | Selected slot |
| `['execution',id,'group-members',{slot,offset,limit}]` | GET `.../group-members` | Selected group |
| `['execution',id,'drift',{requirement,result_id}]` | GET `.../drift` | Exact selected result |
| `['execution',id,'review',reviewIdentity]` | GET `.../review` | Pinned association |
| `['observe','overview',section,P]` | POST `/observe/overview/section` | Visible section |
| `['observe','selectors',range]` | POST `/observe/overview/selectors` | Open control |
| `['observe','logs',P,Page]` | POST `/observe/logs/search` | Applied population |
| `['observe','log-timeline',P]` | POST `/observe/logs/timeline` | Applied population |
| `['observe','log',timestamp,rowId]` | POST `/observe/logs/detail` | Selected record |
| `['observe','traces',P,Page]` | POST `/observe/traces/search` | Trace mode |
| `['observe','spans',P,Page]` | POST `/observe/spans/search` | Span mode |
| `['observe','trace-summary',P,series]` | POST `/observe/traces/summary` | Shared population |
| `['facet',fieldIdentity]` | POST `/observe/values` | Expanded field |
| `['observe','attributes',signal,range,search]` | POST `/observe/attributes` | Active discovery |
| `['trace',traceId,'spans',highlight]` | POST `/observe/traces/{id}/spans` | Trace URL |
| `['trace',traceId,'span',spanId]` | GET `/observe/traces/{id}/spans/{spanId}` | Exact selection |
| `['metrics','names',P,search]` | POST `/observe/metrics/names` | Metrics entry |
| `['metrics','points',P,identity,Page]` | POST `/observe/metrics/points` | Visible points |
| `['metrics','series',P,identity,groups,aggregation]` | POST `/observe/metrics/series` | Selected chart |
| `['metrics','group-keys',range,identity]` | POST `/observe/metrics/group-keys` | Open grouping control |
| `['analytics','home']` | GET `/analytics/home` | Home entry |
| `['analytics','home-services',range]` | POST `/analytics/home/services` | Selected range |
| `['analytics','dashboard-exec',runIdentity]` | POST dashboard execution | Resolved selection |

The existing route methods are visible in `spa/lib/http.ts:511–724,895–1182,1294–1311`.

### Required UI lifecycle

The existing UI still contains direct Apply and Live transport calls in `VerifyPage.tsx:323–357,435–439,530–532` and `ObservePage.tsx:470–496,571–584,694–707`.

Replace those paths with Option B's shared lifecycle using the same Query options as navigation.

- Router `validateSearch` owns applied state.
- Draft text remains local.
- Apply starts candidate reads through Query.
- Commit navigation only after successful candidate population resolution.
- Preserve the previous applied result on invalid input.
- Page changes never reload summaries.
- Field changes invalidate only the applicable facet population.
- Compatible simultaneous facet misses share transport.
- An unused shared transport is cancelled once all participating consumers disappear.
- Trace pagination uses `useInfiniteQuery`, with continuation supplied as `pageParam`.
- Eight Overview descriptors use independent `useQueries` entries.
- Preserve exact later-page detail independently of waterfall pagination.

### Cache policy

Authority: `ui-architecture.md:321–355`.

| Resource | staleTime | gcTime |
|---|---:|---:|
| Active execution progress | 1 minute | 5 minutes |
| Verify, Logs, Traces, Spans, Metrics | 5 minutes | 5 minutes |
| Dashboard definitions and settings | 1 hour | 1 hour |
| Immutable application configuration | Session | Session |

Additional requirements:

- Maximum two automatic retries for transient reads.
- No automatic mutation retries.
- No retry for invalid input, permission denial, authentication failures or cancellation.
- Explicit manual refresh bypasses freshness.
- Live uses one visible, non-overlapping ten-second cycle.
- Execution polling uses five seconds while running and thirty seconds while waiting.
- Dispose the previous QueryClient on identity change.
- Carry `AbortSignal` through fetch and request cancellation through Oracle execution.
- No second remote-data cache or separate Router freshness mechanism.

The present freshness infrastructure in `spa/lib/query.ts:8–57` is largely reusable.

---

# 15. Exact Option B remediation amendments

Apply these changes to [remediation.md](changes/active/platform-console/review/task-004-option-b/remediation.md).

Keep the five slices in their existing order.

## SLICE-1 — Evidence identity and execution projections

**Modify B:263–334.**

### Replace the cardinality paragraph at B:317

> Read the exact authorized parent and recorded slot. Obtain array cardinality directly from the approved native Variant array-length capability. Generate only the requested ordinal range using bound integer limits. Preserve parent metadata and total on empty pages through an outer ordinal join. Extract recorded execution and optional result IDs by ordinal. Left join authorized results on both identities. Return no serialized selection. The submitted statement must contain no recursive query, existence-probe search, string membership or current checkpoint selection.

### Add the dependency decision before implementation

> The current pinned DataFusion fork lacks Variant array cardinality. Wyrd-local Variant functions are prohibited by the Bifrost architecture. Resolve the upstream fork capability and approved revision before implementing the group query. Preserve the one-statement budget.

### Add SQL ownership

- Introduce `control/sql.rs::VerifySql`.
- Move input slot, group-member, drift and review SQL into it.
- Establish the shared selected-result owner required by exact execution and drift.
- Establish the shared bind and checked extraction primitives required by these methods.
- Preserve the existing typed group fields already present in `wyrd-spec`.
- Replace only the rejected query and its tagged-row decoding.
- Preserve retained-parent authorization and exact result pins.
- Reject unrelated requirement and review identities.

### Add regression obligations

- Empty slot.
- Offset exactly equal to total.
- Offset beyond total.
- Missing slot.
- Repeated execution references.
- Wrong origin.
- Recorded null followed by later completion.
- Pinned evidence subsequently unavailable.
- Nonmatching result attached to the same execution.
- Exactly one analytical submission per page.

Retain existing exit checks **C1–C4, V1–V3, A2, B1**.

---

## SLICE-2 — Saved targets and immutable revision state

**Extend B:705–785.**

### Add a Home SQL subsection

> Replace copied Home SQL with the shared named-operation population and selected-result owner. Home verification outcomes are completion-driven. Preserve direct results and only the winning queued result. Retain all authorized completions in range regardless of input recording time. Do not duplicate checkpoint selection or restrict starters to visible rankings.

Implementation:

- Move Service ranking and trends into `ObserveSql`.
- Share ranking with Overview.
- Reuse the named-operation predicate in starter operations.
- Replace the repeated Home results subqueries.
- Keep `home_starters_definition()` as the dashboard definition owner.
- Restrict the named preset to its intended Home execution shape.
- Keep batched pins, deduplicated reads and four-wide execution.
- Keep missing pinned panel failures local where the contract allows.
- Preserve displayed revision versus execution equivalence.
- Keep empty/refused selection behavior.

Add proof for an execution recorded before the selected window and completed inside it, plus a losing result completed in range.

Retain **C1–C4, A1–A3, A5, B2, U1**.

---

## SLICE-3 — Validated investigation state, facets and trace context

**Amend B:821–1145.**

### Move the predicate compiler prerequisite here

The existing SLICE-5 compiler correction must be available before integrating search and facet builders. Implement the shared `CompiledPredicate` owner once here, with SLICE-5 retaining independent verification.

### Replace Verify and Observe query construction

- Complete `VerifySql::page`.
- Complete timeline, verdicts, top Verifiers and facets.
- Move Logs, Trace search, Span search and Trace summary into `ObserveSql`.
- Use one metric-independent shared pagination convention.
- Replace substring review detection.
- Reject invalid structured values before any analytical work.
- Normalize valid aliases before generating cursor context.
- Preserve complete WHERE expressions during self-exclusion.

### Strengthen B:950–1010

Replace both Verify and Observe facet offset implementations with the same grouped keyset rule.

Update Verify's `build_facet_sql` input from a raw offset to the validated continuation position. Preserve the canonical builder name and update all callers together.

### Extend trace context

- Add whole-trace bounds to the typed trace-page response.
- Calculate bounds before continuation.
- Add complete distinct nonempty Services to trace aggregation.
- Remove the second qualifying-trace join.
- Compare exact log identities.
- Use exact nanosecond correlation boundaries.
- Retain both IDs for span-scoped logs.
- Reject malformed highlight bounds.
- Preserve independent trace summary sections.
- Keep exact detail and page one concurrent.

### Replace arbitrary discovery samples

Implement the authorized native attribute discovery strategy from Section 11.9. Preserve explicit resource failures.

Keep the remaining Router, shared lifecycle, RUM navigation, recovery and facet UI instructions.

Retain **C1–C4, V1, A1–A2, B3, U1**.

---

## SLICE-4 — Observe and Metrics analytical correctness

**Extend B:1146–1427.**

### Overview

Retain B:1152–1204 with the following clarification:

> Each Overview section owns a small `ObserveSql` statement. Requests and ErrorRate may share their count projection. Latency alone runs the three percentile aggregates. Services reuses the Home ranking statement. The response is a closed typed section projection. No generic totals-map interpretation.

### Metrics

Retain the proposed identity and aggregation enum.

Add these requirements:

1. Distinguish recorded row ID from series ID.
2. Preserve exact recorded integer measurements.
3. Make `group_values` represent nullable typed values.
4. Preserve the complete ordered grouping tuple.
5. Validate histogram bound values and count shape before mutation.
6. Carry ambiguity detection inside the existing statement budget.
7. Generate only the requested scalar aggregation.
8. Use one `lag` projection for cumulative observations.
9. Keep histogram processing separate from scalar aggregation.
10. Use the shared discovery owner for group keys.
11. Keep individual labels batched.
12. Reject unknown operations explicitly.

### Remove

- `group_by.first()`.
- `min(metric_type)` and `min(unit)` identity selection.
- Literal `"(none)"` group identity.
- String-based aggregate fallback.
- Scalar aggregation repeated in Rust.
- Mutable metric type and unit output parameters.
- Unchecked vector conversion.
- Length-only histogram compatibility.
- Numeric index conversion through formatted strings.
- Always-on percentile computation.

Retain the existing chart rendering, interaction and SQL result adapter obligations.

Retain **C1–C4, A1, B4**.

---

## SLICE-5 — Shared execution cleanup and falsifiable proof

**Amend B:1428–1889.**

SLICE-5 should become the final consolidation and proof slice. It must avoid reimplementing primitives already required by the preceding slices.

| Existing section | Revised responsibility |
|---|---|
| §5.1 | Verify there is one predicate compiler and one domain traversal |
| §5.2 | Verify shared checkpoint ownership and actual review dependencies |
| §5.3 | Verify shared binds, UTC bucket grid and checked extraction |
| §5.4 | Complete the single bounded collector internal execution path |
| §5.5 | Prove actual production SQL plans and complete measurement |
| §5.6 | Maintain separate browser journeys for independently falsifiable failure modes |
| §5.7 | Extend closure proof to all redesigned endpoint families |
| §5.8 | Preserve live boot verification |

### Update §5.5 builder requirements

Every product query under plan review must use the same statement builder as production.

```rust
pub struct VerifyPageSql {
    pub sql: String,
    pub params: Vec<QueryParam>,
    pub row_limit: u32,
    pub executed_sql: String,
    pub executed_params: Vec<QueryParam>,
}
```

Keep the proposed `build_verify_page_sql` entry point if required by the existing test boundary. It delegates to `VerifySql::page`.

There must be no separately authored test SQL.

### Add deletion criteria

- Zero recursive product SQL.
- Zero `strpos` membership.
- Zero duplicated execution selection fragments.
- Zero substring-based column dependency checks.
- Zero duplicated time grids.
- Zero permissive required-count extraction.
- Zero offset-based facet pagination.
- Zero product query construction in TypeScript.
- Zero additional warm catalog reads.

Use review and behavior tests to establish these properties. Avoid adding a permanent source-text lint for properties already enforced by the new ownership model.

Retain **C2–C4, V1, A1–A4, B5, U1 and live boot observations**.

---

# 16. Production-shape EXPLAIN and acceptance proof

The current [pg_verify_search.rs](crates/wyrd/wyrd-testing/tests/server_verification/pg_verify_search.rs) evidence is insufficient.

## 16.1 Existing problems

| Location | Problem |
|---|---|
| 179, 210, 328, 357 | Excludes `oracle_read_table_cut` from captured SQL |
| 480–510 | EXPLAIN helper receives SQL independently of production request controls |
| 501–507 | Trims plan indentation |
| 543–562 | Uses global plan-line matching for scan conditions |
| 635–665 | A bare limit can satisfy the bounded-ordering check |
| 676–758 | Retrieves cursorless Workbench SQL for list plans |

A plan for a 50-row cursorless Workbench query cannot prove a cursor-bearing 51-row production request.

## 16.2 Required Verify matrix

| Operation | Plain | Filtered | Real continuation | Bounded ordering |
|---|---|---|---|---|
| Verify list | Yes | Yes | Yes | Required |
| Grouped list | Yes | Yes | Yes | Required |
| Timeline | Yes | Yes | — | Inspect every sort |
| Top Verifiers | Yes | Yes | — | Required |
| Verdict facet | Yes | Yes | Yes | Required |
| Review-dependent search | Yes | Yes | Yes | Required |
| Group members | First | Final | Beyond end | Bounded ordinal population |
| Drift | Exact | Binding | Strict tie | 30 predecessors |

Verify the actual:

- SQL text.
- Positional binds.
- SQL lookahead.
- Oracle outer row limit.
- Cursor predicate.
- Sort tuple.
- Scan-local restrictions.
- Applicable join identities.

Preserve logical and physical parent/child structure.

A sibling filter cannot satisfy a different scan's requirement.

## 16.3 Required Observe and Metrics matrix

| Family | Acceptance evidence |
|---|---|
| Overview | Exactly eight independent statements, percentiles only on latency and where explicitly required |
| Logs | Exact identity, equal timestamp pagination, no bulk structured payload |
| Trace search | Short matching child on longest trace ranks correctly |
| Trace summary | Matching span counts and once-per-trace durations |
| Trace pruning | Actual touched files distinguish matching, context and unrelated partitions |
| Spans | Complete start/duration ordering and stable ties |
| Detail | 10,000 equal-time boundary, later-page exact selection and whole bounds |
| Facets | Self-exclusion, unchanged WHERE, real continuation and invalid cursor refusal |
| Discovery | Mixed native types and a relevant key after the old sample cutoff |
| Metric names | Two incompatible identities remain distinct |
| Metric series | Two grouping keys, null versus literal string, exact 20/21 overflow |
| Counter | Reset, signed decrease, tied timestamps and baseline |
| Histogram | Identical lengths with different bounds must fail |
| Home | Completion window, losing result exclusion, ranking and trend failure isolation |

## 16.4 StatementCapture

At one and fifty qualifying rows, independently capture:

1. Product HTTP requests and browser dependencies.
2. Every Oracle submission.
3. Every SQLx statement.
4. Existing authorization and metadata work.
5. Warm catalog reads.
6. Failed, aborted and speculative work.

The measurement must detect a deliberate extra Oracle submission and a deliberate catalog lookup.

Do not discard prohibited observations before classification.

## 16.5 Hot-path wait audit

The proposed redesign introduces no intended synchronous PostgreSQL analytical lookup, Scribe acknowledgement, Vault request or new object-storage dependency.

| Operation | Permitted existing work |
|---|---|
| Analytical selection | Existing authorized Oracle execution |
| Warm Oracle catalog | Zero additional statements |
| Verifier labels | Existing bounded Card metadata lookup |
| Authorization | Existing permission checks |
| Home dashboard pins | Existing batched asset metadata |
| Trace context | Existing Bifrost query storage access, identity-pruned |
| Execution publications | Existing explicitly requested authorized file access |
| Audit | Existing asynchronous outbox staging |

These are design requirements pending actual measurement.

No benchmark is proposed for this review. The current task expressly prohibits execution, and the repository requires explicit authorization for benchmarks.

---

# 17. Final recommendation

I would accept Option B as the remediation vehicle **with the amendments above**.

The implementation should end with three recognizable owners:

```text
VerifySql
    Exact execution selection, search, summary and evidence statements

ObserveSql
    Telemetry, trace, metric and named-operation statements

Analytics query
    Binds, predicates, selected results, time grids and bounded execution
```

The group-members issue requires one deliberate dependency decision. Approve native Variant array cardinality in the pinned DataFusion fork or revise the group read contract. Keeping the current recursive implementation would contradict the maintainer's rejection. Returning the retained selection to Rust or adding a second statement would contradict the settled design.

The remaining endpoint redesign fits the existing Rust-over-Bifrost architecture. It requires no new persistence, no generic SQL proxy, no browser-owned SQL, no new SDK surface and no additional browser request waves.

**Final status: FIX_REQUIRED.** The redesign is specified, the slice changes are identified, and runtime acceptance remains unverified by instruction.