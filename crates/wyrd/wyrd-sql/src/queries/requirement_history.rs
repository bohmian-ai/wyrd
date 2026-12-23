//! Index actual rule invocations after their result is durably delivered.
// raw-query grep allowlist: requirement history is indexed from the acknowledged result.

use serde_json::{Value, json};
use sqlx::types::Json;
use wyrd_spec::auth::CardPermissionScope;
use wyrd_spec::ids::{CardUid, ExecutionId};
use wyrd_spec::verification::execution::{
    RequirementHistoryEntry, RequirementHistoryPosition, RequirementHistoryRequest,
};

use crate::TenantConn;

/// Read restricted lineage for already-authorized result occurrences.
/// The caller must verify each returned identity against its authorized result.
///
/// # Errors
/// Returns a database error if the lookup fails.
pub async fn for_executions(
    conn: &mut TenantConn<'_>,
    executions: &[ExecutionId],
) -> Result<Vec<Value>, sqlx::Error> {
    let ids = executions
        .iter()
        .map(ExecutionId::as_uuid)
        .collect::<Vec<_>>();
    sqlx::query_scalar("SELECT jsonb_set(entry, '{reason}', '\"\"'::jsonb) FROM wyrd.requirement_history WHERE execution_id = ANY($1)")
        .bind(ids)
        .fetch_all(&mut **conn.transaction())
        .await
}

/// Insert a result's actual occurrences, absorbing identical redeliveries.
///
/// # Errors
/// Returns a database error if a referenced Card is missing or the insert fails.
pub async fn record(
    conn: &mut TenantConn<'_>,
    entries: &[RequirementHistoryEntry],
) -> Result<(), sqlx::Error> {
    if entries.is_empty() {
        return Ok(());
    }
    sqlx::query(
        "INSERT INTO wyrd.requirement_history
          (data_tenant_id, execution_id, result_id, rule_uid, subject_uid, verifier_uid,
           block_id, item_index, iteration_index, entry)
         SELECT wyrd.current_tenant(), (e #>> '{lineage,execution_id}')::uuid,
                (e ->> 'result_id')::uuid, (e #>> '{lineage,rule,uid}')::uuid,
                (e #>> '{lineage,subject,uid}')::uuid, (e #>> '{lineage,verifier,uid}')::uuid,
                e ->> 'id', coalesce((e ->> 'item_index')::bigint, -1),
                coalesce((e ->> 'iteration_index')::bigint, -1), e
           FROM jsonb_array_elements($1::jsonb) AS e
         ON CONFLICT (data_tenant_id, execution_id, block_id, item_index, iteration_index)
         DO NOTHING",
    )
    .bind(Json(entries))
    .execute(&mut **conn.transaction())
    .await?;
    Ok(())
}

/// Read a page after applying both source and execution visibility in SQL.
///
/// `None` grants all objects; an empty scope list grants none. Set references
/// must also be visible before an entry is included in the page.
///
/// # Errors
/// Returns a database error if the scoped query fails.
pub async fn page(
    conn: &mut TenantConn<'_>,
    rule: &CardUid,
    request: &RequirementHistoryRequest,
    cards: Option<&[CardPermissionScope]>,
    subjects: Option<&[CardPermissionScope]>,
    limit: u32,
) -> Result<Vec<Value>, sqlx::Error> {
    let scopes = |values: Option<&[CardPermissionScope]>| -> Value {
        Value::Array(
            values
                .unwrap_or_default()
                .iter()
                .map(|scope| match scope {
                    CardPermissionScope::Family { kind, name } => {
                        json!({"kind": kind.wire_name(), "name": name, "uid": null})
                    }
                    CardPermissionScope::Version { kind, name, uid } => {
                        json!({"kind": kind.wire_name(), "name": name, "uid": uid})
                    }
                })
                .collect(),
        )
    };
    let after: Option<&RequirementHistoryPosition> = request.after.as_ref();
    let execution = after.map(|a| a.execution_id.as_uuid());
    let block = after.map(|a| a.id.as_str());
    let item = after.map_or(-1_i64, |a| a.item_index.map_or(-1, i64::from));
    let iteration = after.map_or(-1_i64, |a| a.iteration_index.map_or(-1, i64::from));
    sqlx::query_scalar::<_, Value>(
        "SELECT jsonb_set(h.entry, '{reason}', '\"\"'::jsonb) FROM wyrd.requirement_history h
           LEFT JOIN wyrd.cards subject ON subject.card_uid = h.subject_uid
           JOIN wyrd.cards verifier ON verifier.card_uid = h.verifier_uid
          WHERE h.rule_uid = $1
            AND ($2::uuid IS NULL OR h.subject_uid = $2)
            AND ($12::text IS NULL OR (subject.kind = $12 AND subject.name = $13 AND subject.version = $14))
            AND ($3::boolean OR EXISTS (
                SELECT 1 FROM jsonb_to_recordset($4::jsonb) AS p(kind text, name text, uid uuid)
                 WHERE p.kind = subject.kind AND p.name = subject.name
                   AND (p.uid IS NULL OR p.uid = subject.card_uid)))
            AND ($5::boolean OR NOT EXISTS (
                SELECT 1 FROM jsonb_array_elements(h.entry #> '{lineage,set_refs}') AS s
                WHERE NOT EXISTS (
                    SELECT 1 FROM jsonb_to_recordset($6::jsonb) AS p(kind text, name text, uid uuid)
                     WHERE p.kind = s ->> 'kind' AND p.name = s ->> 'name'
                       AND (p.uid IS NULL OR p.uid::text = s ->> 'uid'))))
            AND ($5::boolean OR EXISTS (
                SELECT 1 FROM jsonb_to_recordset($6::jsonb) AS p(kind text, name text, uid uuid)
                 WHERE p.kind = verifier.kind AND p.name = verifier.name
                   AND (p.uid IS NULL OR p.uid = verifier.card_uid)))
            AND ($7::uuid IS NULL OR (h.execution_id, h.block_id, h.item_index, h.iteration_index)
                                     > ($7, $8, $9, $10))
          ORDER BY h.execution_id, h.block_id, h.item_index, h.iteration_index LIMIT $11",
    ).bind(rule.as_uuid())
     .bind(request.subject.as_ref().and_then(|s| s.uid.as_ref()).map(CardUid::as_uuid))
     .bind(subjects.is_none()).bind(scopes(subjects))
     .bind(cards.is_none()).bind(scopes(cards))
     .bind(execution).bind(block).bind(item).bind(iteration).bind(i64::from(limit))
     .bind(request.subject.as_ref().map(|s| s.kind.wire_name()))
     .bind(request.subject.as_ref().map(|s| s.name.as_str()))
     .bind(request.subject.as_ref().map(|s| s.version.as_str()))
     .fetch_all(&mut **conn.transaction()).await
}
