//! Generate the consumed outputs derived from `wyrd-spec` contracts.
//!
//! The written outputs are the UI problem examples and the TypeScript error-code
//! union, which `mise run codegen:check` keeps reproducible. The `contracts`
//! mode prints the transient wire-contract bundle that the TypeScript type
//! emitter (for both SDK and browser SPA audiences) and the docs diagram check
//! read from a pipe or temporary file.

use std::collections::BTreeSet;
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
    DashboardPreset, ExecuteAnalyticsRequest, ExecuteDashboardDefinitionRequest,
    ExecuteDashboardRequest, GrantAssetAccessRequest, ListAnalyticsAssetsQuery,
    ListAssetAccessQuery, SelectAnalyticsHomeRequest, SetMaintainerRequest,
    UpdateAnalyticsAssetRequest,
};
use wyrd_spec::auth::{
    AbsoluteUrl, AccessCounts, AccessQuery, AccessSummary, BrowserLoginRequest,
    BrowserLoginResponse, BrowserLogoutRequest, BrowserSessionQuery, BrowserSessionView,
    BrowserSessionsResponse, CallbackQuery, ConfigureMailRelayRequest,
    ConfigureSocialProviderRequest, ConnectionActivate, ConnectionInput, ConnectionTestRequest,
    ConnectionTestResponse, ContactRequest, ContactVerifyRequest, CreateGroupRequest,
    CreateRoleBindingRequest, CreateServicePrincipalRequest, CreateServicePrincipalResponse,
    CreateUserCredentialRequest, CreateUserInvitationRequest, CredentialListQuery,
    CredentialListResponse, CurrentUserProfile, DiscoveryPage, DiscoveryQuery, DiscoveryRequest,
    DiscoveryVerifyRequest, EnableSocialProviderRequest, GatewayAccess, GroupList,
    HumanConnectionView, HumanConnectionsResponse, IssuedCredential, IssuedUserInvitation,
    IssuedUserInvitations, IssuerUrl, LoginInitResponse, LoginMethodsQuery, LoginMethodsResponse,
    LoginPolicyChange, LoginPolicyView, LoginSettings, MailSettings, MailTestRequest,
    MailTestResponse, PasswordChangeRequest, PasswordLoginRequest, PasswordResetCodeRequest,
    PasswordResetRequest, PasswordSignupRequest, PermissionCatalog, PlatformBrowserSessionView,
    PlatformCallbackRequest, PlatformOverview, PlatformPasswordLoginRequest,
    PlatformPasswordReauthRequest, PlatformPrincipalListResponse, PlatformPrincipalQuery,
    PlatformSignInMethods, PrincipalChoicePage, PrincipalChoiceQuery, PrincipalKindTag,
    PrincipalPage, PrincipalQuery, ProofStatusResponse, ProvisionedTenant, PutRoleRequest,
    RegisterPlatformAdminRequest, RegisterPlatformAdminResponse, ReplaceOwnerInvitationRequest,
    ReplaceTrustedIssuerSecretRequest, ReserveTenantRequest, ReservedTenant,
    RevokePrincipalRequest, RoleBindingList, RoleBindingQuery, RoleList, RoleQuery,
    SetPlatformPasswordRequest, SetPlatformPrincipalStatusRequest, SetTenantStatusRequest,
    SignupBeginRequest, SignupCompleteRequest, SignupCompleteResponse, SignupProofResponse,
    SignupVerifyRequest, SocialProviderTestRequest, SocialProviderTestResponse, SocialProviderView,
    SocialProvidersResponse, TenantListQuery, TenantListResponse, TokenAudience, TokenRequest,
    TokenResponse, TrustedIssuerPage, TrustedIssuerQuery, UserInvitationList,
};
use wyrd_spec::card::agent::AgentSpec;
use wyrd_spec::card::artifact::{ArtifactSpec, FrameworkAdapterRef};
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
    DestinationReaction, HttpAction, HttpAuth, HttpMethod, NotifyChannel, OperatorAction,
    OperatorBudget, OperatorFailureContext, PagerDutySeverity, Reaction,
};
use wyrd_spec::card::prompt::{ParameterName, PromptRef, PromptSpec};
use wyrd_spec::card::repository::{RepositoryProvider, RepositorySpec};
use wyrd_spec::card::service::{
    LockedComponent, ServiceLock, ServiceRuntime, ServiceRuntimeKind, ServiceRuntimeMode,
    ServiceRuntimePolicy, ServiceSpec,
};
use wyrd_spec::card::trigger::{TriggerActivation, TriggerSpec};
use wyrd_spec::card::verifier::{VerificationBinding, VerifierSpec};
use wyrd_spec::destination::{
    CreateDestinationRequest, DestinationDeliveryDetail, DestinationPage, DestinationQuery,
    DestinationTestRequest, DestinationTestResult, LatestDeliveriesRequest,
    LatestDeliveriesResponse, SearchDeliveriesRequest, SearchDeliveriesResponse,
    SearchDestinationReferencesRequest, SearchDestinationReferencesResponse,
    SearchDestinationTestsRequest, SearchDestinationTestsResponse, UpdateDestinationRequest,
};
use wyrd_spec::envelope::{Card, CardKind};
use wyrd_spec::error::{WyrdError, WyrdProblem};
use wyrd_spec::experiment::{
    CompareRunsRequest, CompareRunsResponse, ExperimentSource, HardwareSample,
    MetricHistoriesRequest, MetricHistoriesResponse, MetricHistoryQuery, MetricPoint, Page,
    RunArtifact, RunArtifactsQuery, RunFile, RunFilesQuery, RunHardwareRequest, RunQuery,
    RunRecord, RunSummary, RunTable, RunTablePreview, RunTablePreviewRequest, RunTablesRequest,
};
use wyrd_spec::gateway::{
    GatewayAccountingEntryV1, GatewayAttemptSpanFieldsV1, GatewayCallPayloadV1,
    GatewayCapturePolicy, GatewayCapturePolicyWrite, GatewayControlsView, GatewayDeploymentsView,
    GatewayFallbackOverride, GatewayFallbackPolicy, GatewayGovernancePatch,
    GatewayGovernancePolicy, GatewayModelPricing, GatewayOverviewView, GatewayPriceRetired,
    GatewayPriceRetirement, GatewayPriceVersionWrite, GatewayPricingView, GatewayStatusView,
    GatewayUsageModelsRequest, GatewayUsageModelsResponse, GatewayUsageSummaryRequest,
    GatewayUsageSummaryResponse, GatewayViewQuery, ProviderCredentialInventory,
    ProviderCredentialView, ProviderCredentialWrite, ProviderDeployment,
};
use wyrd_spec::github_connection::{
    GithubConnectResponse, GithubConnectionView, GithubPullRequestReviewRequest,
    GithubPullRequestReviewResponse,
};
use wyrd_spec::ids::{TENANT_SLUG_MAX_LEN, TENANT_SLUG_MIN_LEN, TENANT_SLUG_PATTERN};
use wyrd_spec::observe::{
    HomeServiceSummary, HomeServiceTrend, HomeServicesRequest, HomeServicesResponse,
    ObserveAttributeKey, ObserveAttributeKeysRequest, ObserveAttributeKeysResponse,
    ObserveFacetSection, ObserveFacetValue, ObserveFacetValuesRequest, ObserveFacetValuesResponse,
    ObserveFilter, ObserveLogDetailRequest, ObserveLogDetailResponse, ObserveLogRow,
    ObserveLogTimelineBucket, ObserveLogsSearchRequest, ObserveLogsSearchResponse,
    ObserveLogsTimelineRequest, ObserveLogsTimelineResponse, ObserveMetricAggregation,
    ObserveMetricGroupKeysRequest, ObserveMetricGroupKeysResponse, ObserveMetricIdentity,
    ObserveMetricNameEntry, ObserveMetricNamesRequest, ObserveMetricNamesResponse,
    ObserveMetricPointRow, ObserveMetricPointsRequest, ObserveMetricPointsResponse,
    ObserveMetricSeries, ObserveMetricSeriesPoint, ObserveMetricSeriesRequest,
    ObserveMetricSeriesResponse, ObserveOverviewCountBucket, ObserveOverviewErrorRateBucket,
    ObserveOverviewLatencyBucket, ObserveOverviewSectionKind, ObserveOverviewSectionRequest,
    ObserveOverviewSectionResponse, ObserveOverviewSelectorsRequest,
    ObserveOverviewSelectorsResponse, ObserveSignalKind, ObserveSortDirection, ObserveSpanRow,
    ObserveSpansSearchRequest, ObserveSpansSearchResponse, ObserveTraceRow, ObserveTraceSortField,
    ObserveTraceSummaryBucket, ObserveTracesSearchRequest, ObserveTracesSearchResponse,
    ObserveTracesSummaryRequest, ObserveTracesSummaryResponse, TraceSpanDetailResponse,
    TraceSpanSummary, TraceSpansPageRequest, TraceSpansPageResponse,
};
use wyrd_spec::operator_connection::{
    CreateOperatorConnectionRequest, OperatorConnectionPage, OperatorConnectionQuery,
    OperatorConnectionView, UpdateOperatorConnectionRequest,
};
use wyrd_spec::platform_telemetry::{
    MetricsQueryRequest, MetricsQueryResponse, ServerTraceDetail, TelemetryStatus,
    TraceSearchRequest, TraceSearchResponse,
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
use wyrd_spec::short_link::{
    CreateShortLinkRequest, CreateShortLinkResponse, DashboardShortLinkState, ExecutionDetailTab,
    ExecutionPublicationLinkSelection, ExecutionShortLinkState, HomeShortLinkState,
    ObserveShortLinkState, QueryShortLinkState, ResolvedShortLink, ShortLinkRouteKind,
    ShortLinkTarget, TraceLogScope, TraceOriginState, TraceOriginTab, TraceShortLinkState,
    TraceViewKind, VerifyShortLinkState,
};
use wyrd_spec::storage::{
    AbortResponse, DownloadInitRequest, DownloadInitResponse, DownloadPlan,
    LocalBlobUploadResponse, PartUrlResponse, StoredObjectPage, StoredObjectQuery,
    UploadCompleteRequest, UploadCompleteResponse, UploadInitRequest, UploadInitResponse,
    UploadPlan, VerificationGuarantee, WireProtocol,
};
use wyrd_spec::subscription::{
    BillingPortalResponse, ChangeSubscriptionRequest, ChangeSubscriptionResponse,
    SubscriptionStatus,
};
use wyrd_spec::tenant_policy::{
    OperatorResourcesView, PutTenantResourcesRequest, TenantPolicyDocument, TenantPolicyRevision,
    TenantResourcesRevision, UsagePricingDocument, UsagePricingRevision,
};
use wyrd_spec::usage::{UsageQuery, UsageReport, UsageSummary};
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
use wyrd_spec::vala::expiration::{
    ExpirationHorizon, PutTableExpirationRequest, TableExpirationList, TableExpirationListQuery,
    TenantDefaultRetention,
};
use wyrd_spec::vala::query_profile::{
    GetQueryProfileRequest, QueryExecutionProfile, QueryProfileHistoryEntry,
};
use wyrd_spec::vala::trace::SpanRecord;
use wyrd_spec::verification::execution::{
    ApprovalDecision, ApprovalReceipt, CancelExecutionResponse, DecideApprovalRequest,
    EnqueueVerificationResponse, EvidencePlanRequest, EvidencePlanResponse, ExecutionPageQuery,
    InvocationPage, Publication, PublicationPage, PublicationSelector, PublishEvidenceResponse,
    VerificationDetails, VerificationExecutionState, VerificationRequest, VerificationResult,
};
use wyrd_spec::verification::feedback::{
    FindingAssessment, FindingFeedback, FindingFeedbackPage, FindingFeedbackQuery, FindingTarget,
    SaveFindingFeedbackRequest,
};
use wyrd_spec::verification::report::{CodeReviewReport, ReviewInspection};
use wyrd_spec::verification::review::{
    PullRequestReview, PullRequestReviewMember, PullRequestReviewMembersRequest,
    PullRequestReviewMembersResponse, ReviewAdmission, ReviewExecution, ReviewScope,
    ReviewedPullRequest, SearchPullRequestReviewsRequest, SearchPullRequestReviewsResponse,
};
use wyrd_spec::verification::search::{
    ExecutionDriftHistoryResponse, ExecutionDriftPoint, ExecutionDriftQuery,
    ExecutionGroupMemberItem, ExecutionGroupMemberPage, ExecutionGroupMembersQuery,
    ExecutionInputSlotResponse, ExecutionInspectionQuery, ExecutionPublicationTextResponse,
    ExecutionReviewAssociationResponse, VerifyBucketPoint, VerifyExecutionRow, VerifyFacetBucket,
    VerifyFacetField, VerifyFacetResult, VerifyFilter, VerifyGroupBy, VerifyRankedVerifier,
    VerifySearchRequest, VerifySearchResponse, VerifySeriesKind, VerifySortDirection,
    VerifySortField, VerifySummaryRequest, VerifySummaryResponse, VerifyValuesRequest,
    VerifyValuesResponse, VerifyVerdictCount,
};
use wyrd_spec::verification::{ExecutionPlan, VerificationBindingStatus};
use wyrd_spec::workspace_deletion::{RequestWorkspaceDeletion, WorkspaceDeletionStatus};

/// Target audience that consumes a registered contract root.
#[derive(Clone, Copy)]
enum Audience {
    /// Emitted only in the TypeScript SDK (`card-types.ts`).
    Sdk,
    /// Emitted only in the browser SPA (`spa/generated/contracts.ts`).
    Spa,
    /// Emitted in both SDK and browser SPA outputs.
    Both,
    /// Registered in the transient schema bundle only (Card specialization or docs `$defs`).
    SchemaOnly,
}

impl Audience {
    /// Wire string written to `root_meta` in the transient contract bundle.
    const fn as_str(self) -> &'static str {
        match self {
            Self::Sdk => "sdk",
            Self::Spa => "spa",
            Self::Both => "both",
            Self::SchemaOnly => "schema_only",
        }
    }
}

/// Wire direction of a registered contract root.
#[derive(Clone, Copy)]
enum Direction {
    /// Sent by a client as a request body or query parameters (keeps input optionality).
    Input,
    /// Returned by the server (defaulted serialized fields become required).
    Output,
    /// Sent by a client while sharing nested definitions with server responses (`<Name>Input`).
    SplitInput,
}

impl Direction {
    /// Wire string written to `root_meta` in the transient contract bundle.
    const fn as_str(self) -> &'static str {
        match self {
            Self::Input => "input",
            Self::Output => "output",
            Self::SplitInput => "split_input",
        }
    }
}

/// Card kinds whose envelopes receive typed `spec` unions in generated TypeScript.
const TYPED_CARD_KINDS: &[&str] = &[
    "Data",
    "Model",
    "Artifact",
    "Experiment",
    "Prompt",
    "Agent",
    "Mcp",
    "Service",
    "Verifier",
    "Repository",
];

/// Writes the consumed generated outputs, or prints the transient contract bundle.
///
/// Run from the repository root. Without arguments it rewrites the UI problem
/// examples and the TypeScript error-code union when their bytes change. With
/// `contracts` it writes nothing and prints [`contracts`] to stdout for the
/// TypeScript type emitter and the docs diagram check, so no schema tree is
/// committed.
///
/// # Errors
/// Returns serialization or filesystem failures from any output, or an
/// unknown argument.
fn main() -> Result<(), Box<dyn StdError>> {
    match std::env::args().nth(1).as_deref() {
        None => {
            write_problem_examples(Path::new("crates/wyrd-spec/schemas"))?;
            write_ts_error_codes(Path::new("sdks/wyrd-sdk-ts/wyrd/src/error-codes.ts"))
        }
        Some("contracts") => {
            println!("{}", to_string_pretty(&contracts())?);
            Ok(())
        }
        Some("sample-fixtures") => {
            println!("{}", to_string_pretty(&sample_fixtures())?);
            Ok(())
        }
        Some(other) => Err(format!(
            "unknown argument {other:?}; expected `contracts` or `sample-fixtures`"
        )
        .into()),
    }
}

/// One page of recorded Runs.
type RunSummaryPage = Page<RunSummary>;
/// One page of a metric history.
type MetricPointPage = Page<MetricPoint>;
/// One page of a Run's current files.
type RunFilePage = Page<RunFile>;
/// One page of a Run's current tables.
type RunTablePage = Page<RunTable>;
/// One page of a Run's hardware samples.
type HardwareSamplePage = Page<HardwareSample>;

/// Registers each listed `(type, audience, direction)` tuple as a named root of
/// one shared schema generator, returning both the root schema map and the
/// root metadata map.
///
/// # Panics
/// Panics if a derived schema fails to serialize or if a root name is
/// registered twice.
macro_rules! roots {
    ($generator:ident, $(($ty:ty, $audience:ident, $direction:ident)),+ $(,)?) => {{
        let mut schemas = Map::new();
        let mut meta = Map::new();
        $(
            let name = stringify!($ty).to_owned();
            let schema = serde_json::to_value($generator.subschema_for::<$ty>())
                .expect("a derived schema serializes");
            assert!(
                schemas.insert(name.clone(), schema).is_none(),
                "duplicate contract root registration: {name}"
            );
            meta.insert(
                name,
                json!({
                    "audience": Audience::$audience.as_str(),
                    "direction": Direction::$direction.as_str(),
                }),
            );
        )+
        (schemas, meta)
    }};
}

/// Builds one JSON document holding every SDK-facing and browser-facing wire contract.
///
/// All roots share a single JSON Schema 2020-12 generator, so each Rust type
/// appears once under `$defs` by its schema name. `roots` maps each root's
/// Rust type name (or its import alias) to its schema, `root_meta` carries the
/// audience and wire direction for each root, `typed_card_kinds` lists the
/// typed Card kinds once, and `error_codes`, `problem_examples`, and
/// `tenant_slug` carry the browser-safe constants derived from Rust. Consumers
/// resolve `#/$defs/<name>` within this one document. The bundle is transient:
/// it is printed, never committed.
///
/// # Panics
/// Panics if a derived schema fails to serialize, which a `JsonSchema` derive
/// cannot produce.
fn contracts() -> Value {
    let mut generator = SchemaGenerator::default();
    let (roots, root_meta) = roots!(
        generator,
        // Card envelopes and specs.
        (Card, Both, Output),
        (CardKind, SchemaOnly, Output),
        (CardRef, SchemaOnly, Output),
        (RunKind, SchemaOnly, Output),
        (RunRef, SchemaOnly, Output),
        (ServiceLock, SchemaOnly, Output),
        (LockedComponent, SchemaOnly, Output),
        (FieldSpec, SchemaOnly, Output),
        (DataSchema, SchemaOnly, Output),
        (SplitStrategy, SchemaOnly, Output),
        (DataSplit, SchemaOnly, Output),
        (DataInterface, SchemaOnly, Output),
        (SqlLogic, SchemaOnly, Output),
        (DataStats, SchemaOnly, Output),
        (DataSpec, SchemaOnly, Output),
        (ModelSpec, SchemaOnly, Output),
        (ModelInterface, SchemaOnly, Output),
        (TaskType, SchemaOnly, Output),
        (ModelSignature, SchemaOnly, Output),
        (SampleInput, SchemaOnly, Output),
        (SampleInputKind, SchemaOnly, Output),
        (TorchSaveFormat, SchemaOnly, Output),
        (TfSaveFormat, SchemaOnly, Output),
        (HuggingFaceTask, SchemaOnly, Output),
        (ExperimentSpec, SchemaOnly, Output),
        (PromptSpec, SchemaOnly, Output),
        (PromptRef, SchemaOnly, Output),
        (ParameterName, SchemaOnly, Output),
        (AgentSpec, SchemaOnly, Output),
        (DriftSpec, SchemaOnly, Output),
        (TriggerSpec, SchemaOnly, Output),
        (TriggerActivation, SchemaOnly, Output),
        (RepositorySpec, SchemaOnly, Output),
        (RepositoryProvider, SchemaOnly, Output),
        (VerifierSpec, SchemaOnly, Output),
        (VerificationBinding, SchemaOnly, Output),
        (Reaction, SchemaOnly, Output),
        (DestinationReaction, SchemaOnly, Output),
        (HttpAction, SchemaOnly, Output),
        (OperatorAction, SchemaOnly, Output),
        (NotifyChannel, SchemaOnly, Output),
        (HttpMethod, SchemaOnly, Output),
        (HttpAuth, SchemaOnly, Output),
        (OperatorBudget, SchemaOnly, Output),
        (PagerDutySeverity, SchemaOnly, Output),
        (OperatorFailureContext, SchemaOnly, Output),
        (ServiceSpec, SchemaOnly, Output),
        (ServiceRuntime, SchemaOnly, Output),
        (ServiceRuntimeKind, SchemaOnly, Output),
        (ServiceRuntimeMode, SchemaOnly, Output),
        (ServiceRuntimePolicy, SchemaOnly, Output),
        (McpSpec, SchemaOnly, Output),
        (ArtifactSpec, SchemaOnly, Output),
        (FrameworkAdapterRef, SchemaOnly, Output),
        // Storage.
        (UploadInitRequest, SchemaOnly, Output),
        (UploadInitResponse, SchemaOnly, Output),
        (UploadPlan, SchemaOnly, Output),
        (UploadCompleteRequest, SchemaOnly, Output),
        (UploadCompleteResponse, SchemaOnly, Output),
        (PartUrlResponse, SchemaOnly, Output),
        (AbortResponse, SchemaOnly, Output),
        (LocalBlobUploadResponse, SchemaOnly, Output),
        (DownloadInitRequest, SchemaOnly, Output),
        (DownloadInitResponse, Both, Output),
        (DownloadPlan, SchemaOnly, Output),
        (WireProtocol, SchemaOnly, Output),
        (VerificationGuarantee, SchemaOnly, Output),
        // Registry.
        (CardSubmission, SchemaOnly, Output),
        (ArtifactManifestEntry, SchemaOnly, Output),
        (CardDeclarationOutcome, Sdk, Output),
        (CardUploadPlan, SchemaOnly, Output),
        (CardUploadEntry, SchemaOnly, Output),
        (DeclareCardRequest, SchemaOnly, Output),
        (DeclareCardResponse, SchemaOnly, Output),
        (DeclarationReceipt, Sdk, Output),
        (DeclarationReplaySeed, SchemaOnly, Output),
        (DeclarationOperationId, SchemaOnly, Output),
        (RelativeArtifactPath, SchemaOnly, Output),
        (CardLifecycleStatus, SchemaOnly, Output),
        (DeclarationOutcomeKind, SchemaOnly, Output),
        (GetCardResponse, Spa, Output),
        (DeleteCardResponse, SchemaOnly, Output),
        (CardSummary, Both, Output),
        (ListCardsRequest, Both, Input),
        (ListCardsResponse, Both, Output),
        (CardInventoryResponse, Both, Output),
        (CardLookupRequest, Both, Input),
        (CardLookupResponse, Both, Output),
        (RelatedCardsRequest, Both, Input),
        (RelatedCardsResponse, Both, Output),
        (ListRepositoriesRequest, Both, Input),
        (ListRepositoriesResponse, Both, Output),
        (ListVersionsResponse, SchemaOnly, Output),
        (CardLocator, SchemaOnly, Output),
        (ArtifactInventoryResponse, Both, Output),
        (StoredArtifactEntry, SchemaOnly, Output),
        // Authentication, browser sessions, and principals.
        (TokenRequest, SchemaOnly, Output),
        (TokenResponse, SchemaOnly, Output),
        (AbsoluteUrl, SchemaOnly, Output),
        (IssuerUrl, SchemaOnly, Output),
        (LoginInitResponse, Spa, Output),
        (CallbackQuery, SchemaOnly, Output),
        (PrincipalKindTag, SchemaOnly, Output),
        (RevokePrincipalRequest, Both, Input),
        (TokenAudience, Sdk, Output),
        (CreateServicePrincipalRequest, Both, Input),
        (CreateServicePrincipalResponse, Both, Output),
        (CreateUserCredentialRequest, Spa, Input),
        (IssuedCredential, Both, Output),
        (CredentialListResponse, Both, Output),
        (CredentialListQuery, Both, Input),
        (CurrentUserProfile, Both, Output),
        (LoginMethodsQuery, Spa, Input),
        (LoginMethodsResponse, Spa, Output),
        (BrowserLoginRequest, Spa, Input),
        (BrowserLoginResponse, Spa, Output),
        (SignupBeginRequest, Spa, Input),
        (SignupVerifyRequest, Spa, Input),
        (SignupCompleteRequest, Spa, Input),
        (ProofStatusResponse, Spa, Output),
        (SignupProofResponse, Spa, Output),
        (SignupCompleteResponse, Spa, Output),
        (DiscoveryRequest, Spa, Input),
        (DiscoveryVerifyRequest, Spa, Input),
        (DiscoveryQuery, Spa, Input),
        (DiscoveryPage, Spa, Output),
        (ContactRequest, Spa, Input),
        (ContactVerifyRequest, Spa, Input),
        (PasswordSignupRequest, Spa, Input),
        (PasswordLoginRequest, Spa, Input),
        (PasswordChangeRequest, Spa, Input),
        (PasswordResetCodeRequest, Spa, Input),
        (PasswordResetRequest, Spa, Input),
        (BrowserSessionQuery, Spa, Input),
        (BrowserLogoutRequest, Spa, Input),
        (BrowserSessionView, Spa, Output),
        (BrowserSessionsResponse, Spa, Output),
        (PermissionCatalog, Spa, Output),
        // Platform console.
        (ConfigureMailRelayRequest, Spa, Input),
        (ConfigureSocialProviderRequest, Spa, Input),
        (EnableSocialProviderRequest, Spa, Input),
        (LoginSettings, Spa, SplitInput),
        (MailSettings, Spa, Output),
        (MailTestRequest, Spa, Input),
        (MailTestResponse, Spa, Output),
        (PlatformBrowserSessionView, Spa, Output),
        (PlatformCallbackRequest, Spa, Input),
        (PlatformOverview, Spa, Output),
        (PlatformPasswordLoginRequest, Spa, Input),
        (PlatformPasswordReauthRequest, Spa, Input),
        (PlatformPrincipalListResponse, Spa, Output),
        (PlatformPrincipalQuery, Spa, Input),
        (PlatformSignInMethods, Spa, Output),
        (ProvisionedTenant, Spa, Output),
        (RegisterPlatformAdminRequest, Spa, Input),
        (RegisterPlatformAdminResponse, Spa, Output),
        (ReplaceOwnerInvitationRequest, Spa, Input),
        (ReserveTenantRequest, Spa, Input),
        (ReservedTenant, Spa, Output),
        (SetPlatformPasswordRequest, Spa, Input),
        (SetPlatformPrincipalStatusRequest, Spa, Input),
        (SetTenantStatusRequest, Spa, Input),
        (SocialProvidersResponse, Spa, Output),
        (SocialProviderTestRequest, Spa, Input),
        (SocialProviderTestResponse, Spa, Output),
        (SocialProviderView, Spa, Output),
        (TenantListQuery, Spa, Input),
        (TenantListResponse, Spa, Output),
        (TelemetryStatus, Spa, Output),
        (MetricsQueryRequest, Spa, Input),
        (MetricsQueryResponse, Spa, Output),
        (TraceSearchRequest, Spa, Input),
        (TraceSearchResponse, Spa, Output),
        (ServerTraceDetail, Spa, Output),
        (WyrdProblem, Spa, Output),
        // Scoped access administration.
        (AccessSummary, Both, Output),
        (AccessQuery, Both, Input),
        (AccessCounts, Both, Output),
        (CreateRoleBindingRequest, Both, Output),
        (RoleBindingList, Sdk, Output),
        (RoleBindingQuery, Sdk, Output),
        (RoleList, Both, Output),
        (RoleQuery, Both, Input),
        (PutRoleRequest, Both, Output),
        (GroupList, Sdk, Output),
        (CreateGroupRequest, Sdk, Output),
        (PrincipalPage, Both, Output),
        (PrincipalQuery, Both, Input),
        (CreateUserInvitationRequest, Spa, Input),
        (IssuedUserInvitation, Spa, Output),
        (IssuedUserInvitations, Spa, Output),
        (UserInvitationList, Spa, Output),
        (PrincipalChoicePage, Both, Output),
        (PrincipalChoiceQuery, Both, Output),
        // Company sign-in, trusted issuers, and data expiration settings.
        (HumanConnectionsResponse, Spa, Output),
        (HumanConnectionView, Spa, Output),
        (ConnectionInput, Spa, Input),
        (ConnectionTestRequest, Spa, Input),
        (ConnectionTestResponse, Spa, Output),
        (ConnectionActivate, Spa, Input),
        (LoginPolicyView, Spa, Output),
        (LoginPolicyChange, Spa, Input),
        (TrustedIssuerQuery, Spa, Input),
        (TrustedIssuerPage, Spa, Output),
        (ReplaceTrustedIssuerSecretRequest, Spa, Input),
        (TableExpirationListQuery, Spa, Input),
        (TableExpirationList, Spa, Output),
        (PutTableExpirationRequest, Spa, Input),
        (TenantDefaultRetention, Spa, Output),
        // Security and Gateway.
        (SecretRef, SchemaOnly, Output),
        (TlsConfig, SchemaOnly, Output),
        (GatewayAccess, SchemaOnly, Output),
        (ProviderCredentialWrite, Spa, Input),
        (ProviderCredentialView, Both, Output),
        (ProviderDeployment, Sdk, Input),
        (GatewayFallbackPolicy, Both, Input),
        (GatewayFallbackOverride, SchemaOnly, Output),
        (GatewayGovernancePolicy, Sdk, Input),
        (GatewayCapturePolicyWrite, Both, Input),
        (GatewayCapturePolicy, Sdk, Output),
        (GatewayAccountingEntryV1, SchemaOnly, Output),
        (GatewayCallPayloadV1, SchemaOnly, Output),
        (GatewayAttemptSpanFieldsV1, SchemaOnly, Output),
        (GatewayStatusView, Sdk, Output),
        (GatewayViewQuery, Both, Output),
        (GatewayOverviewView, Both, Output),
        (GatewayDeploymentsView, Both, Output),
        (GatewayControlsView, Both, Output),
        (GatewayPricingView, Both, Output),
        (ProviderCredentialInventory, Both, Output),
        (GatewayGovernancePatch, Both, Output),
        (GatewayPriceVersionWrite, Both, Output),
        (GatewayModelPricing, Both, Output),
        (GatewayPriceRetirement, Both, Output),
        (GatewayPriceRetired, Both, Output),
        (GatewayUsageSummaryRequest, Spa, Input),
        (GatewayUsageSummaryResponse, Spa, Output),
        (GatewayUsageModelsRequest, Spa, Input),
        (GatewayUsageModelsResponse, Spa, Output),
        // Bifrost.
        (BifrostTableEntry, Both, Output),
        (BifrostTableDescription, Both, Output),
        (TableStatus, SchemaOnly, Output),
        (DataTypeSpec, SchemaOnly, Output),
        (BifrostFieldSpec, SchemaOnly, Output),
        (TimeUnit, SchemaOnly, Output),
        (TimeGranularityWire, SchemaOnly, Output),
        (SortDirectionWire, SchemaOnly, Output),
        (NullOrderWire, SchemaOnly, Output),
        (SortKeyWire, SchemaOnly, Output),
        (PhysicalLayoutWire, SchemaOnly, Output),
        (RegisterTableRequest, SchemaOnly, Output),
        (RegisterOutcome, SchemaOnly, Output),
        (RegisterTableResponse, SchemaOnly, Output),
        (AlterTableRequest, Sdk, SplitInput),
        (BifrostQueryRequest, Both, Input),
        (RunningQueryLifecycleState, SchemaOnly, Output),
        (RunningQueryProgress, SchemaOnly, Output),
        (RunningQuerySummary, Sdk, Output),
        (ListRunningQueriesResponse, SchemaOnly, Output),
        (GetRunningQueryRequest, SchemaOnly, Output),
        (CancelRunningQueryRequest, SchemaOnly, Output),
        (CancelRunningQueryResponse, Sdk, Output),
        (ListTablesQuery, Sdk, Output),
        (ValidatePredicateRequest, SchemaOnly, Output),
        (ValidatePredicateResponse, SchemaOnly, Output),
        (QueryTerminalFrame, Sdk, Output),
        (QueryExecutionProfile, SchemaOnly, Output),
        (GetQueryProfileRequest, SchemaOnly, Output),
        (QueryProfileHistoryEntry, Sdk, Output),
        (AuditEvent, SchemaOnly, Output),
        (AuthMethod, SchemaOnly, Output),
        (AuditOutcome, SchemaOnly, Output),
        // Verification, delivery, and feedback.
        (VerificationRequest, SchemaOnly, Output),
        (EvidencePlanRequest, SchemaOnly, Output),
        (EvidencePlanResponse, SchemaOnly, Output),
        (EnqueueVerificationResponse, SchemaOnly, Output),
        (VerificationBindingStatus, SchemaOnly, Output),
        (VerificationResult, Sdk, Output),
        (VerificationExecutionState, Both, Output),
        (PublishEvidenceResponse, Sdk, Output),
        (ApprovalDecision, Both, Output),
        (DecideApprovalRequest, Spa, Input),
        (ApprovalReceipt, Both, Output),
        (InvocationPage, Both, Output),
        (PublicationPage, Both, Output),
        (Publication, Both, Output),
        (CancelExecutionResponse, Both, Output),
        (ExecutionPageQuery, Both, Input),
        (PublicationSelector, Both, Input),
        (ExecutionPlan, Both, Output),
        (VerificationDetails, Both, Output),
        (ReviewInspection, Both, Output),
        (CodeReviewReport, Both, Output),
        (FindingTarget, Both, Output),
        (FindingAssessment, Both, Output),
        (SaveFindingFeedbackRequest, Both, Input),
        (FindingFeedback, Both, Output),
        (FindingFeedbackQuery, Both, Input),
        (FindingFeedbackPage, Both, Output),
        // Verify search, summary, facets, and progressive execution sub-reads (SPA).
        (VerifySortDirection, Spa, Output),
        (VerifySortField, Spa, Output),
        (VerifyGroupBy, Spa, Output),
        (VerifyFacetField, Spa, Output),
        (VerifySeriesKind, Spa, Output),
        (VerifyFilter, Spa, Input),
        (VerifySearchRequest, Spa, Input),
        (VerifyExecutionRow, Spa, Output),
        (VerifySearchResponse, Spa, Output),
        (VerifySummaryRequest, Spa, Input),
        (VerifyBucketPoint, Spa, Output),
        (VerifyVerdictCount, Spa, Output),
        (VerifyRankedVerifier, Spa, Output),
        (VerifySummaryResponse, Spa, Output),
        (VerifyValuesRequest, Spa, Input),
        (VerifyFacetBucket, Spa, Output),
        (VerifyFacetResult, Spa, Output),
        (VerifyValuesResponse, Spa, Output),
        (ExecutionInspectionQuery, Spa, Input),
        (ExecutionInputSlotResponse, Spa, Output),
        (ExecutionGroupMemberItem, Spa, Output),
        (ExecutionGroupMembersQuery, Spa, Input),
        (ExecutionGroupMemberPage, Spa, Output),
        (ExecutionDriftQuery, Spa, Input),
        (ExecutionDriftPoint, Spa, Output),
        (ExecutionDriftHistoryResponse, Spa, Output),
        (ExecutionReviewAssociationResponse, Spa, Output),
        (ExecutionPublicationTextResponse, Spa, Output),
        // Retained pull request reviews (SPA).
        (ReviewedPullRequest, Spa, Output),
        (ReviewScope, Spa, Input),
        (SearchPullRequestReviewsRequest, Spa, Input),
        (PullRequestReview, Spa, Output),
        (SearchPullRequestReviewsResponse, Spa, Output),
        (PullRequestReviewMembersRequest, Spa, Input),
        (ReviewAdmission, Spa, Output),
        (ReviewExecution, Spa, Output),
        (PullRequestReviewMember, Spa, Output),
        (PullRequestReviewMembersResponse, Spa, Output),
        (CreateOperatorConnectionRequest, Sdk, Input),
        (UpdateOperatorConnectionRequest, Both, Input),
        (OperatorConnectionView, Both, Output),
        (OperatorConnectionQuery, Spa, Input),
        (OperatorConnectionPage, Spa, Output),
        (CreateDestinationRequest, Spa, Input),
        (UpdateDestinationRequest, Spa, Input),
        (DestinationQuery, Spa, Input),
        (DestinationPage, Spa, Output),
        (DestinationTestRequest, Spa, Input),
        (DestinationTestResult, Spa, Output),
        (LatestDeliveriesRequest, Spa, Input),
        (LatestDeliveriesResponse, Spa, Output),
        (SearchDeliveriesRequest, Spa, Input),
        (SearchDeliveriesResponse, Spa, Output),
        (DestinationDeliveryDetail, Spa, Output),
        (SearchDestinationReferencesRequest, Spa, Input),
        (SearchDestinationReferencesResponse, Spa, Output),
        (SearchDestinationTestsRequest, Spa, Input),
        (SearchDestinationTestsResponse, Spa, Output),
        (GithubConnectResponse, Both, Output),
        (GithubConnectionView, Both, Output),
        (GithubPullRequestReviewRequest, Sdk, Output),
        (GithubPullRequestReviewResponse, Sdk, Output),
        // Usage and tenant policy.
        (UsageQuery, Both, Input),
        (UsageReport, Both, Output),
        (UsageSummary, Spa, Output),
        (StoredObjectQuery, Spa, Input),
        (StoredObjectPage, Spa, Output),
        (TenantPolicyDocument, Sdk, SplitInput),
        (TenantPolicyRevision, Sdk, Output),
        (OperatorResourcesView, Spa, Output),
        (ChangeSubscriptionRequest, Spa, Input),
        (BillingPortalResponse, Spa, Output),
        (ChangeSubscriptionResponse, Spa, Output),
        (SubscriptionStatus, Spa, Output),
        (RequestWorkspaceDeletion, Spa, Input),
        (WorkspaceDeletionStatus, Spa, Output),
        (PutTenantResourcesRequest, Both, SplitInput),
        (TenantResourcesRevision, Sdk, Output),
        (UsagePricingDocument, Sdk, SplitInput),
        (UsagePricingRevision, Sdk, Output),
        // Traces and experiments.
        (SpanRecord, Sdk, Output),
        (ExperimentSource, Sdk, Output),
        (RunSummary, Both, Output),
        (RunRecord, Both, Output),
        (RunArtifact, Both, Output),
        (MetricPoint, Both, Output),
        (RunQuery, Both, Input),
        (MetricHistoryQuery, Both, Input),
        (RunArtifactsQuery, Sdk, Input),
        (RunFile, Both, Output),
        (RunFilesQuery, Both, Input),
        (CompareRunsRequest, Spa, Input),
        (CompareRunsResponse, Spa, Output),
        (MetricHistoriesRequest, Spa, Input),
        (MetricHistoriesResponse, Spa, Output),
        (RunHardwareRequest, Spa, Input),
        (HardwareSample, Spa, Output),
        (RunTablesRequest, Spa, Input),
        (RunTable, Spa, Output),
        (RunTablePreviewRequest, Spa, Input),
        (RunTablePreview, Spa, Output),
        (RunSummaryPage, Spa, Output),
        (MetricPointPage, Spa, Output),
        (RunFilePage, Spa, Output),
        (RunTablePage, Spa, Output),
        (HardwareSamplePage, Spa, Output),
        (CardFilePreviewRequest, Both, Input),
        (CardFilePreview, Both, Output),
        // Browser RUM.
        (RumApplicationWrite, Both, Output),
        (RumApplication, Both, Output),
        (RumApplicationList, Both, Output),
        (RumApplicationPage, Both, Output),
        (RumExplorer, Both, Output),
        (RumExplorerQuery, Both, Output),
        (RumBatch, Sdk, Output),
        (RumBatchReceipt, Sdk, Output),
        (RumSourceArtifactIdentity, Sdk, Output),
        (RumSourceArtifact, Sdk, Output),
        (RumSourceArtifactList, Sdk, Output),
        (RumRange, Both, Output),
        (RumPageQuery, Both, Output),
        (RumSessionList, Both, Output),
        (RumSessionTimeline, Both, Output),
        (RumErrorGroupList, Both, Output),
        (RumErrorOccurrenceList, Both, Output),
        (RumErrorDetail, Both, Output),
        (RumPerformance, Both, Output),
        // Saved analytics.
        (AnalyticsAsset, Both, Output),
        (AnalyticsAssetList, Both, Output),
        (AnalyticsAssetQuery, Both, Output),
        (AnalyticsAssetSummary, Both, Output),
        (AnalyticsExecution, Both, Output),
        (AnalyticsHome, Both, Output),
        (AssetAccessList, Both, Output),
        (AssetPageQuery, Both, SplitInput),
        (AssetReferenceList, Both, Output),
        (AssetRevisionList, Both, Output),
        (CopyAnalyticsAssetRequest, Both, SplitInput),
        (CreateAnalyticsAssetRequest, Both, SplitInput),
        (DashboardExecution, Both, Output),
        (DashboardPreset, Both, Output),
        (ExecuteAnalyticsRequest, Both, SplitInput),
        (ExecuteDashboardDefinitionRequest, Both, SplitInput),
        (ExecuteDashboardRequest, Both, SplitInput),
        (GrantAssetAccessRequest, Both, SplitInput),
        (ListAnalyticsAssetsQuery, Both, SplitInput),
        (ListAssetAccessQuery, Both, SplitInput),
        (SelectAnalyticsHomeRequest, Both, Output),
        (SetMaintainerRequest, Both, SplitInput),
        (UpdateAnalyticsAssetRequest, Both, SplitInput),
        // Observe, Trace detail, Home Services, and Short Links (SPA).
        (ObserveSortDirection, Spa, Output),
        (ObserveTraceSortField, Spa, Output),
        (ObserveSignalKind, Spa, Output),
        (ObserveFilter, Spa, Input),
        (ObserveOverviewSectionKind, Spa, Output),
        (ObserveOverviewSectionRequest, Spa, Input),
        (ObserveOverviewCountBucket, Spa, Output),
        (ObserveOverviewErrorRateBucket, Spa, Output),
        (ObserveOverviewLatencyBucket, Spa, Output),
        (ObserveOverviewSectionResponse, Spa, Output),
        (ObserveOverviewSelectorsRequest, Spa, Input),
        (ObserveOverviewSelectorsResponse, Spa, Output),
        (ObserveLogsSearchRequest, Spa, Input),
        (ObserveLogRow, Spa, Output),
        (ObserveLogsSearchResponse, Spa, Output),
        (ObserveLogsTimelineRequest, Spa, Input),
        (ObserveLogTimelineBucket, Spa, Output),
        (ObserveLogsTimelineResponse, Spa, Output),
        (ObserveLogDetailRequest, Spa, Input),
        (ObserveLogDetailResponse, Spa, Output),
        (ObserveTracesSearchRequest, Spa, Input),
        (ObserveTraceRow, Spa, Output),
        (ObserveTracesSearchResponse, Spa, Output),
        (ObserveSpansSearchRequest, Spa, Input),
        (ObserveSpanRow, Spa, Output),
        (ObserveSpansSearchResponse, Spa, Output),
        (ObserveTracesSummaryRequest, Spa, Input),
        (ObserveTraceSummaryBucket, Spa, Output),
        (ObserveTracesSummaryResponse, Spa, Output),
        (ObserveFacetValuesRequest, Spa, Input),
        (ObserveFacetValue, Spa, Output),
        (ObserveFacetSection, Spa, Output),
        (ObserveFacetValuesResponse, Spa, Output),
        (ObserveAttributeKeysRequest, Spa, Input),
        (ObserveAttributeKey, Spa, Output),
        (ObserveAttributeKeysResponse, Spa, Output),
        (ObserveMetricIdentity, Spa, Input),
        (ObserveMetricAggregation, Spa, Output),
        (ObserveMetricNamesRequest, Spa, Input),
        (ObserveMetricNameEntry, Spa, Output),
        (ObserveMetricNamesResponse, Spa, Output),
        (ObserveMetricPointsRequest, Spa, Input),
        (ObserveMetricPointRow, Spa, Output),
        (ObserveMetricPointsResponse, Spa, Output),
        (ObserveMetricSeriesRequest, Spa, Input),
        (ObserveMetricSeriesPoint, Spa, Output),
        (ObserveMetricSeries, Spa, Output),
        (ObserveMetricSeriesResponse, Spa, Output),
        (ObserveMetricGroupKeysRequest, Spa, Input),
        (ObserveMetricGroupKeysResponse, Spa, Output),
        (TraceSpansPageRequest, Spa, Input),
        (TraceSpanSummary, Spa, Output),
        (TraceSpansPageResponse, Spa, Output),
        (TraceSpanDetailResponse, Spa, Output),
        (HomeServicesRequest, Spa, Input),
        (HomeServiceSummary, Spa, Output),
        (HomeServiceTrend, Spa, Output),
        (HomeServicesResponse, Spa, Output),
        (ShortLinkRouteKind, Spa, Output),
        (VerifyShortLinkState, Spa, Input),
        (ObserveShortLinkState, Spa, Input),
        (TraceOriginTab, Spa, Output),
        (TraceViewKind, Spa, Output),
        (TraceLogScope, Spa, Output),
        (TraceOriginState, Spa, Input),
        (TraceShortLinkState, Spa, Input),
        (ExecutionDetailTab, Spa, Input),
        (ExecutionPublicationLinkSelection, Spa, Input),
        (ExecutionShortLinkState, Spa, Input),
        (HomeShortLinkState, Spa, Input),
        (QueryShortLinkState, Spa, Input),
        (DashboardShortLinkState, Spa, Input),
        (ShortLinkTarget, Spa, Input),
        (CreateShortLinkRequest, Spa, Input),
        (CreateShortLinkResponse, Spa, Output),
        (ResolvedShortLink, Spa, Output),
    );
    let error_codes: Vec<&str> = sorted_error_codes().into_iter().collect();
    sort_keys(json!({
        "roots": roots,
        "root_meta": root_meta,
        "typed_card_kinds": TYPED_CARD_KINDS,
        "error_codes": error_codes,
        "problem_examples": problem_examples_value(),
        "tenant_slug": {
            "min_len": TENANT_SLUG_MIN_LEN,
            "max_len": TENANT_SLUG_MAX_LEN,
            "pattern": TENANT_SLUG_PATTERN,
        },
        "$defs": generator.definitions(),
    }))
}

/// Return the sorted, de-duplicated catalog of stable [`WyrdError`] codes.
fn sorted_error_codes() -> BTreeSet<&'static str> {
    WyrdError::codes().into_iter().collect()
}

/// Write `content` to `path` only when its bytes differ from any existing file,
/// preserving mtimes on idempotent regenerations.
///
/// # Errors
/// Returns filesystem failures creating parent directories or writing `path`.
fn write_if_changed(path: &Path, content: &str) -> Result<(), Box<dyn StdError>> {
    if let Ok(existing) = fs::read(path)
        && existing == content.as_bytes()
    {
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, content)?;
    Ok(())
}

/// Emit the TypeScript `WyrdErrorCode` literal union from the derive-backed
/// catalog, so `wyrd-ai` never hand-maintains the code set.
///
/// Codes are sorted and de-duplicated for a stable, reviewable diff.
///
/// # Errors
/// Returns filesystem failures writing `path`.
fn write_ts_error_codes(path: &Path) -> Result<(), Box<dyn StdError>> {
    let codes = sorted_error_codes();
    let variants = codes.iter().fold(String::new(), |mut variants, code| {
        write!(variants, "\n  | \"{code}\"").expect("writing to a String cannot fail");
        variants
    });
    write_if_changed(
        path,
        &format!(
            "// Generated by `mise run codegen:regen` from `wyrd_spec::error::WyrdError`. Do not edit.\n\n\
             /** Stable Wyrd error code from the derive-backed catalog. */\n\
             export type WyrdErrorCode ={variants};\n"
        ),
    )
}

/// Build the canonical safe problem examples shared by `ui_problem_examples.json`
/// and the generated browser contract module.
fn problem_examples_value() -> Value {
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
    sort_keys(Value::Object(catalog))
}

/// Exports safe problem examples to `out` using the same error projection as the Rust server.
///
/// # Errors
/// Returns serialization or filesystem failures.
fn write_problem_examples(out: &Path) -> Result<(), Box<dyn StdError>> {
    let output = to_string_pretty(&problem_examples_value())? + "\n";
    write_if_changed(&out.join("ui_problem_examples.json"), &output)
}

/// Builds real serialized Rust wire payloads for browser-facing contracts so
/// contract tests verify generated TypeScript types directly against producer
/// serialization output.
fn sample_fixtures() -> Value {
    use uuid::Uuid;
    use wyrd_spec::auth::{
        AccountAuthentication, BrowserCredential, CreationMethods, CredentialMetadata,
        EmailMethods, PrincipalId, SecretBearer, SignInMethods, SocialProvider,
    };
    use wyrd_spec::ids::{DataTenantId, TenantSlug};

    let tenant = TenantSlug::new("acme").expect("valid sample slug");
    let tenant_id = DataTenantId::SYSTEM_OWNER;
    let principal_id = PrincipalId::new(Uuid::nil());
    let expires_at = chrono::DateTime::parse_from_rfc3339("2026-12-31T00:00:00Z")
        .expect("valid sample timestamp")
        .to_utc();
    let password_session = BrowserSessionView {
        tenant: tenant.clone(),
        tenant_id,
        tenant_name: "Acme".to_owned(),
        principal_id,
        principal_kind: PrincipalKindTag::User,
        username: Some("alice".to_owned()),
        credential: BrowserCredential::Password,
        permissions: vec!["cards:read".to_owned()],
        hosted_billing: false,
        deleting: false,
        expires_at,
    };
    let sso_session = BrowserSessionView {
        tenant: tenant.clone(),
        tenant_id,
        tenant_name: "Acme".to_owned(),
        principal_id,
        principal_kind: PrincipalKindTag::User,
        username: None,
        credential: BrowserCredential::Sso,
        permissions: vec!["cards:read".to_owned()],
        hosted_billing: false,
        deleting: false,
        expires_at,
    };
    let sessions = BrowserSessionsResponse {
        sessions: vec![password_session.clone(), sso_session.clone()],
    };
    let methods = LoginMethodsResponse {
        sign_in: SignInMethods {
            password: true,
            company_sso: true,
            providers: vec![SocialProvider::Google, SocialProvider::Github],
        },
        email: EmailMethods {
            email_discovery: true,
            password_reset: true,
        },
        creation: CreationMethods {
            signup: true,
            local_signup: true,
            email_verification_required: true,
            signup_providers: vec![SocialProvider::Google],
            signup_challenge_site_key: None,
        },
    };
    let profile = CurrentUserProfile {
        tenant,
        tenant_id,
        principal_id,
        principal_kind: PrincipalKindTag::User,
        username: Some("alice".to_owned()),
        display_name: None,
        email: Some("alice@acme.test".to_owned()),
        authentication: AccountAuthentication::Password,
        permissions: vec!["cards:read".to_owned()],
    };
    let credential_list = CredentialListResponse {
        credentials: vec![CredentialMetadata {
            id: Uuid::nil(),
            prefix: "wyrd_sk_abcd".to_owned(),
            created_at: "2026-12-01T00:00:00Z".to_owned(),
            expires_at: None,
            revoked_at: None,
            last_used_at: None,
            name: Some("ci-token".to_owned()),
            permission_ceiling: Some(vec!["cards:read".to_owned()]),
        }],
        next_cursor: None,
    };
    let issued = IssuedCredential {
        id: Uuid::nil(),
        credential: SecretBearer::new("wyrd_sk_sample_secret_value".to_owned()),
    };
    let problem = WyrdError::PermissionDeniedRbac {
        message: "Permission denied".to_owned(),
        details: json!({ "resource": "cards", "action": "read" }),
    }
    .as_problem_json();

    json!({
        "BrowserSessionView_password": password_session,
        "BrowserSessionView_sso": sso_session,
        "BrowserSessionsResponse": sessions,
        "LoginMethodsResponse": methods,
        "CurrentUserProfile": profile,
        "CredentialListResponse": credential_list,
        "IssuedCredential": issued,
        "WyrdProblem": problem,
    })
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
