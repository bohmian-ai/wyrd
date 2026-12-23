//! Generate the consumed outputs derived from `wyrd-spec` contracts.
//!
//! The written outputs are the UI problem examples and the TypeScript error-code
//! union, which `mise run codegen:check` keeps reproducible. The `contracts`
//! mode prints the SDK wire-contract bundle that the TypeScript type emitter and
//! the docs diagram check read from a pipe or temporary file.

use std::error::Error as StdError;
use std::fmt::Write as _;
use std::fs;
use std::path::Path;

use schemars::SchemaGenerator;
use serde_json::{Map, Value, json, to_string_pretty};
use wyrd_spec::analytics::{
    AnalyticsAsset, AnalyticsAssetList, AnalyticsAssetQuery, AnalyticsAssetSummary,
    AnalyticsExecution, AnalyticsHome, AssetAccessList, AssetPageQuery, AssetReferenceList,
    AssetRevisionList, CopyAnalyticsAssetRequest, CreateAnalyticsAssetRequest, DashboardExecution,
    ExecuteAnalyticsRequest, ExecuteDashboardDefinitionRequest, ExecuteDashboardRequest,
    GrantAssetAccessRequest, ListAnalyticsAssetsQuery, ListAssetAccessQuery,
    SelectAnalyticsHomeRequest, SetMaintainerRequest, UpdateAnalyticsAssetRequest,
};
use wyrd_spec::auth::{
    AbsoluteUrl, AccessCounts, AccessQuery, AccessSummary, CallbackQuery, CreateGroupRequest,
    CreateRoleBindingRequest, CreateServicePrincipalRequest, CreateServicePrincipalResponse,
    CredentialListQuery, CredentialListResponse, CurrentUserProfile, GatewayAccess, GroupList,
    IssuedCredential, IssuerUrl, LoginInitResponse, PrincipalChoicePage, PrincipalChoiceQuery,
    PrincipalKindTag, PrincipalPage, PrincipalQuery, PutRoleRequest, RevokePrincipalRequest,
    RoleBindingList, RoleBindingQuery, RoleList, RoleQuery, TokenAudience, TokenRequest,
    TokenResponse,
};
use wyrd_spec::card::agent::AgentSpec;
use wyrd_spec::card::artifact::{ArtifactSpec, FrameworkAdapterRef};
use wyrd_spec::card::audit::AuditSpec;
use wyrd_spec::card::data::{
    DataInterface, DataSchema, DataSpec, DataSplit, DataStats, SplitStrategy, SqlLogic,
};
use wyrd_spec::card::drift::DriftSpec;
use wyrd_spec::card::experiment::ExperimentSpec;
use wyrd_spec::card::field::FieldSpec;
use wyrd_spec::card::mcp::McpSpec;
use wyrd_spec::card::model::{
    HuggingFaceTask, ModelInterface, ModelSignature, ModelSpec, SampleInput, SampleInputKind,
    TaskType, TfSaveFormat, TorchSaveFormat,
};
use wyrd_spec::card::operator::{
    HttpAuth, HttpMethod, NotifyChannel, OperatorAction, OperatorBudget, OperatorFailureContext,
    OperatorSpec, PagerDutySeverity,
};
use wyrd_spec::card::policy::{InvokeContext, InvokeOutcome, PolicyDecision, PolicySpec};
use wyrd_spec::card::prompt::{ParameterName, PromptRef, PromptSpec};
use wyrd_spec::card::repository::{RepositoryProvider, RepositorySpec};
use wyrd_spec::card::requirement::{RequirementManifest, RequirementSelection};
use wyrd_spec::card::service::{LockedComponent, ServiceLock};
use wyrd_spec::card::service::{
    ServiceRuntime, ServiceRuntimeKind, ServiceRuntimeMode, ServiceRuntimePolicy, ServiceSpec,
};
use wyrd_spec::card::source::{
    LogConnection, MetricsConnection, SourceAuth, SourceKind, SourceSpec, SqlConnection,
    TraceConnection,
};
use wyrd_spec::card::trigger::{TriggerActivation, TriggerSpec};
use wyrd_spec::card::verifier::{VerificationBinding, VerifierSpec};
use wyrd_spec::envelope::{Card, CardKind};
use wyrd_spec::error::WyrdError;
use wyrd_spec::experiment::{
    ExperimentSource, MetricHistoryQuery, MetricPoint, RunArtifact, RunArtifactsQuery, RunFile,
    RunFilesQuery, RunQuery, RunRecord, RunSummary,
};
use wyrd_spec::gateway::{
    GatewayAccountingEntryV1, GatewayAttemptSpanFieldsV1, GatewayCallPayloadV1,
    GatewayCapturePolicy, GatewayCapturePolicyWrite, GatewayControlsView, GatewayDeploymentsView,
    GatewayFallbackOverride, GatewayFallbackPolicy, GatewayGovernancePatch,
    GatewayGovernancePolicy, GatewayModelPricing, GatewayOverviewView, GatewayPriceRetired,
    GatewayPriceRetirement, GatewayPriceVersionWrite, GatewayPricingView, GatewayStatusView,
    GatewayViewQuery, ProviderCredentialInventory, ProviderCredentialView, ProviderCredentialWrite,
    ProviderDeployment,
};
use wyrd_spec::github_connection::{
    GithubConnectResponse, GithubConnectionView, GithubPullRequestReviewRequest,
    GithubPullRequestReviewResponse,
};
use wyrd_spec::operator_connection::{
    CreateOperatorConnectionRequest, OperatorConnectionView, UpdateOperatorConnectionRequest,
};
use wyrd_spec::protected::{
    ProtectedExecutionReceipt, ProtectedExecutionRequest, ProtectedExecutionResult,
    ProtectedVerifierSelection,
};
use wyrd_spec::reference::CardRef;
use wyrd_spec::registry::{
    ArtifactInventoryResponse, ArtifactManifestEntry, CardDeclarationOutcome, CardFilePreview,
    CardFilePreviewRequest, CardInventoryResponse, CardLifecycleStatus, CardLocator,
    CardLookupRequest, CardLookupResponse, CardSubmission, CardSummary, CardUploadEntry,
    CardUploadPlan, DeclarationOperationId, DeclarationOutcomeKind, DeclarationReceipt,
    DeclarationReplaySeed, DeclareCardRequest, DeclareCardResponse, DeleteCardResponse,
    GetCardResponse, ListCardsRequest, ListCardsResponse, ListRepositoriesRequest,
    ListRepositoriesResponse, ListVersionsResponse, RelatedCardsRequest, RelatedCardsResponse,
    RelativeArtifactPath, StoredArtifactEntry,
};
use wyrd_spec::rum::{
    RumApplication, RumApplicationList, RumApplicationPage, RumApplicationWrite, RumBatch,
    RumBatchReceipt, RumErrorDetail, RumErrorGroupList, RumErrorOccurrenceList, RumExplorer,
    RumExplorerQuery, RumPageQuery, RumPerformance, RumRange, RumSessionList, RumSessionTimeline,
    RumSourceArtifact, RumSourceArtifactIdentity, RumSourceArtifactList,
};
use wyrd_spec::run::{RunKind, RunRef};
use wyrd_spec::security::{SecretRef, TlsConfig};
use wyrd_spec::storage::{
    AbortResponse, DownloadInitRequest, DownloadInitResponse, DownloadPlan,
    LocalBlobUploadResponse, PartUrlResponse, UploadCompleteRequest, UploadCompleteResponse,
    UploadInitRequest, UploadInitResponse, UploadPlan, VerificationGuarantee, WireProtocol,
};
use wyrd_spec::tenant_policy::{
    PutTenantResourcesRequest, TenantPolicyDocument, TenantPolicyRevision, TenantResourcesRevision,
    UsagePricingDocument, UsagePricingRevision,
};
use wyrd_spec::usage::{UsageQuery, UsageReport};
use wyrd_spec::vala::BifrostError;
use wyrd_spec::vala::api::{
    AlterTableRequest, AuditEvent, AuditOutcome, AuthMethod, BifrostQueryRequest,
    BifrostTableDescription, BifrostTableEntry, CancelRunningQueryRequest,
    CancelRunningQueryResponse, DataTypeSpec, FieldSpec as BifrostFieldSpec,
    GetRunningQueryRequest, ListRunningQueriesResponse, ListTablesQuery, NullOrderWire,
    PhysicalLayoutWire, QueryTerminalFrame, RegisterOutcome, RegisterTableRequest,
    RegisterTableResponse, RunningQueryLifecycleState, RunningQueryProgress, RunningQuerySummary,
    SortDirectionWire, SortKeyWire, TableStatus, TimeGranularityWire, TimeUnit,
    ValidatePredicateRequest, ValidatePredicateResponse,
};
use wyrd_spec::vala::expiration::ExpirationHorizon;
use wyrd_spec::vala::query_profile::{
    GetQueryProfileRequest, QueryExecutionProfile, QueryProfileHistoryEntry,
};
use wyrd_spec::vala::trace::SpanRecord;
use wyrd_spec::verification::execution::{
    ApprovalDecision, ApprovalReceipt, CancelExecutionResponse, EnqueueVerificationResponse,
    EvidencePlanRequest, EvidencePlanResponse, ExecutionPageQuery, InvocationPage, Publication,
    PublicationPage, PublicationSelector, PublishEvidenceResponse, VerificationDetails,
    VerificationExecutionState, VerificationRequest, VerificationResult,
};
use wyrd_spec::verification::execution::{RequirementHistoryPage, RequirementHistoryRequest};
use wyrd_spec::verification::feedback::{
    FindingAssessment, FindingFeedback, FindingFeedbackPage, FindingFeedbackQuery, FindingTarget,
    SaveFindingFeedbackRequest,
};
use wyrd_spec::verification::report::{CodeReviewReport, ReviewInspection};
use wyrd_spec::verification::{ExecutionPlan, VerificationBindingStatus};

/// Writes the consumed generated outputs, or prints the transient contract bundle.
///
/// Run from the repository root. Without arguments it rewrites the UI problem
/// examples and the TypeScript error-code union. With `contracts` it writes
/// nothing and prints [`contracts`] to stdout for the TypeScript type emitter
/// and the docs diagram check, so no schema tree is committed.
///
/// # Errors
/// Returns serialization or filesystem failures from any output, or an
/// unknown argument.
fn main() -> Result<(), Box<dyn StdError>> {
    match std::env::args().nth(1).as_deref() {
        None => {
            write_problem_examples(Path::new("crates/wyrd-spec/schemas"))?;
            fs::write(
                "crates/wyrd-spec/schemas/requirement-manifest-v1.schema.json",
                format!("{}\n", to_string_pretty(&requirement_manifest_schema()?)?),
            )?;
            write_ts_error_codes(Path::new("sdks/wyrd-sdk-ts/wyrd/src/error-codes.ts"))
        }
        Some("contracts") => {
            println!("{}", to_string_pretty(&contracts())?);
            Ok(())
        }
        Some(other) => Err(format!("unknown argument {other:?}; expected `contracts`").into()),
    }
}

/// The response always carries resolved UIDs and only rule or set identities.
fn requirement_manifest_schema() -> Result<Value, Box<dyn StdError>> {
    let mut schema = serde_json::to_value(schemars::schema_for!(RequirementManifest))?;
    let reference = &mut schema["$defs"]["CardRef"];
    reference["description"] = json!("An exact, server resolved requirement or set reference.");
    reference["required"]
        .as_array_mut()
        .expect("CardRef has required fields")
        .push(json!("uid"));
    reference["properties"]["uid"] = json!({"$ref": "#/$defs/CardUid"});
    schema["$defs"]["CardKind"]["enum"] = json!(["Requirement", "RequirementSet"]);
    let kind = |kind: &str| {
        json!({"allOf": [
            {"$ref": "#/$defs/CardRef"},
            {"properties": {"kind": {"const": kind}}}
        ]})
    };
    schema["properties"]["requirement_sets"]["items"] = kind("RequirementSet");
    schema["$defs"]["ResolvedRequirement"]["properties"]["ref"] = kind("Requirement");
    schema["$defs"]["ResolvedRequirement"]["properties"]["set_refs"]["items"] =
        kind("RequirementSet");
    Ok(schema)
}

/// Registers each listed type as a named root of one shared schema
/// generator, as a heap-allocated list of `(type name, schema)` pairs, so a
/// long root list never builds a large array on the stack.
///
/// # Panics
/// Panics if a derived schema fails to serialize, which a `JsonSchema`
/// derive cannot produce.
macro_rules! roots {
    ($generator:ident, $($ty:ty),+ $(,)?) => {
        vec![$((
            stringify!($ty).to_owned(),
            serde_json::to_value($generator.subschema_for::<$ty>())
                .expect("a derived schema serializes"),
        )),+]
    };
}

/// Builds one JSON document holding every SDK-facing wire contract.
///
/// All roots share a single JSON Schema 2020-12 generator, so each Rust type
/// appears once under `$defs` by its schema name, and `roots` maps each root's
/// Rust type name (or its import alias) to its schema. Consumers resolve
/// `#/$defs/<name>` within this one document. The bundle is transient: it is
/// printed, never committed.
///
/// # Panics
/// Panics if a derived schema fails to serialize, which a `JsonSchema` derive
/// cannot produce.
fn contracts() -> Value {
    let mut generator = SchemaGenerator::default();
    let roots: Map<String, Value> = roots!(
        generator,
        Card,
        CardKind,
        CardRef,
        RunKind,
        RunRef,
        ServiceLock,
        LockedComponent,
        FieldSpec,
        DataSchema,
        SplitStrategy,
        DataSplit,
        DataInterface,
        SqlLogic,
        DataStats,
        DataSpec,
        ModelSpec,
        ModelInterface,
        TaskType,
        ModelSignature,
        SampleInput,
        SampleInputKind,
        TorchSaveFormat,
        TfSaveFormat,
        HuggingFaceTask,
        ExperimentSpec,
        PromptSpec,
        PromptRef,
        ParameterName,
        AgentSpec,
        DriftSpec,
        TriggerSpec,
        TriggerActivation,
        RepositorySpec,
        RepositoryProvider,
        VerifierSpec,
        VerificationBinding,
        OperatorSpec,
        OperatorAction,
        NotifyChannel,
        HttpMethod,
        HttpAuth,
        OperatorBudget,
        PagerDutySeverity,
        OperatorFailureContext,
        SourceSpec,
        SourceKind,
        SqlConnection,
        MetricsConnection,
        LogConnection,
        TraceConnection,
        SourceAuth,
        ServiceSpec,
        ServiceRuntime,
        ServiceRuntimeKind,
        ServiceRuntimeMode,
        ServiceRuntimePolicy,
        PolicySpec,
        InvokeContext,
        InvokeOutcome,
        PolicyDecision,
        McpSpec,
        AuditSpec,
        ArtifactSpec,
        FrameworkAdapterRef,
        UploadInitRequest,
        UploadInitResponse,
        UploadPlan,
        UploadCompleteRequest,
        UploadCompleteResponse,
        PartUrlResponse,
        AbortResponse,
        LocalBlobUploadResponse,
        DownloadInitRequest,
        DownloadInitResponse,
        DownloadPlan,
        WireProtocol,
        VerificationGuarantee,
        CardSubmission,
        ArtifactManifestEntry,
        CardDeclarationOutcome,
        CardUploadPlan,
        CardUploadEntry,
        DeclareCardRequest,
        DeclareCardResponse,
        DeclarationReceipt,
        DeclarationReplaySeed,
        DeclarationOperationId,
        RelativeArtifactPath,
        CardLifecycleStatus,
        DeclarationOutcomeKind,
        GetCardResponse,
        DeleteCardResponse,
        CardSummary,
        ListCardsRequest,
        ListCardsResponse,
        CardInventoryResponse,
        CardLookupRequest,
        CardLookupResponse,
        RequirementSelection,
        RequirementManifest,
        RequirementHistoryRequest,
        RequirementHistoryPage,
        ProtectedVerifierSelection,
        ProtectedExecutionRequest,
        ProtectedExecutionReceipt,
        ProtectedExecutionResult,
        RelatedCardsRequest,
        RelatedCardsResponse,
        ListRepositoriesRequest,
        ListRepositoriesResponse,
        ListVersionsResponse,
        CardLocator,
        ArtifactInventoryResponse,
        StoredArtifactEntry,
        TokenRequest,
        TokenResponse,
        AbsoluteUrl,
        IssuerUrl,
        LoginInitResponse,
        CallbackQuery,
        PrincipalKindTag,
        RevokePrincipalRequest,
        TokenAudience,
        CreateServicePrincipalRequest,
        CreateServicePrincipalResponse,
        IssuedCredential,
        CredentialListResponse,
        CredentialListQuery,
        CurrentUserProfile,
        AccessSummary,
        AccessQuery,
        AccessCounts,
        CreateRoleBindingRequest,
        RoleBindingList,
        RoleBindingQuery,
        RoleList,
        RoleQuery,
        PutRoleRequest,
        GroupList,
        CreateGroupRequest,
        PrincipalPage,
        PrincipalQuery,
        PrincipalChoicePage,
        PrincipalChoiceQuery,
        SecretRef,
        TlsConfig,
        GatewayAccess,
        ProviderCredentialWrite,
        ProviderCredentialView,
        ProviderDeployment,
        GatewayFallbackPolicy,
        GatewayFallbackOverride,
        GatewayGovernancePolicy,
        GatewayCapturePolicyWrite,
        GatewayCapturePolicy,
        GatewayAccountingEntryV1,
        GatewayCallPayloadV1,
        GatewayAttemptSpanFieldsV1,
        GatewayStatusView,
        GatewayViewQuery,
        GatewayOverviewView,
        GatewayDeploymentsView,
        GatewayControlsView,
        GatewayPricingView,
        ProviderCredentialInventory,
        GatewayGovernancePatch,
        GatewayPriceVersionWrite,
        GatewayModelPricing,
        GatewayPriceRetirement,
        GatewayPriceRetired,
        BifrostTableEntry,
        BifrostTableDescription,
        TableStatus,
        DataTypeSpec,
        BifrostFieldSpec,
        TimeUnit,
        TimeGranularityWire,
        SortDirectionWire,
        NullOrderWire,
        SortKeyWire,
        PhysicalLayoutWire,
        RegisterTableRequest,
        RegisterOutcome,
        RegisterTableResponse,
        AlterTableRequest,
        BifrostQueryRequest,
        RunningQueryLifecycleState,
        RunningQueryProgress,
        RunningQuerySummary,
        ListRunningQueriesResponse,
        GetRunningQueryRequest,
        CancelRunningQueryRequest,
        CancelRunningQueryResponse,
        ListTablesQuery,
        ValidatePredicateRequest,
        ValidatePredicateResponse,
        QueryTerminalFrame,
        QueryExecutionProfile,
        GetQueryProfileRequest,
        QueryProfileHistoryEntry,
        AuditEvent,
        AuthMethod,
        AuditOutcome,
        VerificationRequest,
        EvidencePlanRequest,
        EvidencePlanResponse,
        EnqueueVerificationResponse,
        VerificationBindingStatus,
        VerificationResult,
        VerificationExecutionState,
        PublishEvidenceResponse,
        ApprovalDecision,
        ApprovalReceipt,
        InvocationPage,
        PublicationPage,
        Publication,
        CancelExecutionResponse,
        ExecutionPageQuery,
        PublicationSelector,
        ExecutionPlan,
        VerificationDetails,
        ReviewInspection,
        CodeReviewReport,
        FindingTarget,
        FindingAssessment,
        SaveFindingFeedbackRequest,
        FindingFeedback,
        FindingFeedbackQuery,
        FindingFeedbackPage,
        CreateOperatorConnectionRequest,
        UpdateOperatorConnectionRequest,
        OperatorConnectionView,
        GithubConnectResponse,
        GithubConnectionView,
        GithubPullRequestReviewRequest,
        GithubPullRequestReviewResponse,
        UsageQuery,
        UsageReport,
        TenantPolicyDocument,
        TenantPolicyRevision,
        PutTenantResourcesRequest,
        TenantResourcesRevision,
        UsagePricingDocument,
        UsagePricingRevision,
        SpanRecord,
        ExperimentSource,
        RunSummary,
        RunRecord,
        RunArtifact,
        MetricPoint,
        RunQuery,
        MetricHistoryQuery,
        RunArtifactsQuery,
        RunFile,
        RunFilesQuery,
        CardFilePreviewRequest,
        CardFilePreview,
        RumApplicationWrite,
        RumApplication,
        RumApplicationList,
        RumApplicationPage,
        RumExplorer,
        RumExplorerQuery,
        RumBatch,
        RumBatchReceipt,
        RumSourceArtifactIdentity,
        RumSourceArtifact,
        RumSourceArtifactList,
        RumRange,
        RumPageQuery,
        RumSessionList,
        RumSessionTimeline,
        RumErrorGroupList,
        RumErrorOccurrenceList,
        RumErrorDetail,
        RumPerformance,
        AnalyticsAsset,
        AnalyticsAssetList,
        AnalyticsAssetQuery,
        AnalyticsAssetSummary,
        AnalyticsExecution,
        AnalyticsHome,
        AssetAccessList,
        AssetPageQuery,
        AssetReferenceList,
        AssetRevisionList,
        CopyAnalyticsAssetRequest,
        CreateAnalyticsAssetRequest,
        DashboardExecution,
        ExecuteAnalyticsRequest,
        ExecuteDashboardDefinitionRequest,
        ExecuteDashboardRequest,
        GrantAssetAccessRequest,
        ListAnalyticsAssetsQuery,
        ListAssetAccessQuery,
        SelectAnalyticsHomeRequest,
        SetMaintainerRequest,
        UpdateAnalyticsAssetRequest,
    )
    .into_iter()
    .collect();
    sort_keys(json!({ "roots": roots, "$defs": generator.definitions() }))
}

/// Emit the TypeScript `WyrdErrorCode` literal union from the derive-backed
/// catalog, so `wyrd-ai` never hand-maintains the code set.
///
/// Codes are sorted and de-duplicated for a stable, reviewable diff.
///
/// # Errors
/// Returns filesystem failures writing `path`.
fn write_ts_error_codes(path: &Path) -> Result<(), Box<dyn StdError>> {
    let codes: std::collections::BTreeSet<&str> = WyrdError::codes().into_iter().collect();
    let variants = codes.iter().fold(String::new(), |mut variants, code| {
        write!(variants, "\n  | \"{code}\"").expect("writing to a String cannot fail");
        variants
    });
    fs::write(
        path,
        format!(
            "// Generated by `mise run codegen:regen` from `wyrd_spec::error::WyrdError`. Do not edit.\n\n\
             /** Stable Wyrd error code from the derive-backed catalog. */\n\
             export type WyrdErrorCode ={variants};\n"
        ),
    )?;
    Ok(())
}

/// Exports safe BFF examples to `out` using the same error projection as the Rust server.
///
/// The UI imports `ui_problem_examples.json` so its problem payloads match the
/// derive-backed catalog without duplicating wire metadata.
///
/// # Errors
/// Returns serialization or filesystem failures.
fn write_problem_examples(out: &Path) -> Result<(), Box<dyn StdError>> {
    let examples = [
        (
            "validation",
            WyrdError::Validation {
                message: String::new(),
                details: json!({}),
            },
        ),
        (
            "notFound",
            WyrdError::NotFound {
                message: String::new(),
                details: json!({}),
            },
        ),
        (
            "conflict",
            WyrdError::Conflict {
                message: String::new(),
                details: json!({}),
            },
        ),
        (
            "unauthenticated",
            WyrdError::Unauthenticated {
                message: String::new(),
                details: json!({}),
            },
        ),
        (
            "expired",
            WyrdError::TokenExpired {
                message: String::new(),
                details: json!({}),
            },
        ),
        (
            "denied",
            WyrdError::PermissionDeniedRbac {
                message: String::new(),
                details: json!({}),
            },
        ),
        (
            "passwordInvalid",
            WyrdError::PasswordInvalid {
                message: String::new(),
                details: json!({}),
            },
        ),
        (
            "passwordAttempts",
            WyrdError::PasswordAttempts {
                message: String::new(),
                details: json!({}),
            },
        ),
        (
            "signInAttempts",
            WyrdError::SignInAttempts {
                message: String::new(),
                details: json!({}),
            },
        ),
        (
            "emailAttempts",
            WyrdError::EmailAttempts {
                message: String::new(),
                details: json!({}),
            },
        ),
        (
            "methodUnavailable",
            WyrdError::MethodUnavailable {
                message: String::new(),
                details: json!({}),
            },
        ),
        (
            "oneTimeCodeInvalid",
            WyrdError::OneTimeCodeInvalid {
                message: String::new(),
                details: json!({}),
            },
        ),
        (
            "originRefused",
            WyrdError::OriginRefused {
                message: String::new(),
                details: json!({}),
            },
        ),
        (
            "telemetryUnavailable",
            WyrdError::PlatformTelemetryUnavailable {
                message: String::new(),
                details: json!({}),
            },
        ),
        (
            "recentLogin",
            WyrdError::RecentLoginRequired {
                message: String::new(),
                details: json!({}),
            },
        ),
        (
            "analyticsNotFound",
            WyrdError::AnalyticsAssetNotFound {
                message: String::new(),
                details: json!({}),
            },
        ),
        (
            "analyticsConflict",
            WyrdError::AnalyticsRevisionConflict {
                message: String::new(),
                details: json!({}),
            },
        ),
        (
            "analyticsInvalid",
            WyrdError::AnalyticsInvalidDefinition {
                message: String::new(),
                details: json!({}),
            },
        ),
        (
            "analyticsPrivateDependency",
            WyrdError::AnalyticsPrivateDependency {
                message: String::new(),
                details: json!({}),
            },
        ),
        (
            "analyticsArchived",
            WyrdError::AnalyticsAssetArchived {
                message: String::new(),
                details: json!({}),
            },
        ),
        (
            "rumInvalid",
            WyrdError::RumInvalidRequest {
                message: String::new(),
                details: json!({}),
            },
        ),
        (
            "expirationNotSupported",
            BifrostError::ExpirationNotSupported {
                table: String::new(),
            }
            .into(),
        ),
        (
            "expirationDeploymentOwned",
            BifrostError::ExpirationDeploymentOwned {
                table: String::new(),
            }
            .into(),
        ),
        (
            "expirationHorizonInvalid",
            BifrostError::ExpirationHorizonInvalid {
                table: String::new(),
            }
            .into(),
        ),
        (
            "expirationBelowMinimum",
            BifrostError::ExpirationBelowMinimum {
                table: String::new(),
                minimum: ExpirationHorizon::days(1),
            }
            .into(),
        ),
        (
            "internal",
            WyrdError::Internal {
                message: String::new(),
                details: json!({}),
            },
        ),
        (
            "upstream",
            WyrdError::UpstreamFailure {
                message: String::new(),
                details: json!({}),
            },
        ),
    ];
    let mut catalog = Map::new();
    for (name, error) in examples {
        let mut value = error.as_problem_json();
        value["detail"] = Value::from(error.title());
        catalog.insert(name.to_owned(), value);
    }
    let output = to_string_pretty(&sort_keys(Value::Object(catalog)))? + "\n";
    fs::write(out.join("ui_problem_examples.json"), output)?;
    Ok(())
}

/// Rebuilds `value` with every object's keys in sorted order.
///
/// `serde_json::Map` iterates in insertion order whenever any crate in the
/// build graph enables `serde_json/preserve_order`, and in sorted order
/// otherwise. Sorting before writing keeps the generated catalog byte-stable
/// regardless of the build's feature union, so `codegen:check` compares
/// content rather than feature resolution.
fn sort_keys(value: Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut entries: Vec<(String, Value)> = map.into_iter().collect();
            entries.sort_by(|left, right| left.0.cmp(&right.0));
            Value::Object(
                entries
                    .into_iter()
                    .map(|(key, nested)| (key, sort_keys(nested)))
                    .collect(),
            )
        }
        Value::Array(items) => Value::Array(items.into_iter().map(sort_keys).collect()),
        scalar => scalar,
    }
}
