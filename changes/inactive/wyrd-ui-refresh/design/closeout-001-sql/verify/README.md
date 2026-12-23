# Verify: shared execution reads

Page contracts: [Overview](overview.md), [Execution](execution.md), [PR](pr.md).
This file defines their shared source once; it is not another page query.
Existing calculation is approved. Identity-mode reuse for session summaries
and selected-result drift context/history is now approved in the page files;
other page changes require their own recorded approval. Reuse schemas.ts::EXECUTIONS; no new table,
API or independent lifecycle reducer.

The [CLOSE-002 design](../../closeout-002/README.md) retains these approved
reads. Individual-requirement discovery is excluded by the maintainer; no
failure-ID column or output-query dependency is added. The main Verify
Repository facet and its 5-default/12-all-open read ceilings are approved in
overview.md. Shared
checkpoint selection, session/PR batches and drift history remain approved.

## Shared rules and source of truth

The overview lists recent executions, not one collapsed latest row per Verifier.
Selecting one opens that exact execution. Grouping rows by Service/Run is a
presentation choice, not a combined verdict or a different execution population.

Keep the existing three-table execution source:

| Table | Owns |
|---|---|
| bifrost.verification.execution_inputs | Execution identity, exact Verifier UID, input-recorded time, origin and subject/workload dimensions |
| bifrost.verification.execution_events | Recorded lifecycle status; checkpoints select the accepted result ID |
| bifrost.verification.results | Selected result's verdict and execution/window timing |
| bifrost.verification.execution_outputs | Recorded requirement judgments, step outputs and report payload; read only when needed and permitted |
| bifrost.github.pull_request_reviews | Separate frozen PR/admission metadata and execution links; approved flat table adaptation in CLOSE-001 |

The input-recorded range selects executions. Their status/outcome are latest
recorded state when read, even if they finished after the range's upper bound.
Never replace checkpoint-selected result with MAX(ended_at): a retry can leave
an unselected result. Preserve direct-execution handling.

All reads run under existing viewer authorization. Use the ordinary execution
service for exact inspection, including its authorization/live-coordination
behavior; do not replace it with browser-owned state logic or add a new API.

### Keep the shared execution calculation

The current source below is the approved foundation, not a proposed new table
or view. Query text composition prepends this source to its SELECT; Open in
Query must show the expanded statement and all binds. Existing owner:
packages/ui/src/lib/schemas.ts::EXECUTIONS.

This readable CTE spelling describes the same calculation. Reuse one owner;
do not maintain a CTE implementation alongside the current inline source.
The agreed projection omits PR-specific JSON fields, which move to the
optional metadata join defined in overview.md, and exposes existing result
window columns for the agreed exact drift-context reads.

```sql
WITH executions AS (
  SELECT i.execution_id, i.recorded_at, i.verifier_card_uid,
         i.binding_id, i.group_id, i.origin, i.run_id,
         i.subject_kind, i.subject_name, i.subject_version,
         i.subject_card_uid, i.workload_card_uid,
         CASE WHEN i.subject_kind = 'Repository'
              THEN i.subject_name END AS repository,
         i.service_name, i.service_version, i.deployment_environment,
         r.result_id, r.verdict, r.started_at, r.ended_at,
         r.window_start, r.window_end,
         CASE WHEN i.origin = 'direct'
              THEN CASE WHEN r.result_id IS NOT NULL
                        THEN 'completed' ELSE 'not recorded' END
              ELSE coalesce(s.status, 'pending') END AS status
  FROM bifrost.verification.execution_inputs i
  LEFT JOIN (
    SELECT execution_id,
           last_value(status ORDER BY occurred_at, event_id)
             FILTER (WHERE event = 'status') AS status,
           last_value(value -> 'terminal' ->> 'result_id'
                      ORDER BY sequence, event_id)
             FILTER (WHERE event = 'checkpoint') AS result_id
    FROM bifrost.verification.execution_events
    WHERE event IN ('status', 'checkpoint')
      AND occurred_at >= $1::timestamptz - INTERVAL '1 hour'
    GROUP BY execution_id
  ) s ON s.execution_id = i.execution_id
  LEFT JOIN bifrost.verification.results r
    ON r.execution_id = i.execution_id
   AND r.ended_at >= $1::timestamptz - INTERVAL '1 hour'
   AND (i.origin = 'direct' OR r.result_id = s.result_id)
  WHERE i.recorded_at >= $1::timestamptz
    AND i.recorded_at < $2::timestamptz
)
```

The supporting lookback is inherited unchanged, not a new guarantee or new
padding recommendation. The event aggregation and joins are necessary because
identity, lifecycle and outcome are separate existing records. No additional
head/projection table, packed row decoder or per-execution inspection loop.

For the SELECTs below, append the same typed filters through the existing
Binds.where owner. It emits only allowlisted column predicates, bound values,
IS NULL for a null selection and IS DISTINCT FROM for negated equality.
Status/verdict predicates apply to the derived source. Pagination predicates
apply only to the list. Every query uses the same resolved $1/$2.

### One ID-set execution query for session members and PR rows

Use the same status/result-selection owner as the overview, with an explicit
ID-set source predicate instead of the overview's input-recorded range. The
concrete two-ID instance is below; bind 1…50 IDs, no string interpolation and
no statement per ID. It is one identity lookup, not a synthetic time range.

```sql
SELECT i.execution_id, i.verifier_card_uid, i.binding_id,
       CASE WHEN i.subject_kind = 'Repository'
            THEN i.subject_name END AS repository,
       s.status AS recorded_status,
       CASE WHEN i.origin = 'direct'
              THEN CASE WHEN r.result_id IS NOT NULL
                        THEN 'completed' ELSE 'not recorded' END
            ELSE coalesce(s.status, 'pending') END AS status,
       r.result_id, r.verdict, r.ended_at, r.window_start, r.window_end
FROM bifrost.verification.execution_inputs i
LEFT JOIN (
  SELECT execution_id,
         last_value(status ORDER BY occurred_at, event_id)
           FILTER (WHERE event = 'status') AS status,
         last_value(value -> 'terminal' ->> 'result_id'
                    ORDER BY sequence, event_id)
           FILTER (WHERE event = 'checkpoint') AS result_id
  FROM bifrost.verification.execution_events
  WHERE execution_id IN ($1, $2) AND event IN ('status', 'checkpoint')
  GROUP BY execution_id
) s ON s.execution_id = i.execution_id
LEFT JOIN bifrost.verification.results r
  ON r.execution_id = i.execution_id
 AND (i.origin = 'direct' OR r.result_id = s.result_id)
WHERE i.execution_id IN ($1, $2);
```

Render range and identity predicates through the existing execution-source
owner so this is not a second implementation of status selection. The projection
must remain summary-only; do not fabricate a complete VerificationExecutionState
object merely to keep the old component prop type. Session rows need only
execution ID, recorded status and verdict. Missing evidence stays missing.
Preserve source-snapshot ordering by associating these summaries with its IDs.

