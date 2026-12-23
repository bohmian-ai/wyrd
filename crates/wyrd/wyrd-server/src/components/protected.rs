//! Execute reviewed definitions on a separately isolated Wyrd deployment.
//!
//! The public deployment stores only approved identities and projections. The
//! operator deployment owns the full Card graph, native execution, and its
//! diagnostics. No caller may select an upstream, credential, or private Card.

use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use axum::Extension;
use axum::Json;
use axum::extract::{Path, State};
use reqwest::{Client, Url};
use secrecy::{ExposeSecret, SecretString};
use serde::Deserialize;
use serde_json::{Value, json};
use wyrd_runtime::Permission;
use wyrd_runtime::permission::CardPermissionScope;
use wyrd_spec::auth::PrincipalId;
use wyrd_spec::card::requirement::RequirementManifest;
use wyrd_spec::envelope::{CardKind, Spec, SpecHash};
use wyrd_spec::error::WyrdError;
use wyrd_spec::ids::{CardUid, DataTenantId, ExecutionId, SlotName};
use wyrd_spec::protected::{
    ProtectedExecutionReceipt, ProtectedExecutionRequest, ProtectedExecutionResult,
    ProtectedRequirementResult, ProtectedRuleLineage, ProtectedVerifierSelection,
};
use wyrd_spec::reference::CardRef;
use wyrd_spec::registry::GetCardResponse;
use wyrd_spec::vala::api::AuditOutcome;
use wyrd_spec::verification::execution::RequirementOutcome;
use wyrd_spec::verification::{TaskId, VerificationVerdict};
use wyrd_sql::queries::cards::{lookup_cards, lookup_historical_cards};
use wyrd_sql::row_types::cards::ParsedCardRow;
use wyrd_sql::{CardStatus, TenantConn};
use wyrd_utils::secret::read_secret_file;

use crate::audit;
use crate::components::auth::{AuthenticatedPrincipal, Caller};
use crate::components::cards::routes::authorize_card_objects;
use crate::config::{ConfigError, ProtectedVerifierConfig};
use crate::http::error::WyrdErrorResponse;
use crate::http::middleware::edge_timeout::EdgeTimer;
use crate::state::{AppState, registry_db_error};

/// Maximum private response size accepted for projection or inspection.
const MAX_RESPONSE_BYTES: usize = 4 * 1024 * 1024;

/// Maximum number of simultaneous upstream response buffers per process.
const RESPONSE_SLOTS: usize = 8;

/// Bound the isolated execution and its public projection after edge handoff.
const EXECUTION_TIMEOUT: Duration = Duration::from_secs(300);

/// Deployment owned, immutable bindings. Empty configuration disables writes.
#[derive(Debug, Clone, Default)]
pub struct ProtectedVerifiers {
    bindings: Arc<BTreeMap<(DataTenantId, CardUid), Binding>>,
}

/// One fixed isolated destination. Secrets never appear in debug output.
#[derive(Clone)]
struct Binding {
    config: ProtectedVerifierConfig,
    origin: Url,
    digest: String,
    client: Client,
    response_slots: Arc<tokio::sync::Semaphore>,
}

impl std::fmt::Debug for Binding {
    /// Print only the public identity.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Binding")
            .field("verifier", &self.config.verifier)
            .finish_non_exhaustive()
    }
}

impl ProtectedVerifiers {
    /// Load and validate operator bindings before the server starts.
    ///
    /// # Errors
    /// Rejects ambiguous identities, unsafe origins, missing credentials and
    /// duplicate public check identities. No protected route is enabled on failure.
    pub fn load(configs: &[ProtectedVerifierConfig]) -> Result<Self, ConfigError> {
        let invalid = || ConfigError::Invalid {
            message: "invalid protected Verifier configuration".into(),
        };
        let client = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(EXECUTION_TIMEOUT)
            .build()
            .map_err(|_| invalid())?;
        let mut bindings = BTreeMap::new();
        let mut names = HashSet::new();
        let response_slots = Arc::new(tokio::sync::Semaphore::new(RESPONSE_SLOTS));
        for config in configs {
            let Some(uid) = config.verifier.uid.clone() else {
                return Err(invalid());
            };
            let origin = Url::parse(&config.origin).map_err(|_| invalid())?;
            let local = origin
                .host_str()
                .is_some_and(|host| host == "127.0.0.1" || host == "[::1]");
            if config.verifier.kind != CardKind::Verifier
                || config
                    .requirements
                    .requirement_sets
                    .iter()
                    .any(|r| r.kind != CardKind::RequirementSet || r.uid.is_none())
                || config
                    .requirements
                    .requirements
                    .iter()
                    .any(|r| r.kind != CardKind::Requirement || r.uid.is_none())
                || config
                    .public_rule_checks
                    .values()
                    .any(|r| r.kind != CardKind::Requirement || r.uid.is_none())
                || config
                    .public_rule_checks
                    .keys()
                    .any(|id| !config.public_checks.values().any(|public| public == id))
                || !(origin.scheme() == "https" || (origin.scheme() == "http" && local))
                || origin.host_str().is_none()
                || !origin.username().is_empty()
                || origin.password().is_some()
                || origin.path() != "/"
                || origin.query().is_some()
                || origin.fragment().is_some()
                || config.publishers.is_empty()
                || config.inspectors.is_empty()
                || config.public_checks.values().collect::<HashSet<_>>().len()
                    != config.public_checks.len()
                || !names.insert((
                    config.tenant,
                    config.verifier.name.clone(),
                    config.verifier.version.clone(),
                ))
            {
                return Err(invalid());
            }
            let secret = |path: &std::path::Path| -> Result<SecretString, ConfigError> {
                let value = read_secret_file(path)
                    .map_err(|_| invalid())?
                    .trim()
                    .to_owned();
                if value.is_empty() {
                    return Err(invalid());
                }
                Ok(SecretString::from(value))
            };
            // Changing any authority bearing part invalidates the publication.
            let identity = json!({"origin": origin.as_str(), "verifier": config.private_verifier,
                "subject": config.private_subject, "checks": config.public_checks,
                "requirements": config.requirements, "rule_checks": config.public_rule_checks});
            let bytes = serde_jcs::to_vec(&identity).map_err(|_| invalid())?;
            let digest = SpecHash::from_canonical_bytes(&bytes).to_string();
            let execution_token = secret(&config.execution_token_file)?;
            let inspection_token = secret(&config.inspection_token_file)?;
            if execution_token.expose_secret() == inspection_token.expose_secret() {
                return Err(invalid());
            }
            let binding = Binding {
                config: config.clone(),
                origin,
                digest,
                client: client.clone(),
                response_slots: response_slots.clone(),
            };
            if bindings.insert((config.tenant, uid), binding).is_some() {
                return Err(invalid());
            }
        }
        Ok(Self {
            bindings: Arc::new(bindings),
        })
    }

    /// Select an exact public identity within the authenticated tenant.
    fn get(&self, caller: &Caller, verifier: &CardRef) -> Result<&Binding, WyrdError> {
        let binding = verifier
            .uid
            .as_ref()
            .and_then(|uid| self.bindings.get(&(caller.data_tenant_id, uid.clone())));
        binding
            .filter(|b| b.config.verifier == *verifier)
            .ok_or_else(unavailable)
    }
}

impl Binding {
    /// Fetch only a fixed path on the operator origin; never follow redirects or
    /// expose provider errors, URLs, response bodies, or credentials.
    async fn request(
        &self,
        path: &str,
        body: Option<Value>,
        inspect: bool,
    ) -> Result<(Value, tokio::sync::OwnedSemaphorePermit), WyrdError> {
        // Reserve before sending so stalled upstreams cannot grow the buffer
        // count without bound. Dropping the future releases the reservation.
        let permit = self
            .response_slots
            .clone()
            .try_acquire_owned()
            .map_err(|_| unavailable())?;
        let url = self.origin.join(path).map_err(|_| unavailable())?;
        // Reopen both files so operators can rotate credentials without a restart.
        // Reject identical credentials even during rotation.
        let execution_path = self.config.execution_token_file.clone();
        let inspection_path = self.config.inspection_token_file.clone();
        let (execution_token, inspection_token) = tokio::task::spawn_blocking(move || {
            let execution = read_secret_file(&execution_path)?;
            let inspection = read_secret_file(&inspection_path)?;
            Ok::<_, &'static str>((
                SecretString::from(execution.trim().to_owned()),
                SecretString::from(inspection.trim().to_owned()),
            ))
        })
        .await
        .map_err(|_| unavailable())?
        .map_err(|_| unavailable())?;
        if execution_token.expose_secret().is_empty()
            || inspection_token.expose_secret().is_empty()
            || execution_token.expose_secret() == inspection_token.expose_secret()
        {
            return Err(unavailable());
        }
        let token = if inspect {
            &inspection_token
        } else {
            &execution_token
        };
        let request = if let Some(body) = body {
            self.client.post(url).json(&body)
        } else {
            self.client.get(url)
        };
        let mut credential =
            reqwest::header::HeaderValue::from_str(&format!("Bearer {}", token.expose_secret()))
                .map_err(|_| unavailable())?;
        credential.set_sensitive(true);
        let mut response = request
            .header("x-wyrd-access-token", credential)
            .send()
            .await
            .map_err(|_| unavailable())?
            .error_for_status()
            .map_err(|_| unavailable())?;
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|_| unavailable())? {
            if bytes.len().saturating_add(chunk.len()) > MAX_RESPONSE_BYTES {
                return Err(unavailable());
            }
            bytes.extend_from_slice(&chunk);
        }
        let value = serde_json::from_slice(&bytes).map_err(|_| unavailable())?;
        Ok((value, permit))
    }

    /// Read the root as an explicitly authorized inspector, checking its pin.
    async fn inspect(&self) -> Result<GetCardResponse, WyrdError> {
        let path = format!("/v1/cards/by-uid/Verifier/{}", self.config.private_verifier);
        let (value, _permit) = self.request(&path, None, true).await?;
        let card: GetCardResponse = serde_json::from_value(value).map_err(|_| unavailable())?;
        if card.card.kind != CardKind::Verifier
            || card.card.metadata.uid.as_ref() != Some(&self.config.private_verifier)
        {
            return Err(unavailable());
        }
        Ok(card)
    }
}

/// The only error returned for unavailable private definitions and providers.
fn unavailable() -> WyrdError {
    WyrdError::registry_card_not_found("protected verifier".to_owned())
}

/// Keep a protected result's existence private when a caller lacks access.
fn conceal_result_denial(error: WyrdError) -> WyrdError {
    match error {
        // A scoped lookup omits unreadable pins. The resolver reports that
        // incomplete selection as validation failure, even for a valid pin.
        WyrdError::PermissionDeniedRbac { .. } | WyrdError::Validation { .. } => unavailable(),
        other => other,
    }
}

/// Evaluate the tenant's ordinary permission and the operator's independent
/// principal allowlist, recording both decisions without private metadata.
fn privileged(
    state: &AppState,
    caller: &Caller,
    allowed: &[PrincipalId],
    permission: Permission,
    operation: &str,
) -> Result<(), WyrdError> {
    let event = audit::authorize_recording_denial(
        state,
        caller,
        &permission,
        operation,
        "protected verifier",
    )?;
    if !allowed.contains(&caller.principal.id) {
        state.bifrost.scribe_outbox().stage(
            caller.data_tenant_id,
            audit::audit_event(
                caller,
                operation,
                "protected verifier",
                &permission.to_string(),
                AuditOutcome::Denied,
            ),
        );
        return Err(WyrdError::PermissionDeniedRbac {
            message: "protected Verifier access denied".into(),
            details: json!({"required": "operator authorization"}),
        });
    }
    state
        .bifrost
        .scribe_outbox()
        .stage(caller.data_tenant_id, event);
    Ok(())
}

/// Check the customer subject independently of the operator's execution grant.
async fn subject(
    conn: &mut TenantConn<'_>,
    state: &AppState,
    caller: &Caller,
    reference: &CardRef,
    historical: bool,
) -> Result<CardRef, WyrdError> {
    let visible = authorize_card_objects(
        state,
        caller,
        "protected.subject.read",
        "protected verifier",
    )?;
    let rows = if historical {
        lookup_historical_cards(conn, std::slice::from_ref(reference), visible.as_deref()).await
    } else {
        lookup_cards(
            conn,
            std::slice::from_ref(reference),
            &[],
            false,
            visible.as_deref(),
        )
        .await
    }
    .map_err(registry_db_error)?;
    let mut resolved = None;
    for row in rows {
        let card = ParsedCardRow::try_from(row.card).map_err(registry_db_error)?;
        if (card.status == CardStatus::Active
            || historical && matches!(card.status, CardStatus::Deprecated | CardStatus::Deleted))
            && card.kind == reference.kind
            && card.name == reference.name
            && card.version == reference.version
            && reference
                .uid
                .as_ref()
                .is_none_or(|uid| uid == &card.card_uid)
        {
            resolved = Some(CardRef {
                kind: card.kind,
                name: card.name,
                version: card.version,
                uid: Some(card.card_uid),
            });
        }
    }
    resolved.ok_or_else(unavailable)
}

/// Activate or revoke the exact operator reviewed binding.
#[utoipa::path(post, path = "/protected/verifiers/publish", request_body = ProtectedVerifierSelection,
    responses((status = 204, description = "Binding published")), tag = "Protected execution")]
pub(crate) async fn publish(
    State(state): State<AppState>,
    caller: Caller,
    authenticated: AuthenticatedPrincipal,
    Json(selection): Json<ProtectedVerifierSelection>,
) -> Result<axum::http::StatusCode, WyrdErrorResponse> {
    set_publication(&state, &caller, authenticated, &selection.verifier, true).await?;
    Ok(axum::http::StatusCode::NO_CONTENT)
}

/// Revoke the public binding without removing its history.
#[utoipa::path(post, path = "/protected/verifiers/revoke", request_body = ProtectedVerifierSelection,
    responses((status = 204, description = "Binding revoked")), tag = "Protected execution")]
pub(crate) async fn revoke(
    State(state): State<AppState>,
    caller: Caller,
    authenticated: AuthenticatedPrincipal,
    Json(selection): Json<ProtectedVerifierSelection>,
) -> Result<axum::http::StatusCode, WyrdErrorResponse> {
    set_publication(&state, &caller, authenticated, &selection.verifier, false).await?;
    Ok(axum::http::StatusCode::NO_CONTENT)
}

/// Publish only a preconfigured binding after checking the private root exists.
async fn set_publication(
    state: &AppState,
    caller: &Caller,
    authenticated: AuthenticatedPrincipal,
    verifier: &CardRef,
    enabled: bool,
) -> Result<(), WyrdError> {
    let binding = state.protected_verifiers.get(caller, verifier)?;
    privileged(
        state,
        caller,
        &binding.config.publishers,
        Permission::card_write(),
        "protected.publish",
    )?;
    let mut caller = caller.clone();
    let private = if enabled {
        let private = binding.inspect().await?;
        // Inspection can wait on a remote deployment. Refresh authority
        // before resolving customer rules or committing publication.
        caller.principal = state
            .auth
            .authority
            .authorize(state.postgres.wyrd(), &authenticated.into_verified())
            .await?;
        privileged(
            state,
            &caller,
            &binding.config.publishers,
            Permission::card_write(),
            "protected.publish.complete",
        )?;
        Some(private)
    } else {
        None
    };
    let mut conn = state.registry_tenant_conn(caller.data_tenant_id).await?;
    if let Some(private) = private {
        let manifest = binding.manifest(&mut conn, state, &caller, false).await?;
        let Spec::Verifier(verifier) = &private.card.spec else {
            return Err(unavailable());
        };
        // A mapped public rule must match the statement the pinned private
        // check actually judges. The evaluator remains on the isolated server.
        for (private_id, public_id) in &binding.config.public_checks {
            if !verifier.declared_checks().any(|(id, _)| id == private_id) {
                return Err(unavailable());
            }
            if let Some(reference) = binding.config.public_rule_checks.get(public_id) {
                let rule = manifest
                    .requirements
                    .iter()
                    .find(|r| &r.reference == reference)
                    .ok_or_else(unavailable)?;
                if !verifier.all_requirements().any(|r| {
                    r.id == *private_id && r.requirement.is_none() && r.statement == rule.statement
                }) {
                    return Err(unavailable());
                }
            }
        }
    }
    // Serialize both publication and revocation with ordinary declarations.
    wyrd_sql::queries::cards::lock_version_line(&mut conn, CardKind::Verifier, &verifier.name)
        .await?;
    if enabled {
        let named = wyrd_sql::queries::cards::find_card_by_ref(
            &mut conn,
            CardKind::Verifier,
            &verifier.name,
            &verifier.version,
        )
        .await?;
        let uid = verifier.uid.as_ref().ok_or_else(unavailable)?;
        let identified = wyrd_sql::queries::cards::fetch_card_row(&mut conn, uid)
            .await
            .map_err(registry_db_error)?;
        if named.is_some() || identified.is_some() {
            return Err(unavailable());
        }
    }
    let changed = wyrd_sql::queries::protected::publish(
        &mut conn,
        verifier,
        &binding.digest,
        caller.principal.id,
        enabled,
    )
    .await
    .map_err(registry_db_error)?;
    if !changed {
        return Err(unavailable());
    }
    conn.commit().await.map_err(registry_db_error)?;
    Ok(())
}

/// Inspect the private root only for an independently allowlisted principal.
#[utoipa::path(post, path = "/protected/verifiers/inspect", request_body = ProtectedVerifierSelection,
    responses((status = 200, description = "Private root Card", body = GetCardResponse)), tag = "Protected execution")]
pub(crate) async fn inspect(
    State(state): State<AppState>,
    caller: Caller,
    authenticated: AuthenticatedPrincipal,
    Json(selection): Json<ProtectedVerifierSelection>,
) -> Result<Json<GetCardResponse>, WyrdErrorResponse> {
    let binding = state
        .protected_verifiers
        .get(&caller, &selection.verifier)?;
    privileged(
        &state,
        &caller,
        &binding.config.inspectors,
        Permission::card_read(),
        "protected.inspect",
    )?;
    let card = binding.inspect().await?;
    let principal = state
        .auth
        .authority
        .authorize(state.postgres.wyrd(), &authenticated.into_verified())
        .await?;
    let caller = Caller {
        principal,
        ..caller
    };
    privileged(
        &state,
        &caller,
        &binding.config.inspectors,
        Permission::card_read(),
        "protected.inspect.complete",
    )?;
    Ok(Json(card))
}

/// The upstream result is decoded into an allowlist of fields. All other data,
/// including reasons, statements, citations, actual values and steps, is ignored.
#[derive(Deserialize)]
struct PrivateResult {
    execution_id: ExecutionId,
    verifier: CardRef,
    subject: CardRef,
    outcome: PrivateOutcome,
}

/// Only native decision fields may cross the projection boundary.
#[derive(Deserialize)]
struct PrivateOutcome {
    verdict: VerificationVerdict,
    requirements: Vec<PrivateRequirement>,
}

/// No text produced by the provider is accepted for public projection.
#[derive(Deserialize)]
struct PrivateRequirement {
    id: TaskId,
    outcome: RequirementOutcome,
    item_index: Option<u32>,
    iteration_index: Option<u32>,
}

impl Binding {
    /// Resolve the operator-approved public selection under the current caller.
    async fn manifest(
        &self,
        conn: &mut TenantConn<'_>,
        state: &AppState,
        caller: &Caller,
        historical: bool,
    ) -> Result<RequirementManifest, WyrdError> {
        let selection = &self.config.requirements;
        let manifest = if selection.requirement_sets.is_empty() && selection.requirements.is_empty()
        {
            RequirementManifest {
                schema_version: 1,
                requirement_sets: Vec::new(),
                requirements: Vec::new(),
            }
        } else {
            crate::components::cards::requirements::resolve_in(
                conn, state, caller, selection, historical,
            )
            .await?
        };
        if self.config.public_rule_checks.values().any(|reference| {
            !manifest
                .requirements
                .iter()
                .any(|rule| &rule.reference == reference)
        }) || manifest.requirements.iter().any(|rule| {
            !self
                .config
                .public_rule_checks
                .values()
                .any(|reference| reference == &rule.reference)
        }) {
            return Err(unavailable());
        }
        Ok(manifest)
    }

    /// Project native decisions using operator approved identities and fixed reasons.
    fn project(
        &self,
        raw: Value,
        verifier: CardRef,
        subject: CardRef,
        manifest: &RequirementManifest,
    ) -> Result<(ProtectedExecutionResult, ExecutionId), WyrdError> {
        let result: PrivateResult = serde_json::from_value(raw).map_err(|_| unavailable())?;
        if result.verifier.uid.as_ref() != Some(&self.config.private_verifier)
            || result.subject.uid.as_ref() != Some(&self.config.private_subject)
        {
            return Err(unavailable());
        }
        let requirements = result
            .outcome
            .requirements
            .into_iter()
            .filter_map(|item| {
                let id = self.config.public_checks.get(&item.id)?.clone();
                let reason = match item.outcome {
                    RequirementOutcome::Passed => "Requirement passed.",
                    RequirementOutcome::Failed => "Requirement failed.",
                    RequirementOutcome::Inconclusive => "Requirement was inconclusive.",
                    RequirementOutcome::NotApplicable => "Requirement did not apply.",
                }
                .to_owned();
                Some(ProtectedRequirementResult {
                    lineage: self
                        .config
                        .public_rule_checks
                        .get(&id)
                        .and_then(|reference| {
                            manifest
                                .requirements
                                .iter()
                                .find(|rule| &rule.reference == reference)
                                .map(|rule| ProtectedRuleLineage {
                                    rule: rule.reference.clone(),
                                    set_refs: rule.set_refs.clone(),
                                    direct: rule.direct,
                                })
                        }),
                    id,
                    outcome: item.outcome,
                    reason,
                    item_index: item.item_index,
                    iteration_index: item.iteration_index,
                })
            })
            .collect();
        Ok((
            ProtectedExecutionResult {
                execution_id: ExecutionId::new_v7(),
                verifier,
                subject,
                verdict: result.outcome.verdict,
                requirements,
            },
            result.execution_id,
        ))
    }
}

/// Execute the fixed native Verifier and retain only its approved projection.
#[utoipa::path(post, path = "/protected/verifiers/execute", request_body = ProtectedExecutionRequest,
    responses((status = 200, description = "Public execution receipt", body = ProtectedExecutionReceipt)), tag = "Protected execution")]
pub(crate) async fn execute(
    State(state): State<AppState>,
    caller: Caller,
    authenticated: AuthenticatedPrincipal,
    edge_timer: Option<Extension<EdgeTimer>>,
    Json(request): Json<ProtectedExecutionRequest>,
) -> Result<Json<ProtectedExecutionReceipt>, WyrdErrorResponse> {
    let binding = state.protected_verifiers.get(&caller, &request.verifier)?;
    let uid = request.verifier.uid.clone().ok_or_else(unavailable)?;
    audit::authorize(
        &state,
        &caller,
        &Permission::verifier_run(CardPermissionScope::exact(&request.verifier, uid)),
        "protected.execute",
        "protected verifier",
    )?;
    if serde_json::to_vec(&request.inputs)
        .map_err(|_| unavailable())?
        .len()
        > 1_048_576
    {
        return Err(unavailable().into());
    }
    let mut conn = state.registry_tenant_conn(caller.data_tenant_id).await?;
    let public_subject = subject(&mut conn, &state, &caller, &request.subject, false).await?;
    let manifest = binding.manifest(&mut conn, &state, &caller, false).await?;
    if !wyrd_sql::queries::protected::published(&mut conn, &request.verifier, &binding.digest)
        .await
        .map_err(registry_db_error)?
    {
        return Err(unavailable().into());
    }
    conn.commit().await.map_err(registry_db_error)?;
    if let Some(Extension(timer)) = edge_timer {
        timer.hand_off();
    }
    tokio::time::timeout(EXECUTION_TIMEOUT, async {
        let inputs = request
            .inputs
            .into_iter()
            .map(|(slot, value)| (slot, json!({"kind": "json", "value": value})))
            .collect::<BTreeMap<SlotName, _>>();
        let (raw, permit) = binding
            .request(
                "/v1/verification/execute",
                Some(json!({"verifier_card_uid": binding.config.private_verifier,
        "card_uid": binding.config.private_subject, "inputs": inputs})),
                false,
            )
            .await?;
        let (result, private_execution) =
            binding.project(raw, request.verifier, public_subject, &manifest)?;
        drop(permit);
        // Resolve the token's current authority again before releasing a result.
        // The caller captured at request admission may have lost grants meanwhile.
        let principal = state
            .auth
            .authority
            .authorize(state.postgres.wyrd(), &authenticated.into_verified())
            .await?;
        let caller = Caller {
            principal,
            ..caller
        };
        let uid = result.verifier.uid.clone().ok_or_else(unavailable)?;
        audit::authorize(
            &state,
            &caller,
            &Permission::verifier_run(CardPermissionScope::exact(&result.verifier, uid)),
            "protected.execute.complete",
            "protected verifier",
        )?;
        // Recheck after the remote call; revocation while it ran prevents delivery.
        let mut conn = state.registry_tenant_conn(caller.data_tenant_id).await?;
        subject(&mut conn, &state, &caller, &result.subject, false).await?;
        binding.manifest(&mut conn, &state, &caller, false).await?;
        if !wyrd_sql::queries::protected::published(&mut conn, &result.verifier, &binding.digest)
            .await
            .map_err(registry_db_error)?
        {
            return Err(unavailable().into());
        }
        wyrd_sql::queries::protected::record(&mut conn, &result, private_execution)
            .await
            .map_err(registry_db_error)?;
        conn.commit().await.map_err(registry_db_error)?;
        Ok(Json(ProtectedExecutionReceipt {
            execution_id: result.execution_id,
        }))
    })
    .await
    .map_err(|_| WyrdErrorResponse::from(unavailable()))?
}

/// Read a projection under current publication and customer subject permissions.
#[utoipa::path(get, path = "/protected/verifiers/results/{execution_id}",
    params(("execution_id" = String, Path, description = "Public execution ID")),
    responses((status = 200, description = "Approved public result", body = ProtectedExecutionResult)), tag = "Protected execution")]
pub(crate) async fn result(
    State(state): State<AppState>,
    caller: Caller,
    Path(id): Path<ExecutionId>,
) -> Result<Json<ProtectedExecutionResult>, WyrdErrorResponse> {
    let mut conn = state.registry_tenant_conn(caller.data_tenant_id).await?;
    let value = wyrd_sql::queries::protected::result(&mut conn, id)
        .await
        .map_err(registry_db_error)?
        .ok_or_else(unavailable)?;
    let result: ProtectedExecutionResult =
        serde_json::from_value(value).map_err(|_| unavailable())?;
    let binding = state.protected_verifiers.get(&caller, &result.verifier)?;
    binding
        .manifest(&mut conn, &state, &caller, true)
        .await
        .map_err(conceal_result_denial)?;
    if !wyrd_sql::queries::protected::published(&mut conn, &result.verifier, &binding.digest)
        .await
        .map_err(registry_db_error)?
    {
        return Err(unavailable().into());
    }
    let subject = subject(&mut conn, &state, &caller, &result.subject, true)
        .await
        .map_err(conceal_result_denial)?;
    conn.commit().await.map_err(registry_db_error)?;
    let scope = CardPermissionScope::exact(&subject, subject.uid.clone().ok_or_else(unavailable)?);
    audit::authorize(
        &state,
        &caller,
        &Permission::protected_results_read(scope.clone()),
        "protected.result.read",
        "protected verifier",
    )
    .map_err(conceal_result_denial)?;
    audit::authorize(
        &state,
        &caller,
        &Permission::executions_read(scope),
        "protected.result.read",
        "protected verifier",
    )
    .map_err(conceal_result_denial)?;
    Ok(Json(result))
}

/// Register the protected operations on the tenant authenticated surface.
pub fn router() -> utoipa_axum::router::OpenApiRouter<AppState> {
    use utoipa_axum::routes;
    utoipa_axum::router::OpenApiRouter::new()
        .routes(routes!(publish))
        .routes(routes!(revoke))
        .routes(routes!(inspect))
        .routes(routes!(execute))
        .routes(routes!(result))
}
