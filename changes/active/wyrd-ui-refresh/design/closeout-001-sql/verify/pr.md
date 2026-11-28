# PR detail

Status: existing agreements plus proposals requiring approval.

Approved: flat PR metadata, separate verification state, execution-ID linkage and stable Verifier name ordering. The concrete four-query page composition below remains proposed.


### Current problems and agreed replacement

Current REVIEW_SETS_OF reads PR JSON from execution_inputs, caps member rows
at 201, groups generations in JavaScript and guesses member input timestamps
within milliseconds. Cause labels are inferred from adjacent history rather
than reading admission_cause. Labels need another registry lookup. The newer
branch's packed reviewRead is also rejected.

Use the approved flat PR records instead. Full field/nullability/layout proposal:
[closeout-001-schema.md](../../closeout-001-schema.md). That table is not present in the current core yet;
its schema/writer belong to CLOSE-001. The following are proposed page queries,
not a claim that these statements can execute against today's core schema.

### P1: one page of retained review generations

Bind provider host, stable repository ID and PR number. The Repository name in
the current route is display/navigation context; resolve provider identity through
the existing Repository owner once, or carry it in provider-based navigation.
Do not join by mutable repository owner/name or rely on a privileged SYSTEM read.

```sql
SELECT generation, observed_at, head_sha, title, full_name,
       admission_cause
FROM bifrost.github.pull_request_reviews
WHERE host = $1 AND repository_id = $2 AND pr_number = $3
GROUP BY generation, observed_at, head_sha, title, full_name, admission_cause
ORDER BY observed_at DESC, generation DESC
LIMIT 51;
```

One group per generation is necessary because the flat table has a row per
execution. This is not GROUPING SETS or nested member assembly. Read 51, show
50 generations. Continue by adding:

```sql
AND (observed_at < $4::timestamptz
     OR (observed_at = $4::timestamptz AND generation < $5))
```

Default selected generation is the first row of the first history page.
Following history pages does not silently select a different review. Use the
stored cause/title/name. The latest recorded timestamp determines latest,
with generation only a deterministic tie. History covers retained records for
this exact PR, not the unrelated Observe/Verify toolbar's time range. Do not
invent an epoch or hour-padding correctness bound. A trusted recorded timestamp
in a link can additionally prune its known day, without hiding old pinned IDs.

### P2: one page of the selected generation's Verifier executions

$4 is the selected/pinned generation. The first page does not depend on all
history pages being loaded; an exact old generation can be opened directly.

```sql
SELECT generation, observed_at, head_sha, title, full_name, admission_cause,
       repository_policy_ref,
       verifier_card_uid, verifier_ref, execution_id,
       admission_disposition, refusal_code, refusal_message
FROM bifrost.github.pull_request_reviews
WHERE host = $1 AND repository_id = $2 AND pr_number = $3
  AND generation = $4
ORDER BY verifier_ref['name'], verifier_ref['version'],
         verifier_card_uid, execution_id
LIMIT 51;
```

Read 51, display 50. Subsequent pages use the existing keyset construction over
that exact four-column order: compare name, then version text as a stable label
(not semantic precedence), then UID, then execution ID, all ascending. Build
the lexicographic OR/equality predicate with bound values; no SQL OFFSET.
The exact selected generation is carried in every page link. No member_position.
A missing pin remains missing; never substitute latest. An empty continuation
shows no more rows and a link to restart that generation's member list; no
hidden fallback to another generation.

The returned verifier_ref supplies names and exact version links. Remove the
PR page's cards.lookup label hydration; Card deletion does not rename its
frozen metadata. Provider links use stored host/full_name/number.

### P3: statuses/verdicts for this page's execution IDs

Run the identity-mode execution query from [the shared source](README.md#one-id-set-execution-query-for-session-members-and-pr-rows) once for these at most
50 IDs. Associate results by execution ID and Verifier UID. Do not put a
PR predicate in the verifier engine or call get_execution for each row.
A metadata refusal can be shown as a recorded admission refusal independently
of whether execution evidence is readable; do not manufacture a lifecycle
status or verdict from missing evidence.

### P4: failed requirement labels, only where readable

The current UI shows failed requirement IDs. Keep that behavior by reading
only the selected result IDs returned by P3, in one query:

```sql
SELECT result_id, execution_id,
       to_json(output -> 'requirements') AS requirements
FROM bifrost.verification.execution_outputs
WHERE result_id IN ($1, $2);
```

Bind 1…50 selected result IDs, skip when none exist. Project recorded requirement
judgments, not whole step outputs/reports. Selecting recorded failed IDs for
display is not recomputing the verdict. Keep this query separate from P3 so
missing sensitive-output permission does not hide otherwise-readable status
and verdict. No new failed_requirement_ids column or public API.

Clicking a report/execution uses the existing execution page/read. PR membership
is not a progress/result authority; do not compute an overall review verdict.

### PR read budget and permissions

After provider identity is resolved: initial latest page costs at most four
Bifrost statements in four dependent waves (history → members → summary →
requirements). Frozen names need no Card lookup. If selected generation is
already known, history/member reads can start together. Member continuation
reads P2/P3/P4 only, independent of member count. History continuation reads P1
only, leaving the selected execution page intact. Resolve an old name-based
route through the existing Repository owner once, not per row; count that
separately rather than treating identity resolution as free.

History and metadata rows can render before statuses; statuses/verdicts can
render before requirements. Failure of P4 affects failed-requirement display,
not status. A refused PR read never falls back to execution-input JSON.
The metadata list describes retained rows; do not invent an expected member
count, an all-history completeness guarantee or a new recovery mechanism.


## Implementation evidence required

Use existing tests for accepted-result selection, applicable filters, cursor
boundaries and permission failures. Capture row-independent statement budgets
at 1 and 50 rows; verify Bifrost range/identity pruning with existing evidence.
No new SQL in this proposal was executed: the local backend probe failed with
transport down. No production changes are authorized by this document alone.

## SvelteKit navigation

Follow the [shared loading/preloading contract](../README.md#sveltekit-loading-and-hover-preloading).
Use internal links and existing authenticated route loads so hovering a specific
execution, PR or page link preloads that destination. Do not fetch all linked
rows eagerly. The approved SQL and per-load budgets remain unchanged.
