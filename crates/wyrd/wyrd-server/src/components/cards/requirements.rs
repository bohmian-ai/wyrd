//! Authorized loading of the exact rules used by a selection or Verifier.

use std::collections::{BTreeMap, HashMap, HashSet};

use wyrd_runtime::Permission;
use wyrd_runtime::permission::{Action, Resource};
use wyrd_spec::auth::CardPermissionScope;
use wyrd_spec::card::agent::ExecutionRoute;
use wyrd_spec::card::requirement::{
    MAX_REQUIREMENT_SELECTION, RequirementManifest, RequirementSelection, RequirementSetSpec,
    resolve_requirements,
};
use wyrd_spec::card::verifier::{CompiledRequirements, VerifierSpec};
use wyrd_spec::envelope::{CardKind, Spec, SpecHash};
use wyrd_spec::error::WyrdError;
use wyrd_spec::ids::{CardUid, ExecutionId};
use wyrd_spec::reference::{CardRef, CardRefIdentity, scope_child_card_refs};
use wyrd_spec::verification::TaskId;
use wyrd_spec::verification::execution::{
    ExecutedOutcome, RequirementResult, RequirementResultLineage,
};
use wyrd_spec::verification::execution::{
    RequirementHistoryEntry, RequirementHistoryPage, RequirementHistoryPosition,
    RequirementHistoryRequest,
};
use wyrd_sql::queries::cards::lookup_requirement_cards;
use wyrd_sql::row_types::cards::ParsedCardRow;
use wyrd_sql::{CardStatus, TenantConn};

use super::routes::authorize_card_objects;
use crate::components::auth::Caller;
use crate::http::error::WyrdErrorResponse;
use crate::state::{AppState, registry_db_error};
use axum::{Json, extract::State};

/// The authorized Cards needed to compile one selection.
#[derive(Default)]
pub(crate) struct RequirementCards {
    cards: HashMap<(CardRefIdentity, CardUid), (CardRef, Spec)>,
    preferred: HashMap<CardRefIdentity, (bool, chrono::DateTime<chrono::Utc>, CardUid)>,
}

impl RequirementCards {
    /// Resolve exact pins independently when a retired identity was reused.
    fn get(&self, reference: &CardRef) -> Option<&(CardRef, Spec)> {
        let identity = reference.identity_key();
        let uid = reference
            .uid
            .as_ref()
            .or_else(|| self.preferred.get(&identity).map(|rank| &rank.2))?;
        self.cards.get(&(identity, uid.clone()))
    }

    /// Load selected sets and rules in at most two scoped SQL statements.
    ///
    /// `pending` contains only earlier nodes of the current declaration. All
    /// other dependencies must be Active and readable by this caller.
    ///
    /// # Errors
    /// Refuses the entire selection if any pin is missing, inaccessible, stale,
    /// or not ready, and propagates database failures.
    pub(crate) async fn load(
        conn: &mut TenantConn<'_>,
        refs: &[CardRef],
        visible: Option<&[CardPermissionScope]>,
        pending: &HashSet<CardUid>,
    ) -> Result<Self, WyrdError> {
        Self::load_with_history(conn, refs, visible, pending, false, false).await
    }

    /// Load retained identities for history, including tombstoned sources.
    async fn load_with_history(
        conn: &mut TenantConn<'_>,
        refs: &[CardRef],
        visible: Option<&[CardPermissionScope]>,
        pending: &HashSet<CardUid>,
        historical: bool,
        selection_limit: bool,
    ) -> Result<Self, WyrdError> {
        if refs.len() > 10_000 {
            return Err(unavailable());
        }
        let mut cards = Self::default();
        Self::load_batch(conn, refs, visible, pending, historical, &mut cards).await?;
        if selection_limit {
            let mut count = refs.len();
            for reference in refs {
                if let Some((_, Spec::RequirementSet(set))) = cards.get(reference) {
                    count = count.saturating_add(set.members.len());
                    if count > MAX_REQUIREMENT_SELECTION {
                        return Err(WyrdError::Validation {
                            message: "selection: too many expanded references".into(),
                            details: serde_json::json!({"rule": "requirement", "path": "selection"}),
                        });
                    }
                }
            }
        }
        let member_counts = cards.cards.values().filter_map(|(_, spec)| match spec {
            Spec::RequirementSet(set) => Some(set.members.len()),
            _ => None,
        });
        if !member_counts_fit(member_counts, 10_000) {
            return Err(unavailable());
        }
        let members = cards
            .cards
            .values()
            .filter_map(|(_, spec)| match spec {
                Spec::RequirementSet(set) => Some(set),
                _ => None,
            })
            .flat_map(|set| {
                set.members
                    .iter()
                    .filter_map(|member| member.as_card_ref().cloned())
            })
            .collect::<Vec<_>>();
        if members.len() > 10_000 {
            return Err(unavailable());
        }
        if !members.is_empty() {
            Self::load_batch(conn, &members, visible, pending, historical, &mut cards).await?;
        }
        Ok(cards)
    }

    /// Read and check every supplied pin, including repeated pins.
    async fn load_batch(
        conn: &mut TenantConn<'_>,
        refs: &[CardRef],
        visible: Option<&[CardPermissionScope]>,
        pending: &HashSet<CardUid>,
        historical: bool,
        cards: &mut Self,
    ) -> Result<(), WyrdError> {
        if refs.is_empty() {
            return Ok(());
        }
        let rows = lookup_requirement_cards(conn, refs, visible, historical, 10_000).await?;
        let mut found = HashMap::new();
        let mut preferred = HashMap::new();
        for row in rows {
            let created_at = row.card.created_at;
            let row = ParsedCardRow::try_from(row.card).map_err(registry_db_error)?;
            if row.status != CardStatus::Active
                && !pending.contains(&row.card_uid)
                && !(historical
                    && matches!(row.status, CardStatus::Deprecated | CardStatus::Deleted))
            {
                continue;
            }
            let active = row.status == CardStatus::Active;
            let reference = CardRef {
                kind: row.kind,
                name: row.name,
                version: row.version,
                uid: Some(row.card_uid),
            };
            let identity = reference.identity_key();
            let uid = reference.uid.clone().ok_or_else(unavailable)?;
            let rank = (active, created_at, uid.clone());
            let candidate = preferred
                .entry(identity.clone())
                .or_insert_with(|| rank.clone());
            if rank > *candidate {
                *candidate = rank;
            }
            found.insert((identity, uid), (reference, row.spec));
        }
        let pinned = refs
            .iter()
            .filter(|reference| reference.uid.is_some())
            .map(CardRef::identity_key)
            .collect::<HashSet<_>>();
        for reference in refs {
            let identity = reference.identity_key();
            // A visible tombstone must not replace a filtered unpinned match.
            if historical
                && reference.uid.is_none()
                && pinned.contains(&identity)
                && !preferred.get(&identity).is_some_and(|rank| rank.0)
            {
                return Err(unavailable());
            }
            let uid = reference
                .uid
                .as_ref()
                .or_else(|| preferred.get(&identity).map(|rank| &rank.2));
            if !uid.is_some_and(|uid| found.contains_key(&(identity, uid.clone()))) {
                return Err(unavailable());
            }
        }
        cards.cards.extend(found);
        for (identity, rank) in preferred {
            let current = cards
                .preferred
                .entry(identity)
                .or_insert_with(|| rank.clone());
            if rank > *current {
                *current = rank;
            }
        }
        Ok(())
    }

    /// Compile only a transient copy of the registered Verifier.
    ///
    /// # Errors
    /// Returns the rule compiler's refusal for inconsistent selections.
    pub(crate) fn compile(
        &self,
        verifier: &VerifierSpec,
    ) -> Result<CompiledRequirements, WyrdError> {
        verifier.compile_requirements(|reference| self.get(reference).cloned())
    }

    /// Resolve a preview from the same authorized records used for registration.
    ///
    /// # Errors
    /// Returns a validation error for invalid or unavailable selections.
    fn manifest(&self, selection: &RequirementSelection) -> Result<RequirementManifest, WyrdError> {
        resolve_requirements(selection, |reference| self.get(reference).cloned())
    }
}

/// Stop counting as soon as the member budget is exhausted, before cloning.
fn member_counts_fit(mut counts: impl Iterator<Item = usize>, limit: usize) -> bool {
    counts
        .try_fold(0usize, |total, count| {
            total.checked_add(count).filter(|next| *next <= limit)
        })
        .is_some()
}

/// Resolve a complete requirement selection for the caller's tenant.
///
/// # Errors
/// Returns a permission, registry, or validation error if any selection is unavailable.
pub(crate) async fn resolve_for(
    state: &AppState,
    caller: &Caller,
    selection: &RequirementSelection,
) -> Result<RequirementManifest, WyrdError> {
    let visible = selection_access(state, caller, selection)?;
    let mut conn = state.registry_tenant_conn(caller.data_tenant_id).await?;
    let manifest = resolve_visible(&mut conn, selection, visible.as_deref(), false).await?;
    conn.commit().await.map_err(registry_db_error)?;
    Ok(manifest)
}

/// Validate and authorize a preview before borrowing a registry connection.
fn selection_access(
    state: &AppState,
    caller: &Caller,
    selection: &RequirementSelection,
) -> Result<Option<Vec<CardPermissionScope>>, WyrdError> {
    let count = selection.requirement_sets.len() + selection.requirements.len();
    if count > MAX_REQUIREMENT_SELECTION {
        return Err(WyrdError::registry_list_limit_out_of_range(
            u32::try_from(count).unwrap_or(u32::MAX),
            1_000,
        ));
    }
    authorize_card_objects(state, caller, "requirement.resolve", "requirements")
}

/// Resolve a selection under current grants in the caller's transaction.
/// Only retained reads may follow exact pins to retired Cards.
///
/// # Errors
/// Refuses incomplete, unauthorized, or oversized selections.
pub(crate) async fn resolve_in(
    conn: &mut TenantConn<'_>,
    state: &AppState,
    caller: &Caller,
    selection: &RequirementSelection,
    historical: bool,
) -> Result<RequirementManifest, WyrdError> {
    let visible = selection_access(state, caller, selection)?;
    resolve_visible(conn, selection, visible.as_deref(), historical).await
}

/// Resolve every supplied pin and set member within the same visibility scope.
async fn resolve_visible(
    conn: &mut TenantConn<'_>,
    selection: &RequirementSelection,
    visible: Option<&[CardPermissionScope]>,
    historical: bool,
) -> Result<RequirementManifest, WyrdError> {
    let refs = selection
        .requirement_sets
        .iter()
        .chain(&selection.requirements)
        .cloned()
        .collect::<Vec<_>>();
    if historical && refs.iter().any(|reference| reference.uid.is_none()) {
        return Err(unavailable());
    }
    let cards = RequirementCards::load_with_history(
        conn,
        &refs,
        visible,
        &HashSet::new(),
        historical,
        true,
    )
    .await?;
    cards.manifest(selection)
}

/// Preview the exact rules selected by sets and direct references.
#[utoipa::path(
    post, path = "/cards/requirements/resolve", request_body = RequirementSelection,
    responses((status = 200, description = "Resolved requirement manifest", body = RequirementManifest)),
    tag = "Cards"
)]
#[tracing::instrument(skip_all, fields(operation = "requirement.resolve"))]
pub(crate) async fn resolve_http(
    State(state): State<AppState>,
    caller: Caller,
    Json(selection): Json<RequirementSelection>,
) -> Result<Json<RequirementManifest>, WyrdErrorResponse> {
    Ok(Json(resolve_for(&state, &caller, &selection).await?))
}

/// Read actual invocations of a rule, filtered by current source and execution grants.
///
/// # Errors
/// Returns a refusal for an unavailable rule, invalid limit or missing read authority.
pub(crate) async fn history_for(
    state: &AppState,
    caller: &Caller,
    request: &RequirementHistoryRequest,
) -> Result<RequirementHistoryPage, WyrdError> {
    let limit = request.limit.unwrap_or(50);
    if !(1..=100).contains(&limit) {
        return Err(WyrdError::registry_list_limit_out_of_range(limit, 100));
    }
    let cards = authorize_card_objects(state, caller, "requirement.history", "requirements")?;
    if request.rule.kind != CardKind::Requirement {
        return Err(unavailable());
    }
    let subjects = caller
        .principal
        .effective_permissions
        .card_objects(&Resource::Executions, &Action::Read);
    if subjects.as_ref().is_some_and(Vec::is_empty) {
        crate::audit::authorize(
            state,
            caller,
            &Permission::executions_read_any(),
            "requirement.history",
            "requirements",
        )?;
    }
    let mut conn = state.registry_tenant_conn(caller.data_tenant_id).await?;
    let retained = RequirementCards::load_with_history(
        &mut conn,
        std::slice::from_ref(&request.rule),
        cards.as_deref(),
        &HashSet::new(),
        true,
        false,
    )
    .await?;
    let uid = retained
        .get(&request.rule)
        .and_then(|(reference, _)| reference.uid.as_ref())
        .ok_or_else(unavailable)?;
    let rows = wyrd_sql::queries::requirement_history::page(
        &mut conn,
        uid,
        request,
        cards.as_deref(),
        subjects.as_deref(),
        limit + 1,
    )
    .await
    .map_err(registry_db_error)?;
    conn.commit().await.map_err(registry_db_error)?;
    let mut entries = rows
        .into_iter()
        .map(|value| {
            let mut entry: RequirementHistoryEntry = serde_json::from_value(value)?;
            // Free text can refer to other restricted inputs or rules.
            entry.reason = format!("{:?}", entry.outcome);
            Ok::<_, serde_json::Error>(entry)
        })
        .collect::<Result<Vec<_>, _>>()
        .map_err(registry_db_error)?;
    let more = entries.len() > limit as usize;
    entries.truncate(limit as usize);
    let next = more
        .then(|| {
            entries.last().map(|entry| RequirementHistoryPosition {
                execution_id: entry.lineage.execution_id,
                id: entry.id.clone(),
                item_index: entry.item_index,
                iteration_index: entry.iteration_index,
            })
        })
        .flatten();
    Ok(RequirementHistoryPage { entries, next })
}

/// Read a permission scoped page of registered rule executions.
#[utoipa::path(
    post, path = "/cards/requirements/history", request_body = RequirementHistoryRequest,
    responses((status = 200, description = "Rule execution history", body = RequirementHistoryPage)),
    tag = "Cards"
)]
#[tracing::instrument(skip_all, fields(operation = "requirement.history"))]
pub(crate) async fn history_http(
    State(state): State<AppState>,
    caller: Caller,
    Json(request): Json<RequirementHistoryRequest>,
) -> Result<Json<RequirementHistoryPage>, WyrdErrorResponse> {
    Ok(Json(history_for(&state, &caller, &request).await?))
}

/// Compile an executable copy under the current caller's authority.
///
/// # Errors
/// Refuses execution if any pinned rule is unavailable or no longer readable.
pub(crate) async fn compile_for_execution(
    state: &AppState,
    caller: &Caller,
    verifier: &VerifierSpec,
) -> Result<Option<CompiledRequirements>, WyrdError> {
    if !verifier.has_requirement_references() {
        return Ok(None);
    }
    let mut conn = state.registry_tenant_conn(caller.data_tenant_id).await?;
    let compiled = compile_for_execution_in(&mut conn, state, caller, verifier).await?;
    conn.commit().await.map_err(registry_db_error)?;
    Ok(compiled)
}

/// Recheck the exact sources compiled for a direct execution before returning
/// its result. Unpinned declarations may have resolved differently since then.
pub(crate) async fn authorize_compiled_requirements(
    state: &AppState,
    caller: &Caller,
    compiled: &CompiledRequirements,
) -> Result<(), WyrdError> {
    let mut seen = HashSet::new();
    let refs = compiled
        .lineage
        .iter()
        .flat_map(|item| std::iter::once(&item.rule.reference).chain(&item.rule.set_refs))
        .filter(|reference| seen.insert((reference.identity_key(), reference.uid.clone())))
        .cloned()
        .collect::<Vec<_>>();
    if refs.is_empty() {
        return Ok(());
    }
    let visible = authorize_card_objects(state, caller, "requirement.read", "requirements")?;
    let mut conn = state.registry_tenant_conn(caller.data_tenant_id).await?;
    RequirementCards::load_batch(
        &mut conn,
        &refs,
        visible.as_deref(),
        &HashSet::new(),
        true,
        &mut RequirementCards::default(),
    )
    .await?;
    conn.commit().await.map_err(registry_db_error)
}

/// Check a background admission using its existing tenant transaction.
///
/// # Errors
/// Refuses any unavailable dependency or invalid compiled Verifier.
pub(crate) async fn compile_for_execution_in(
    conn: &mut TenantConn<'_>,
    state: &AppState,
    caller: &Caller,
    verifier: &VerifierSpec,
) -> Result<Option<CompiledRequirements>, WyrdError> {
    if !verifier.has_requirement_references() {
        return Ok(None);
    }
    let cards = declaration_cards(
        conn,
        state,
        caller,
        &Spec::Verifier(verifier.clone()),
        &HashSet::new(),
    )
    .await?;
    let compiled = cards.compile(verifier)?;
    compiled.spec.validate()?;
    Ok(Some(compiled))
}

/// Restore rule text only after checking the reader's current access to every
/// source. The durable result contains identities, never the copied statement.
///
/// # Errors
/// Refuses the result if any source is no longer available to the reader.
pub(crate) async fn restore_statements(
    state: &AppState,
    caller: &Caller,
    results: Vec<&mut RequirementResult>,
) -> Result<(), WyrdError> {
    let mut seen = HashSet::new();
    let refs = results
        .iter()
        .filter_map(|result| result.lineage.as_ref())
        .flat_map(|lineage| std::iter::once(&lineage.rule).chain(&lineage.set_refs))
        .filter(|reference| seen.insert((reference.identity_key(), reference.uid.clone())))
        .cloned()
        .collect::<Vec<_>>();
    if refs.is_empty() {
        return Ok(());
    }
    let visible = authorize_card_objects(state, caller, "requirement.read", "requirements")?;
    let mut conn = state.registry_tenant_conn(caller.data_tenant_id).await?;
    let cards = RequirementCards::load_with_history(
        &mut conn,
        &refs,
        visible.as_deref(),
        &HashSet::new(),
        true,
        false,
    )
    .await?;
    let executions = results
        .iter()
        .filter_map(|result| result.lineage.as_ref())
        .filter(|lineage| lineage.configuration_digest.is_none())
        .map(|lineage| lineage.execution_id)
        .collect::<HashSet<_>>()
        .into_iter()
        .collect::<Vec<_>>();
    let mut history = HashMap::new();
    if !executions.is_empty() {
        for value in wyrd_sql::queries::requirement_history::for_executions(&mut conn, &executions)
            .await
            .map_err(registry_db_error)?
        {
            let entry: RequirementHistoryEntry =
                serde_json::from_value(value).map_err(registry_db_error)?;
            history.insert(
                (
                    entry.lineage.execution_id,
                    entry.id,
                    entry.item_index,
                    entry.iteration_index,
                ),
                entry.lineage,
            );
        }
    }
    for result in results {
        if let Some(lineage) = &mut result.lineage {
            let Some((_, Spec::Requirement(rule))) = cards.get(&lineage.rule) else {
                return Err(unavailable());
            };
            result.statement.clone_from(&rule.statement);
            if lineage.configuration_digest.is_none()
                && let Some(stored) = history.get(&(
                    lineage.execution_id,
                    result.id.clone(),
                    result.item_index,
                    result.iteration_index,
                ))
                && stored.rule == lineage.rule
                && stored.set_refs == lineage.set_refs
                && stored.verifier == lineage.verifier
                && stored.subject == lineage.subject
                && stored.direct == lineage.direct
            {
                lineage
                    .configuration_digest
                    .clone_from(&stored.configuration_digest);
            }
        }
    }
    conn.commit().await.map_err(registry_db_error)?;
    Ok(())
}

/// Remove values derived from registered rules before writing the broadly
/// readable execution output. Native evaluation and checkpoints retain their
/// original values until evaluation has finished.
pub(crate) fn redact_output(outcome: &mut ExecutedOutcome) {
    if !outcome
        .requirements
        .iter()
        .any(|item| item.result.lineage.is_some())
    {
        return;
    }
    for item in &mut outcome.requirements {
        let result = &mut item.result;
        if let Some(lineage) = &mut result.lineage {
            lineage.configuration_digest = None;
            result.statement.clear();
        }
        result.reason = format!("{:?}", result.outcome);
        result.actual = None;
        for citation in &mut result.citations {
            citation.locator = None;
            citation.quote = None;
        }
        result.rejected_citations.clear();
        result.data = None;
        result.detail = None;
        item.provenance = None;
        item.tool_calls.clear();
    }
    for step in &mut outcome.steps {
        step.output = None;
        step.reason = None;
        step.provenance = None;
        step.tool_calls.clear();
    }
    // Generated evidence can contain text derived from a restricted rule.
    // Declared caller inputs are stored separately under their usual grants.
    outcome.evidence.clear();
}

/// Build the retained projection without copying values that it discards.
/// This is used only for executions with registered requirements.
pub(crate) fn retained_output(outcome: &ExecutedOutcome) -> ExecutedOutcome {
    use wyrd_spec::verification::execution::{
        Citation, RequirementDetails, RequirementResult, StepResult,
    };

    let requirements = outcome
        .requirements
        .iter()
        .map(|item| {
            let source = &item.result;
            let mut lineage = source.lineage.clone();
            if let Some(lineage) = &mut lineage {
                lineage.configuration_digest = None;
            }
            RequirementDetails {
                result: RequirementResult {
                    id: source.id.clone(),
                    step: source.step.clone(),
                    item_index: source.item_index,
                    iteration_index: source.iteration_index,
                    statement: if source.lineage.is_some() {
                        String::new()
                    } else {
                        source.statement.clone()
                    },
                    lineage,
                    outcome: source.outcome,
                    reason: format!("{:?}", source.outcome),
                    actual: None,
                    citations: source
                        .citations
                        .iter()
                        .map(|citation| Citation {
                            slot: citation.slot.clone(),
                            locator: None,
                            quote: None,
                        })
                        .collect(),
                    rejected_citations: Vec::new(),
                    data: None,
                    detail: None,
                },
                check: item.check.clone(),
                provenance: None,
                tool_calls: Vec::new(),
            }
        })
        .collect();
    let steps = outcome
        .steps
        .iter()
        .map(|step| StepResult {
            id: step.id.clone(),
            status: step.status,
            output: None,
            attempts: step.attempts,
            duration_ms: step.duration_ms,
            reason: None,
            provenance: None,
            tool_calls: Vec::new(),
        })
        .collect();
    ExecutedOutcome {
        verdict: outcome.verdict,
        requirements,
        steps,
        evidence: BTreeMap::new(),
    }
}

/// Record exact rule provenance on every actual invocation of a compiled check.
///
/// Repeated items and iterations retain their native coordinates; a recovered
/// occurrence keeps the same identity. Rule text is not copied into results.
///
/// # Errors
/// Returns an internal error if a check cannot be canonically encoded.
pub(crate) fn attach_lineage(
    outcome: &mut ExecutedOutcome,
    compiled: Option<&CompiledRequirements>,
    verifier: &CardRef,
    subject: Option<&CardRef>,
    execution: ExecutionId,
    routes: &std::collections::BTreeMap<TaskId, ExecutionRoute>,
) -> Result<(), WyrdError> {
    let Some(compiled) = compiled else {
        return Ok(());
    };
    for item in &mut outcome.requirements {
        let Some(source) = compiled
            .lineage
            .iter()
            .find(|source| source.id == item.result.id && source.step == item.result.step)
        else {
            continue;
        };
        let configuration = serde_json::json!({
            "check": item.check,
            "route": routes.get(&item.result.id),
        });
        let bytes = serde_jcs::to_vec(&configuration)
            .map_err(|_| WyrdError::internal("cannot encode requirement configuration"))?;
        item.result.lineage = Some(RequirementResultLineage {
            rule: source.rule.reference.clone(),
            set_refs: source.rule.set_refs.clone(),
            direct: source.rule.direct,
            verifier: verifier.clone(),
            subject: subject.cloned(),
            execution_id: execution,
            configuration_digest: Some(SpecHash::from_canonical_bytes(&bytes)),
        });
    }
    Ok(())
}

/// Load the references of a declaration after binding its sibling UIDs.
///
/// # Errors
/// Returns an authorization or registry error, without exposing missing pins.
pub(crate) async fn declaration_cards(
    conn: &mut TenantConn<'_>,
    state: &AppState,
    caller: &Caller,
    spec: &Spec,
    pending: &HashSet<CardUid>,
) -> Result<RequirementCards, WyrdError> {
    let refs = scope_child_card_refs(spec)
        .into_iter()
        .filter(|r| matches!(r.kind, CardKind::Requirement | CardKind::RequirementSet))
        .collect::<Vec<_>>();
    let visible = authorize_card_objects(state, caller, "requirement.resolve", "requirements")?;
    RequirementCards::load(conn, &refs, visible.as_deref(), pending).await
}

/// Check current visibility of retained rule sources before releasing
/// publication content that may contain their text.
pub(crate) async fn authorize_retained_requirements(
    conn: &mut TenantConn<'_>,
    state: &AppState,
    caller: &Caller,
    verifier: &VerifierSpec,
) -> Result<(), WyrdError> {
    let refs = scope_child_card_refs(&Spec::Verifier(verifier.clone()))
        .into_iter()
        .filter(|r| matches!(r.kind, CardKind::Requirement | CardKind::RequirementSet))
        .collect::<Vec<_>>();
    let visible = authorize_card_objects(state, caller, "requirement.read", "requirements")?;
    RequirementCards::load_with_history(
        conn,
        &refs,
        visible.as_deref(),
        &HashSet::new(),
        true,
        false,
    )
    .await?;
    Ok(())
}

/// Normalize a set after the server has bound its member references.
///
/// # Errors
/// Returns a validation error for invalid or conflicting members.
pub(crate) fn normalize_set(set: &mut RequirementSetSpec) -> Result<(), WyrdError> {
    set.normalize()
}

/// A missing, unreadable, inactive, or mismatched dependency.
fn unavailable() -> WyrdError {
    WyrdError::Validation {
        message: "a requested requirement dependency is unavailable".to_owned(),
        details: serde_json::json!({ "rule": "requirement", "path": "selection" }),
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::collections::HashSet;

    use serde_json::json;
    use uuid::Uuid;
    use wyrd_dev_fixtures::pg::PgFixture;
    use wyrd_spec::envelope::{CardKind, Spec};
    use wyrd_spec::ids::CardUid;
    use wyrd_spec::reference::CardRef;
    use wyrd_sql::TenantConn;

    use super::{RequirementCards, member_counts_fit};

    /// A reused name and version preserves both exact pins while an unpinned
    /// reference resolves to the active Card, even across separate batches.
    #[tokio::test]
    async fn historical_requirement_pins_preserve_reused_identity() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        let old_uid = Uuid::now_v7();
        let new_uid = Uuid::now_v7();
        let pool = fixture.superuser_pool().expect("superuser pool");
        let mut seed = pool.begin().await.expect("seed transaction");
        sqlx::query("SET LOCAL session_replication_role = replica")
            .execute(&mut *seed)
            .await
            .expect("skip foreign keys");
        for (uid, status, statement) in [
            (old_uid, "deleted", "Old statement"),
            (new_uid, "active", "New statement"),
        ] {
            sqlx::query(
                "INSERT INTO wyrd.cards (card_uid, data_tenant_id, kind, name, version, spec, spec_hash, \
                 status, sub_principal_id, act_principal_id) VALUES ($1, $2, 'Requirement', \
                 'reused-rule', '1.0.0', $3, 'h', $4, $1, $1)",
            )
            .bind(uid)
            .bind(fixture.data_tenant_id().as_uuid())
            .bind(sqlx::types::Json(json!({"statement":statement})))
            .bind(status)
            .execute(&mut *seed)
            .await
            .expect("seed Card");
        }
        seed.commit().await.expect("commit seed");
        let unpinned = CardRef {
            kind: CardKind::Requirement,
            name: "reused-rule".parse().expect("name"),
            version: "1.0.0".parse().expect("version"),
            uid: None,
        };
        let old = CardRef {
            uid: Some(CardUid::from_uuid(old_uid).expect("old UID")),
            ..unpinned.clone()
        };
        let new = CardRef {
            uid: Some(CardUid::from_uuid(new_uid).expect("new UID")),
            ..unpinned.clone()
        };
        let mut conn = TenantConn::acquire(fixture.app_pool(), fixture.data_tenant_id())
            .await
            .expect("tenant transaction");
        let pending = HashSet::new();
        let mut together = RequirementCards::default();
        RequirementCards::load_batch(
            &mut conn,
            &[old.clone(), new.clone(), unpinned.clone()],
            None,
            &pending,
            true,
            &mut together,
        )
        .await
        .expect("load both pins and unpinned reference");
        let statement = |cards: &RequirementCards, reference: &CardRef| {
            let (resolved, Spec::Requirement(rule)) = cards.get(reference).expect("resolved")
            else {
                panic!("expected requirement");
            };
            (resolved.clone(), rule.statement.clone())
        };
        assert_eq!(
            statement(&together, &old),
            (old.clone(), "Old statement".into())
        );
        assert_eq!(
            statement(&together, &new),
            (new.clone(), "New statement".into())
        );
        assert_eq!(
            statement(&together, &unpinned),
            (new.clone(), "New statement".into())
        );

        let mut separate = RequirementCards::default();
        for reference in [&old, &unpinned] {
            RequirementCards::load_batch(
                &mut conn,
                std::slice::from_ref(reference),
                None,
                &pending,
                true,
                &mut separate,
            )
            .await
            .expect("load separate batch");
        }
        assert_eq!(statement(&separate, &old), (old, "Old statement".into()));
        assert_eq!(
            statement(&separate, &unpinned),
            (new, "New statement".into())
        );
        conn.commit().await.expect("commit read");
    }

    /// Counting distinct set bodies stops at the first excess, before members
    /// can be cloned. The exact boundary still visits every body.
    #[test]
    fn member_budget_stops_at_first_excess() {
        let visited = Cell::new(0usize);
        let counter = &visited;
        let counts = |sizes: Vec<usize>| {
            sizes
                .into_iter()
                .inspect(move |_| counter.set(counter.get() + 1))
        };
        assert!(member_counts_fit(counts(vec![4_000, 6_000]), 10_000));
        assert_eq!(visited.get(), 2);
        visited.set(0);
        assert!(!member_counts_fit(
            counts(vec![4_000, 6_001, 9_000]),
            10_000
        ));
        assert_eq!(visited.get(), 2, "the last set must not be visited");
        visited.set(0);
        assert!(!member_counts_fit(
            counts(vec![usize::MAX, 1, 1]),
            usize::MAX
        ));
        assert_eq!(visited.get(), 2, "overflow must stop traversal");
    }
}
