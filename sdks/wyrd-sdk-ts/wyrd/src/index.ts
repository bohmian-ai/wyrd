import type { Span as OtelSpan } from "@opentelemetry/api";
import { DataType, Table, tableFromIPC, tableToIPC, type Field, type RecordBatch, type Schema } from "apache-arrow";
import { AsyncLocalStorage } from "node:async_hooks";
import { createRequire } from "node:module";

import * as definitions from "./definitions.js";
import type { AuthoredCard, JsonSchemaSource } from "./definitions.js";
export type { JsonSchemaSource } from "./definitions.js";
import {
  authoredOf,
  IncompleteQueryStreamError,
  jsonSnapshot,
  lifecycleValue,
  type NativeErrorMetadata,
  projectedError,
  WyrdError,
} from "./native.js";
import type {
  ExperimentSource,
  MetricHistoryQuery,
  MetricPoint as MetricPointWire,
  ParameterValue as ParameterValueWire,
  RunArtifact,
  RunArtifactsQuery,
  RunId,
  RunQuery,
  RunRecord as RunRecordWire,
  RunStatus,
  RunSummary as RunSummaryWire,
} from "./card-types.js";
export type {
  ExperimentSource,
  HardwareLimitation,
  HardwareRecording,
  MetricHistoryQuery,
  RunArtifact,
  RunArtifactsQuery,
  RunCardAssociation,
  RunId,
  RunQuery,
  RunStatus,
} from "./card-types.js";
import type {
  AlterTableRequest as AlterTableRequestWire,
  ReviewInspection,
  ArtifactInventoryResponse,
  ApprovalDecision,
  ApprovalId,
  ApprovalOccurrenceState,
  ApprovalReceipt,
  ApprovalStatus,
  AnalyticsAsset,
  AnalyticsAssetList,
  AnalyticsAssetQuery,
  AnalyticsAssetSummary,
  AnalyticsDefinition,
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
  ArtifactSpec,
  BifrostTableDescription as TableDescriptionWire,
  BifrostTableEntry as TableEntry,
  ListTablesQuery,
  CancelRunningQueryResponse,
  CardInventoryResponse,
  CardKindCount,
  CardLookupItem,
  CardLookupRequest,
  CardLookupResponse,
  CardRef,
  CardDeclarationOutcome,
  CardSummary,
  ColumnRename,
  CompactionTypeWire as CompactionType,
  CreateOperatorConnectionRequest,
  CreateServicePrincipalRequest,
  CreateServicePrincipalResponse,
  AccountAuthentication,
  CredentialListQuery,
  CredentialListResponse as CredentialList,
  CredentialMetadata,
  CurrentUserProfile,
  DataTypeSpec,
  FallbackRule,
  FallbackScope,
  FieldSpec2 as FieldDescription,
  GatewayBudget,
  GatewayCaptureMode,
  GatewayCapturePolicy,
  GatewayCapturePolicyWrite,
  GatewayCatalogState,
  GatewayDeploymentHealthView,
  GatewayModelPriceView,
  GatewayPriceCatalogStatus,
  GatewayPriceInForce,
  GatewayPriceSource,
  GatewayQuotaMeasure,
  GatewayQuotaScope,
  GatewayQuotaView,
  GatewayRecordingHealth,
  GatewayStatusView,
  GatewayFallbackPolicy,
  GatewayGovernancePolicy,
  GatewayLimit,
  GatewayLimitSubject,
  GatewayModelPricing,
  GatewayOperation,
  GatewayPolicySubject,
  GatewayPolicyTarget,
  GatewayPriceRate,
  EvidenceRepository,
  EvidenceStatus,
  EvidenceTags,
  GithubAppIdentity,
  GithubConnectResponse,
  GithubConnectionState,
  GithubConnectionView,
  GithubPullRequestReviewRequest,
  GithubPullRequestReviewResponse,
  GithubRepositoryAccess,
  RumApplication,
  RumApplicationList,
  RumApplicationPage,
  RumApplicationWrite,
  RumBatch,
  RumBatchReceipt,
  RumEvent,
  RumSourceArtifact,
  RumSourceArtifactIdentity,
  RumSourceArtifactList,
  UsageBucket,
  UsageEstimate,
  UsageFreshness,
  UsageGranularity,
  UsageQuery,
  UsageReport,
  UsageSource,
  UsageSourceTotal,
  UsageStorage,
  UsageStoragePeriod,
  HttpAuthScheme,
  HttpConnectionAuth,
  IssuedCredential,
  JsonValue,
  ListCardsRequest,
  ListCardsResponse,
  ListRepositoriesRequest,
  ListRepositoriesResponse,
  RelatedCardsRequest,
  RelatedCardsResponse,
  RequirementManifest,
  RequirementSelection,
  RequirementHistoryRequest,
  RequirementHistoryPage,
  ProtectedExecutionRequest,
  ProtectedExecutionReceipt,
  ProtectedExecutionResult,
  ProtectedRuleLineage,
  GetCardResponse,
  RelatedDirection,
  RepositoryEntry,
  RepositoryReadiness,
  RepositoryShow,
  Metadata,
  ModelRef,
  OperatorConnectionStatus,
  OperatorConnectionView,
  PartitionFieldWire as PartitionField,
  PhysicalLayoutWire as PhysicalLayout,
  PhysicalLayoutEdit,
  PrincipalKindTag as PrincipalKind,
  PrincipalPage,
  PrincipalQuery,
  PrincipalStatusCounts,
  PrincipalSummary,
  ProviderAdapter,
  ProviderAuth,
  ProviderCredentialSourceView,
  ProviderCredentialView,
  ProviderDeployment,
  QueryClass,
  QueryExecutionProfile,
  QueryParam,
  QueryProfileHistoryEntry,
  QueryTerminalFrame as QueryTerminal,
  RegisteredAgentCard,
  RegisteredCard,
  RegisteredDataCard,
  RegisteredModelCard,
  RegisteredPromptCard,
  RegisteredServiceCard,
  RegisteredVerifierCard,
  DeclarationReceipt,
  AccessGrant,
  AccessQuery,
  AccessSummary,
  BindingSubject,
  CreateGroupRequest,
  CreateRoleBindingRequest,
  GrantSource,
  GroupList,
  GroupMember,
  GroupView,
  Operation as AccessOperation,
  PermissionScope,
  PutRoleRequest,
  RoleBindingList,
  RoleBindingQuery,
  RoleBindingView,
  RoleList,
  RoleQuery,
  RoleView,
  ScopedRoleAssignment,
  RevokePrincipalRequest,
  RoleSource,
  RunningQueryLifecycleState,
  RunningQuerySummary,
  SortKeyWire as SortKey,
  SpanRecord,
  TokenAudience,
  UpdateOperatorConnectionRequest,
  NamedResponseFormatVariant2 as VerdictResponseFormat,
  OutcomeDetails as WireOutcomeDetails,
  RequirementDetails as WireRequirementDetails,
  RequirementResult as WireRequirementResult,
  VerificationDetails as WireVerificationDetails,
  VerificationExecutionState as WireVerificationExecutionState,
  VerificationOutcome as WireVerificationOutcome,
  VerificationResult as WireVerificationResult,
  WorkloadRestriction,
  CancelExecutionResponse,
  DownloadInitResponse,
  ExecutionPageQuery,
  InputWait,
  InvocationPage,
  Publication,
  PublicationPage,
  PublicationSelector,
  PublishEvidenceResponse,
} from "./card-types.js";

import type {
  NativeAbort,
  NativeBifrostQueryStream,
  NativeLifecycleResult,
  NativeQueryStep,
  NativeExecution,
  NativeVerifierInput,
} from "../index.cjs";

const require = createRequire(import.meta.url);
const nativeBinding = require("../index.cjs") as typeof import("../index.cjs");
const {
  connectBrowserSessionClient,
  connectWyrdClient,
  openWyrdState,
  storedTimestampText,
  tableConfigFromArrowIpc,
  tableConfigFromJsonSchema,
  telemetryFlushError,
  telemetryProviderExists,
  timestampFormat,
  timestampKinds,
  timestampText,
  variantToValue,
} = nativeBinding;
type NativeBifrost = import("../index.cjs").NativeBifrost;
type NativeCards = import("../index.cjs").NativeCards;
type NativeOperatorConnections = import("../index.cjs").NativeOperatorConnections;
type NativeAnalytics = import("../index.cjs").NativeAnalytics;
type NativeEvidence = import("../index.cjs").NativeEvidence;
type NativeGithubConnection = import("../index.cjs").NativeGithubConnection;
type NativeRum = import("../index.cjs").NativeRum;
type NativeUsage = import("../index.cjs").NativeUsage;
type NativePrincipals = import("../index.cjs").NativePrincipals;
type NativeGateway = import("../index.cjs").NativeGateway;
type NativeExperiments = import("../index.cjs").NativeExperiments;
type NativeExperimentRun = import("../index.cjs").NativeExperimentRun;
type NativeWyrdClient = import("../index.cjs").NativeWyrdClient;
type NativeWyrdState = import("../index.cjs").NativeWyrdState;
type NativeRun = import("../index.cjs").NativeRun;
type NativeRunOpen = import("../index.cjs").NativeRunOpen;
type NativeTableConfig = import("../index.cjs").NativeTableConfig;

/** Aggregate participant progress of one active query, in the SDK's camelCase projection. */
export interface RunningQueryProgress {
  readonly completedParticipants: number;
  readonly totalParticipants: number;
}

/** One active query visible to the tenant, projected from the `RunningQuerySummary` wire contract. */
export interface RunningQuery {
  readonly requestId: string;
  readonly queryClass: QueryClass;
  readonly startedAt: string;
  readonly deadline: string;
  readonly state: RunningQueryLifecycleState;
  readonly progress: RunningQueryProgress;
  readonly cancellationRequested: boolean;
}

/** Idempotent cancellation result, projected from the `CancelRunningQueryResponse` wire contract. */
export interface CancelRunningQueryResult {
  readonly requestId: string;
  readonly cancellationStarted: boolean;
}

export type { WyrdErrorCode } from "./error-codes.js";
/** Wire contracts generated from the `wyrd-spec` Rust types, under their SDK names. */
export type {
  ReviewInspection,
  ApprovalDecision,
  ApprovalId,
  ApprovalOccurrenceState,
  ApprovalReceipt,
  ApprovalStatus,
  AnalyticsAsset,
  AnalyticsAssetList,
  AnalyticsAssetQuery,
  AnalyticsAssetSummary,
  AnalyticsDefinition,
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
  ArtifactInventoryResponse,
  CardDeclarationOutcome,
  CardInventoryResponse,
  CardKindCount,
  CardLookupItem,
  CardLookupRequest,
  CardLookupResponse,
  CardSummary,
  ColumnRename,
  CompactionType,
  CreateOperatorConnectionRequest,
  CreateServicePrincipalRequest,
  CreateServicePrincipalResponse,
  AccountAuthentication,
  CredentialListQuery,
  CredentialList,
  CredentialMetadata,
  CurrentUserProfile,
  DataTypeSpec,
  FallbackRule,
  FallbackScope,
  FieldDescription,
  GatewayBudget,
  GatewayCaptureMode,
  GatewayCapturePolicy,
  GatewayCapturePolicyWrite,
  GatewayCatalogState,
  GatewayDeploymentHealthView,
  GatewayModelPriceView,
  GatewayPriceCatalogStatus,
  GatewayPriceInForce,
  GatewayPriceSource,
  GatewayQuotaMeasure,
  GatewayQuotaScope,
  GatewayQuotaView,
  GatewayRecordingHealth,
  GatewayStatusView,
  GatewayFallbackPolicy,
  GatewayGovernancePolicy,
  GatewayLimit,
  GatewayLimitSubject,
  GatewayModelPricing,
  GatewayOperation,
  GatewayPolicySubject,
  GatewayPolicyTarget,
  GatewayPriceRate,
  EvidenceRepository,
  EvidenceStatus,
  EvidenceTags,
  GithubAppIdentity,
  GithubConnectResponse,
  GithubConnectionState,
  GithubConnectionView,
  GithubPullRequestReviewRequest,
  GithubPullRequestReviewResponse,
  GithubRepositoryAccess,
  RumApplication,
  RumApplicationList,
  RumApplicationPage,
  RumApplicationWrite,
  RumBatch,
  RumBatchReceipt,
  RumEvent,
  RumSourceArtifact,
  RumSourceArtifactIdentity,
  RumSourceArtifactList,
  UsageBucket,
  UsageEstimate,
  UsageFreshness,
  UsageGranularity,
  UsageQuery,
  UsageReport,
  UsageSource,
  UsageSourceTotal,
  UsageStorage,
  UsageStoragePeriod,
  HttpAuthScheme,
  HttpConnectionAuth,
  IssuedCredential,
  JsonValue,
  ListCardsRequest,
  ListCardsResponse,
  ListRepositoriesRequest,
  ListRepositoriesResponse,
  RelatedCardsRequest,
  RelatedCardsResponse,
  RequirementManifest,
  RequirementSelection,
  RequirementHistoryRequest,
  RequirementHistoryPage,
  ProtectedExecutionRequest,
  ProtectedExecutionReceipt,
  ProtectedExecutionResult,
  ProtectedRuleLineage,
  GetCardResponse,
  RelatedDirection,
  RepositoryEntry,
  RepositoryReadiness,
  RepositoryShow,
  ModelRef,
  OperatorConnectionStatus,
  OperatorConnectionView,
  PartitionField,
  PhysicalLayout,
  PhysicalLayoutEdit,
  PrincipalKind,
  PrincipalPage,
  PrincipalQuery,
  PrincipalStatusCounts,
  PrincipalSummary,
  ProviderAdapter,
  ProviderAuth,
  ProviderCredentialSourceView,
  ProviderCredentialView,
  ProviderDeployment,
  QueryExecutionProfile,
  QueryParam,
  QueryProfileHistoryEntry,
  QueryTerminal,
  DeclarationReceipt,
  AccessGrant,
  AccessQuery,
  AccessSummary,
  BindingSubject,
  CreateGroupRequest,
  CreateRoleBindingRequest,
  GrantSource,
  GroupList,
  GroupMember,
  GroupView,
  AccessOperation,
  PermissionScope,
  PutRoleRequest,
  RoleBindingList,
  RoleBindingQuery,
  RoleBindingView,
  RoleList,
  RoleQuery,
  RoleView,
  ScopedRoleAssignment,
  RevokePrincipalRequest,
  RoleSource,
  SortKey,
  TableEntry,
  ListTablesQuery,
  CancelExecutionResponse,
  DownloadInitResponse,
  ExecutionPageQuery,
  InputWait,
  InvocationPage,
  Publication,
  PublicationPage,
  PublicationSelector,
  PublishEvidenceResponse,
  TokenAudience,
  UpdateOperatorConnectionRequest,
};
export type {
  AgentSpec,
  ArtifactSelection,
  ArtifactSpec,
  AuditSpec,
  CardKind,
  CardRef,
  DataSpec,
  DriftBaselineState,
  DriftBaselineStatus,
  ExecutionInvocation,
  ExecutionRoute,
  ExperimentSpec,
  ExternalTool,
  HistoryProjection,
  McpSpec,
  Producer,
  PublicationKind,
  PublicationManifest,
  PublicationSummary,
  Metadata as CardMetadata,
  ModelSpec,
  OperatorSpec,
  PromptSpec,
  RegisteredAgentCard,
  RegisteredArtifactCard,
  RegisteredAuditCard,
  RegisteredCard,
  RegisteredDataCard,
  RegisteredExperimentCard,
  RegisteredMcpCard,
  RegisteredModelCard,
  RegisteredOperatorCard,
  RegisteredPromptCard,
  RegisteredRepositoryCard,
  RegisteredServiceCard,
  RegisteredTriggerCard,
  RegisteredUntypedCard,
  RegisteredVerifierCard,
  Relationships as CardRelationships,
  RepositorySpec,
  RepositoryStatus,
  ServiceSpec,
  SpanRecord,
  Status as CardStatus,
  ToolId,
  ToolSource,
  TriggerSpec,
  TypedCardKind,
  VerificationError,
  VerificationExecutionStatus,
  VerificationStatus,
  VerificationVerdict,
  VerifierSpec,
  WorkloadKind,
  WorkloadRestriction,
  WorkloadRestrictionFamily,
  WorkloadRestrictionUnrestricted,
} from "./card-types.js";
/** The JSON custom `data` a requirement carries when read without a type. */
export type VerdictData = NonNullable<WireRequirementResult["data"]>;

/** The judgment of one requirement, its custom `data` typed `T`. */
export type RequirementResult<T = VerdictData> = Omit<WireRequirementResult, "data"> & { readonly data?: T };

/** Overall verdict with each requirement's judgment, custom `data` typed `T`. */
export type VerificationOutcome<T = VerdictData> = Omit<WireVerificationOutcome, "requirements"> & {
  readonly requirements: readonly RequirementResult<T>[];
};

/**
 * Whether a result's verdict is each of its three values. The SDK sets them
 * once when it builds the result, as non-enumerable values, so the result's
 * JSON and spreads keep the wire shape; `outcome.verdict` stays the source.
 */
export type VerdictPredicates = {
  /** Whether the verdict is `passed`: the only verdict that releases what was verified. */
  readonly passed: boolean;
  /** Whether the verdict is `failed`: an expectation was violated. */
  readonly failed: boolean;
  /** Whether the verdict is `inconclusive`: no judgment could be made, never a pass. */
  readonly inconclusive: boolean;
};

/** The attributable result of one Verifier execution, custom `data` typed `T`. */
export type VerificationResult<T = VerdictData> = Omit<WireVerificationResult, "outcome"> & {
  readonly outcome: VerificationOutcome<T>;
} & VerdictPredicates;

/** A result as the wire carries it, before the SDK sets its {@link VerdictPredicates}. */
type WireResult<T = VerdictData> = Omit<VerificationResult<T>, keyof VerdictPredicates>;

/** `result` with its {@link VerdictPredicates} set once from `outcome.verdict`. */
function withVerdict<T>(result: WireResult<T>): VerificationResult<T> {
  const { verdict } = result.outcome;
  return Object.defineProperties(result, {
    passed: { value: verdict === "passed" },
    failed: { value: verdict === "failed" },
    inconclusive: { value: verdict === "inconclusive" },
  }) as VerificationResult<T>;
}

/** One requirement's judgment with its authored check and provenance, custom `data` typed `T`. */
export type RequirementDetails<T = VerdictData> = Omit<WireRequirementDetails, "data"> & { readonly data?: T };

/** The verdict with everything the execution ran, custom `data` typed `T`. */
export type OutcomeDetails<T = VerdictData> = Omit<WireOutcomeDetails, "requirements"> & {
  readonly requirements: readonly RequirementDetails<T>[];
};

/** What one completed Verifier execution ran, custom `data` typed `T`. */
export type VerificationDetails<T = VerdictData> = Omit<WireVerificationDetails, "outcome"> & {
  readonly outcome: OutcomeDetails<T>;
};

/** A verification execution's status, its result's custom `data` typed `T`. */
export type VerificationExecutionState<T = VerdictData> = Omit<WireVerificationExecutionState, "result"> & {
  readonly result?: VerificationResult<T> | null;
};

/**
 * Anything that turns unknown custom Verdict `data` into a `T`, throwing when
 * it does not fit. A Zod schema satisfies it by construction; no schema
 * library is a dependency of this SDK.
 */
export interface VerdictDataParser<T> {
  parse(value: unknown): T;
}

/**
 * Decode every present `data` of `requirements` with `parser`.
 *
 * Absent data stays absent; failed requirements decode too. Whatever the
 * parser throws, the first mismatch raises `WYRD_SDK_422_VERIFICATION_DATA_INVALID`
 * without returning a partly typed result. It names the requirement and the
 * data root's empty `path`, never the data, the thrown value, or a deeper
 * path, which may hold a returned dictionary key.
 */
function typedRequirements<R extends { readonly id: string; readonly data?: VerdictData | null }, T>(
  requirements: readonly R[],
  parser: VerdictDataParser<T>,
): (Omit<R, "data"> & { readonly data?: T })[] {
  return requirements.map((requirement) => {
    const { data, ...rest } = requirement;
    if (data === undefined) {
      return rest;
    }
    try {
      return { ...rest, data: parser.parse(data) };
    } catch {
      throw new WyrdError(
        "WYRD_SDK_422_VERIFICATION_DATA_INVALID",
        422,
        "Verification data does not match the requested type",
        `requirement \`${requirement.id}\` data does not match the requested type`,
        "Match the requested type to the check's declared data schema, use a union or decoder for mixed shapes, or read the result without a type.",
        { requirement: requirement.id, path: "" },
      );
    }
  });
}

/** {@link typedRequirements} over `result`'s requirements. */
function typedResult<T>(result: VerificationResult, parser: VerdictDataParser<T>): VerificationResult<T> {
  return withVerdict({
    ...result,
    outcome: { ...result.outcome, requirements: typedRequirements(result.outcome.requirements, parser) },
  });
}

/**
 * The `verdict` response format for a Prompt's `response_format` or a code
 * check's `check.response_format`, with `data` as the custom data schema.
 *
 * `data` is a JSON Schema document or a schema that emits one, such as a Zod
 * object, so the same schema can also parse typed results. Omitted, the
 * format is the plain Verdict.
 *
 * @param data - The custom data's object schema.
 * @returns The expanded `{ kind: "verdict", data }` format.
 */
export function verdictFormat(data?: Readonly<Record<string, unknown>> | JsonSchemaSource): VerdictResponseFormat {
  return data === undefined
    ? { kind: "verdict" }
    : { kind: "verdict", data: JSON.parse(jsonSchemaText(data)) as VerdictResponseFormat["data"] };
}

/** Every type generated from the `wyrd-spec` Card schema, including nested spec types. */
export type * as CardTypes from "./card-types.js";
export { IncompleteQueryStreamError, WyrdError };

/**
 * Server projection of one registered table's stored physical schema.
 *
 * `table_version` is the exact version the schema and layout describe, as a
 * `bigint`; its canonical decimal string is only the wire spelling.
 */
export type TableDescription = Omit<TableDescriptionWire, "table_version"> & { readonly table_version: bigint };

/**
 * One edit to a registered table, built from the version last described.
 *
 * `expected_table_version` is a `bigint`; the edit commits only while the
 * table is still at that version. Supplied layout lists name columns after
 * any rename in the same edit; an omitted list keeps the current one.
 */
export type TableAlteration = Omit<AlterTableRequestWire, "expected_table_version"> & {
  readonly expected_table_version: bigint;
};

function tableDescription(result: NativeLifecycleResult): TableDescription {
  const wire = lifecycleValue<TableDescriptionWire>(result);
  // The native client already refused any non-canonical or out-of-range spelling.
  return { ...wire, table_version: BigInt(wire.table_version) };
}

/** Unwrap one closed native construction result, throwing its catalog error. */
function nativeHandle<T>(value: T | null | undefined, error: NativeErrorMetadata | null | undefined): T {
  const projected = error == null ? undefined : projectedError(error);
  if (projected !== undefined) {
    throw projected;
  }
  if (value === null || value === undefined) {
    throw new WyrdError(
      "WYRD_VALA_502_QUERY_STREAM_PROTOCOL",
      502,
      "Native construction protocol failed",
      "native construction returned neither a value nor structured error",
    );
  }
  return value;
}

/**
 * Run one native call `signal` may stop. Aborted while the call is pending,
 * the native side drops its request, so the server sees it closed, and this
 * throws the signal's reason. An answer that arrived first is returned; the
 * caller owns closing it.
 */
async function abortable<T>(
  signal: AbortSignal | undefined,
  call: (abort?: NativeAbort) => Promise<T | null | undefined>,
): Promise<T> {
  signal?.throwIfAborted();
  const abort = signal && new nativeBinding.NativeAbort();
  const stop = () => abort?.abort();
  signal?.addEventListener("abort", stop, { once: true });
  try {
    const answer = await call(abort);
    // Native answers nothing only for a call its abort stopped.
    if (answer === null || answer === undefined) {
      throw signal?.reason;
    }
    return answer;
  } finally {
    signal?.removeEventListener("abort", stop);
  }
}

function runningQuery(wire: RunningQuerySummary): RunningQuery {
  return {
    requestId: wire.request_id,
    queryClass: wire.query_class,
    startedAt: wire.started_at,
    deadline: wire.deadline,
    state: wire.state,
    progress: {
      completedParticipants: wire.progress.completed_participants,
      totalParticipants: wire.progress.total_participants,
    },
    cancellationRequested: wire.cancellation_requested,
  };
}

async function closeNative(native: NativeBifrostQueryStream): Promise<void> {
  try {
    await native.close();
  } catch {
    // Preserve the original projection error; native cleanup is best effort.
  }
}

/** One result column, in engine order; names may repeat. `data_type` is the Arrow type's display. */
export interface QueryColumn {
  readonly name: string;
  readonly data_type: string;
  readonly nullable: boolean;
}

/** A complete bounded query result: positional rows, returned only after a valid terminal. */
export interface BoundedQueryResult {
  readonly columns: readonly QueryColumn[];
  readonly rows: readonly (readonly unknown[])[];
  readonly terminal: Omit<QueryTerminal, "arrow_ipc_eos" | "error" | "outcome"> & {
    readonly outcome: Exclude<QueryTerminal["outcome"], "failed">;
  };
}

/**
 * One running query's Arrow batches, iterated as they arrive.
 *
 * Returned by {@link Bifrost.stream}; `for await` drains it, and the
 * validated terminal frame is read from {@link BifrostQueryStream.terminal}
 * once iteration completes.
 */
export class BifrostQueryStream implements AsyncIterableIterator<RecordBatch> {
  readonly #native: NativeBifrostQueryStream;
  #terminal: QueryTerminal | undefined;
  #done = false;

  private constructor(native: NativeBifrostQueryStream) {
    this.#native = native;
  }

  /** @internal Wrap one native stream the Bifrost client started. */
  static fromNative(native: NativeBifrostQueryStream): BifrostQueryStream {
    return new BifrostQueryStream(native);
  }

  /** The validated terminal frame, present once iteration has completed. */
  get terminal(): QueryTerminal | undefined {
    return this.#terminal;
  }

  /** The server's canonical request ID, for {@link Bifrost.status} and {@link Bifrost.cancel}. */
  get requestId(): string {
    return this.#native.requestId;
  }

  /**
   * The result's authoritative schema, retained once the stream completes.
   *
   * The server sends it before any batch, so it is the schema of a zero-row
   * result too — which is the whole reason it is read here rather than
   * reconstructed from whatever batches arrived.
   */
  get schema(): Schema | undefined {
    const ipc = this.#native.schemaIpc;
    return ipc === null || ipc === undefined ? undefined : tableFromIPC(ipc).schema;
  }

  /**
   * @internal Each top-level timestamp column's Bifrost timestamp type,
   * decided in Rust from the retained schema; empty until the stream completes.
   */
  get timestampKinds(): Readonly<Record<string, string>> {
    const ipc = this.#native.schemaIpc;
    return ipc === null || ipc === undefined ? {} : timestampKinds(ipc);
  }

  /**
   * Iterate this stream with `for await`.
   *
   * @returns This stream.
   */
  [Symbol.asyncIterator](): AsyncIterableIterator<RecordBatch> {
    return this;
  }

  /**
   * Read the next batch, or complete once the validated terminal arrives.
   *
   * @returns The next batch, or `done` after the terminal frame.
   * @throws {@link WyrdError} for a failed query, and
   * {@link IncompleteQueryStreamError} for a stream that ends without its
   * terminal; the stream is closed either way.
   */
  async next(): Promise<IteratorResult<RecordBatch>> {
    if (this.#done) {
      return { done: true, value: undefined };
    }
    let step: NativeQueryStep;
    try {
      step = await this.#native.next();
    } catch (error) {
      this.#done = true;
      await closeNative(this.#native);
      throw error;
    }
    const error = projectedError(step);
    if (error !== undefined) {
      this.#done = true;
      throw error;
    }
    if (step.ipc !== null && step.ipc !== undefined) {
      let batch: RecordBatch | undefined;
      try {
        batch = tableFromIPC(step.ipc).batches[0];
      } catch (error) {
        this.#done = true;
        await closeNative(this.#native);
        throw error;
      }
      if (batch === undefined) {
        this.#done = true;
        await closeNative(this.#native);
        throw new WyrdError(
          "WYRD_VALA_502_QUERY_STREAM_PROTOCOL",
          502,
          "Query stream protocol failed",
          "native Arrow payload contained no record batch",
        );
      }
      return { done: false, value: batch };
    }
    if (step.terminalJson === null || step.terminalJson === undefined) {
      this.#done = true;
      await closeNative(this.#native);
      throw new IncompleteQueryStreamError(
        502,
        "Query stream incomplete",
        "query stream ended without terminal metadata",
      );
    }
    try {
      this.#terminal = JSON.parse(step.terminalJson) as QueryTerminal;
    } catch (error) {
      this.#done = true;
      await closeNative(this.#native);
      throw error;
    }
    this.#done = true;
    return { done: true, value: undefined };
  }

  /**
   * Read the whole result as one bounded JSON value with positional rows.
   *
   * Rows are encoded by the same Rust projection the server's MCP
   * `bifrost.query` tool uses, so both return the same value for one result.
   * Returned only after the validated terminal; a result past either ceiling
   * fails as `WYRD_VALA_413_QUERY_RESULT_TOO_LARGE` and is never truncated.
   * {@link BifrostQueryStream.return} during collection stops it.
   *
   * @param options - Row ceiling (default 1000) and serialized byte ceiling (default 4 MiB).
   * @returns The complete `{columns, rows, terminal}` result.
   * @throws {@link WyrdError} for a failed or oversized query; the stream is closed either way.
   */
  async collect(options: { maxRows?: number; maxBytes?: number } = {}): Promise<BoundedQueryResult> {
    this.#done = true;
    const step = await this.#native.collect(options.maxRows, options.maxBytes);
    const error = projectedError(step);
    if (error !== undefined) {
      throw error;
    }
    return JSON.parse(step.terminalJson as string) as BoundedQueryResult;
  }

  /**
   * Stop iterating and close the response, cancelling the transfer.
   *
   * @returns `done`.
   */
  async return(): Promise<IteratorResult<RecordBatch>> {
    this.#done = true;
    await this.#native.close();
    return { done: true, value: undefined };
  }
}

/**
 * The physical layout a table asks the server to create.
 *
 * Partition fields and sort keys reuse {@link PartitionField} and
 * {@link SortKey} — the shapes the describe route returns — so a layout read
 * back from the server can be declared again unchanged. `partitionBy` holds
 * one `hour` or `day` field on the time column plus at most two `identity`,
 * `bucket`, or `truncate` dimensions; omitted or empty, the table partitions
 * hourly on the time column. `timeColumn` names the non-null UTC timestamp
 * column that partitions the table and leads its default sort order; omitted,
 * it is `wyrd_ingested_at`. Any instant is accepted. `bloomColumns` is the
 * complete Bloom-filtered set; omitted or empty, no column is filtered.
 */
export interface TableLayout {
  partitionBy?: readonly PartitionField[];
  timeColumn?: string;
  sortKeys?: readonly SortKey[];
  bloomColumns?: readonly string[];
}

/** Optional per-row correlation; an omitted field is a null on the wire. */
export interface Correlation {
  subjectCardUid?: string;
  runId?: string;
}

/** The server-minted identity of a registered table. */
export interface ResolvedTable {
  readonly tableUid: string;
  readonly fingerprint: string;
}

/** A JSON Schema document, or a schema that emits one, as JSON text. */
function jsonSchemaText(schema: Readonly<Record<string, unknown>> | JsonSchemaSource): string {
  const source = schema as JsonSchemaSource;
  return JSON.stringify(
    typeof source.toJSONSchema === "function" ? source.toJSONSchema({ override: zodTimestampFormat }) : schema,
  );
}

function layoutJson(layout?: TableLayout): string | undefined {
  if (layout === undefined) {
    return undefined;
  }
  return JSON.stringify({
    partition_by: layout.partitionBy ?? [],
    time_column: layout.timeColumn,
    sort_keys: layout.sortKeys ?? [],
    bloom_columns: layout.bloomColumns ?? [],
  });
}

/** Optional physical declarations for {@link TableConfig.fromJsonSchema}. */
export interface TableConfigOptions {
  /** Physical layout to request; omitted, the server default layout applies. */
  readonly layout?: TableLayout;
  /** Explicit Forge compaction file target in bytes. */
  readonly compactionTargetFileSizeBytes?: number;
  /** Forge compaction type; omitted, Forge compacts the table `small-files`. */
  readonly compactionType?: CompactionType;
}

/**
 * Mark a Zod local date-time with the `TIMESTAMP_NTZ` format.
 *
 * Zod's `toJSONSchema` hook, read structurally so Zod stays out of this SDK's
 * dependencies. `z.iso.datetime()` already declares `date-time`, which is
 * `TIMESTAMP_LTZ`; a local-only one declares no format, so without this it
 * would register as text. Other schema libraries never call the hook.
 */
function zodTimestampFormat(context: { zodSchema: unknown; jsonSchema: Record<string, unknown> }): void {
  const def = (
    context.zodSchema as {
      _zod?: { def?: { format?: string; local?: boolean; offset?: boolean } };
    }
  )._zod?.def;
  if (def?.format === "datetime" && def.local === true && def.offset !== true) {
    context.jsonSchema.format = TimestampNTZ.format;
  }
}

/**
 * One Bifrost table: its name, the columns a model declares, and the physical
 * layout to request.
 *
 * Build it from a JSON Schema document — a Zod 4 schema, a literal, or any
 * peer that describes itself the same way — or fetch an existing table by
 * name. No fingerprint is computed here: the server mints it, so `resolved` is
 * undefined until the table is registered or described.
 */
export class TableConfig {
  readonly #native: NativeTableConfig;

  private constructor(native: NativeTableConfig) {
    this.#native = native;
  }

  /** @internal Wrap one config the native client handed back. */
  static fromNative(native: NativeTableConfig): TableConfig {
    return new TableConfig(native);
  }

  /** @internal The value the native client reads back. */
  get native(): NativeTableConfig {
    return this.#native;
  }

  /**
   * Declare a table's columns from JSON Schema, or from a schema that emits it.
   *
   * A Zod 4 schema carries its own `toJSONSchema()`, so passing one directly is
   * the same one-step declaration Pydantic gives the Python client. The check
   * is structural rather than an `instanceof`, so no schema library is a
   * dependency of this SDK and any peer offering the same method works
   * unchanged.
   *
   * Time fields declare Wyrd timestamp columns: `TimestampNTZ.schema(z)`,
   * `TimestampLTZ.schema(z)`, and `TimestampTZ.schema(z)` declare their own
   * type, `z.iso.datetime()` declares `TIMESTAMP_LTZ`, and
   * `z.iso.datetime({ local: true })` declares `TIMESTAMP_NTZ`. Zod refuses to
   * describe `z.date()` in JSON Schema, so it is refused here too.
   *
   * `options.layout` requests the table's physical layout.
   * `options.compactionTargetFileSizeBytes` pins the table's Forge compaction
   * file target; omitted, the new table stores the server's deployment
   * default, resolved once at creation.
   * Registration records it once, and a later registration naming a different
   * target is refused rather than silently changing it.
   *
   * `options.compactionType` chooses the table's Forge compaction type;
   * omitted, Forge compacts it `small-files`. Like the target, it is recorded
   * once and a later registration naming a different type is refused with
   * `WYRD_VALA_409_BIFROST_COMPACTION_TYPE_MISMATCH`.
   *
   * @param table - The table's `namespace.name`.
   * @param schema - A JSON Schema document, or a schema that emits one.
   * @param options - Optional layout and Forge compaction declarations.
   * @returns The declared, still unregistered, table config.
   * @throws {@link WyrdError} when the resulting document does not map to an
   * Arrow schema (`WYRD_VALA_400_SCHEMA_PARSE`, including a model that allows
   * extra keys), declares a column the write path already owns, the
   * compaction target is not a non-negative integer, or the compaction type
   * is not a known spelling (`WYRD_SPEC_400_VALIDATION`).
   */
  static fromJsonSchema(
    table: string,
    schema: Readonly<Record<string, unknown>> | JsonSchemaSource,
    options: TableConfigOptions = {},
  ): TableConfig {
    const declared = tableConfigFromJsonSchema(
      table,
      jsonSchemaText(schema),
      layoutJson(options.layout),
      options.compactionTargetFileSizeBytes,
      options.compactionType,
    );
    return new TableConfig(nativeHandle(declared.config, declared.error));
  }

  /**
   * Declare a table's columns from an explicit Arrow schema.
   *
   * Use this for column types JSON Schema cannot express, such as `Int32`, a
   * non-UTC timestamp, or a decimal. `schema` holds user columns only.
   *
   * @param table - The table's `namespace.name`.
   * @param schema - The user columns as an `apache-arrow` schema.
   * @param options - Optional layout and Forge compaction declarations, as
   * for {@link TableConfig.fromJsonSchema}.
   * @returns The declared, still unregistered, table config.
   * @throws {@link WyrdError} `WYRD_SPEC_400_VALIDATION` when the table is
   * not `namespace.name`, a column is one the write path already owns, or a
   * compaction option is invalid.
   */
  static fromArrow(table: string, schema: Schema, options: TableConfigOptions = {}): TableConfig {
    const declared = tableConfigFromArrowIpc(
      table,
      Buffer.from(tableToIPC(new Table(schema), "stream")),
      layoutJson(options.layout),
      options.compactionTargetFileSizeBytes,
      options.compactionType,
    );
    return new TableConfig(nativeHandle(declared.config, declared.error));
  }

  /**
   * Fetch an already-registered table's config by name.
   *
   * @param table - The table's `namespace.name`.
   * @param options - `client` to describe as; omitted, the ambient client
   * ({@link WyrdClient.connect} with no options) is used.
   * @returns The described config, carrying its server identity.
   * @throws {@link WyrdError} when no credential resolves, the server is
   * unreachable, or the table is unknown or unauthorized.
   */
  static async describe(table: string, options: ClientOptions = {}): Promise<TableConfig> {
    const described = await wyrdClientNative(clientOf(options)).describeTableConfig(table);
    return new TableConfig(nativeHandle(described.config, described.error));
  }

  /** `namespace.name` — the name SQL and the ingest batch both use. */
  get fqn(): string {
    return this.#native.fqn;
  }

  /**
   * The declared user columns only; correlation and managed columns are
   * appended by the write path and the server.
   */
  get arrowSchema(): Schema {
    return tableFromIPC(new Uint8Array(this.#native.schemaIpc)).schema;
  }

  /**
   * The explicit Forge compaction file target, declared or described, or
   * undefined when the table follows the server's deployment default.
   */
  get compactionTargetFileSizeBytes(): number | undefined {
    const wire = JSON.parse(this.#native.configJson) as {
      compaction_target_file_size_bytes?: number;
    };
    return wire.compaction_target_file_size_bytes;
  }

  /**
   * The explicit Forge compaction type, declared or described, or undefined
   * when the table compacts with the `small-files` default.
   */
  get compactionType(): CompactionType | undefined {
    const wire = JSON.parse(this.#native.configJson) as {
      compaction_type?: CompactionType;
    };
    return wire.compaction_type;
  }

  /** The server-assigned identity, or undefined while unregistered. */
  get resolved(): ResolvedTable | undefined {
    const resolved = this.#native.resolvedJson;
    if (resolved === null || resolved === undefined) {
      return undefined;
    }
    const wire = JSON.parse(resolved) as {
      table_uid: string;
      fingerprint: string;
    };
    return { tableUid: wire.table_uid, fingerprint: wire.fingerprint };
  }
}

/**
 * Anything that validates one row and returns it typed.
 *
 * A Zod schema satisfies this by construction. The shape is structural, so no
 * schema library is a dependency of this SDK and any peer offering `parse`
 * works unchanged — the same reason {@link TableConfig.fromJsonSchema} accepts
 * a structural JSON Schema source.
 */
export interface RowSchema<T> {
  parse(value: unknown): T;
}

/** Brands a timestamp text with the Bifrost timestamp type it was checked as. */
declare const timestampBrand: unique symbol;

/** `TIMESTAMP_NTZ` text: an RFC 3339 wall-clock reading with no offset. */
export type TimestampNTZ = string & { readonly [timestampBrand]: "TIMESTAMP_NTZ" };
/** `TIMESTAMP_LTZ` text: one RFC 3339 instant, rendered in UTC. */
export type TimestampLTZ = string & { readonly [timestampBrand]: "TIMESTAMP_LTZ" };
/** `TIMESTAMP_TZ` text: one RFC 3339 instant in the writer's offset. */
export type TimestampTZ = string & { readonly [timestampBrand]: "TIMESTAMP_TZ" };

/**
 * A Zod-style namespace, named structurally so this SDK never depends on Zod.
 *
 * Zod's `meta` and `refine` both return the string schema they are called on,
 * so a field built from it has the type `meta` returns.
 */
export interface StringSchemaFactory {
  string(): { meta(meta: Record<string, unknown>): unknown };
}

/** The string schema type a {@link StringSchemaFactory} builds. */
export type StringSchemaOf<Z extends StringSchemaFactory> = ReturnType<ReturnType<Z["string"]>["meta"]>;

/**
 * One Wyrd timestamp type: its name, its JSON Schema format, and the checks
 * that make a text a value of it.
 */
export interface WyrdTimestampType<T extends string> {
  /** `TIMESTAMP_NTZ`, `TIMESTAMP_LTZ`, or `TIMESTAMP_TZ`. */
  readonly name: string;
  /** The JSON Schema `format` that declares a column of this type. */
  readonly format: string;
  /**
   * Check `text` and return its canonical text.
   *
   * The text is parsed by the same Rust parser an insert uses, so a value this
   * accepts is one Bifrost accepts.
   *
   * @throws TypeError when the text is not this type: an offset for
   * `TIMESTAMP_NTZ`, no offset for the others, or not RFC 3339.
   */
  parse(text: string): T;
  /**
   * A string schema for a field of this type, built with the caller's Zod.
   *
   * It carries this type's format, so a table declared from it registers this
   * column type, and it accepts only text {@link WyrdTimestampType.parse}
   * accepts.
   */
  schema<Z extends StringSchemaFactory>(z: Z): StringSchemaOf<Z>;
}

/**
 * Build one Wyrd timestamp type from its name.
 *
 * The format, the check, and the canonical text all come from the Rust owner,
 * so the three types restate nothing.
 */
function wyrdTimestamp<T extends string>(name: string): WyrdTimestampType<T> {
  const format = timestampFormat(name) as string;
  const accepts = (text: string): boolean => timestampText(name, text) != null;
  return {
    name,
    format,
    parse(text: string): T {
      const canonical = timestampText(name, text);
      if (canonical == null) {
        throw new TypeError(`${name} does not accept ${JSON.stringify(text)}`);
      }
      return canonical as T;
    },
    schema<Z extends StringSchemaFactory>(z: Z): StringSchemaOf<Z> {
      const field = z.string().meta({ format }) as {
        refine(check: (value: string) => boolean, message: string): StringSchemaOf<Z>;
      };
      return field.refine(accepts, `not a ${name}`);
    },
  };
}

/** `TIMESTAMP_NTZ`: a wall-clock reading with no instant. */
export const TimestampNTZ = wyrdTimestamp<TimestampNTZ>("TIMESTAMP_NTZ");
/** `TIMESTAMP_LTZ`: one instant. */
export const TimestampLTZ = wyrdTimestamp<TimestampLTZ>("TIMESTAMP_LTZ");
/** `TIMESTAMP_TZ`: one instant plus the writer's wall-clock reading. */
export const TimestampTZ = wyrdTimestamp<TimestampTZ>("TIMESTAMP_TZ");

/**
 * One stored timestamp cell as its Wyrd timestamp type's text.
 *
 * Apache Arrow hands a microsecond timestamp over as fractional milliseconds,
 * which round back to the exact microseconds; a `TIMESTAMP_TZ` cell is its
 * `{utc, local}` struct. Rust renders the text.
 */
function timestampValue(kind: string, value: unknown): unknown {
  if (value === null || value === undefined) {
    return value;
  }
  const micros = (millis: unknown): number => Math.round((millis as number) * 1000);
  const stored = value as { utc: unknown; local: unknown };
  const text =
    typeof value === "number"
      ? storedTimestampText(kind, micros(value))
      : storedTimestampText(kind, micros(stored.utc), micros(stored.local));
  if (text == null) {
    throw new TypeError(`stored ${kind} value is out of range`);
  }
  return text;
}

/** The Arrow extension name every Variant column carries. */
const VARIANT_EXTENSION = "arrow.parquet.variant";

/**
 * Project one row value onto its native JavaScript value.
 *
 * A Variant cell decodes through the shared Rust owner (objects become plain
 * objects, arrays arrays, and an integer outside the safe range a `bigint`),
 * a Struct becomes a plain object, a List an array, and a Map an object keyed
 * by its entry keys, recursively. Every scalar stays as Apache Arrow produced
 * it, so 64-bit integers are `bigint`.
 */
function nativeValue(field: Field, value: unknown): unknown {
  if (value === null || value === undefined) {
    return value;
  }
  if (field.metadata.get("ARROW:extension:name") === VARIANT_EXTENSION) {
    const cell = value as { metadata: Uint8Array; value: Uint8Array };
    return variantToValue(cell.metadata, cell.value);
  }
  const children = field.type.children as Field[] | null;
  if (DataType.isStruct(field.type)) {
    const struct = value as Record<string, unknown>;
    return Object.fromEntries((children ?? []).map((child) => [child.name, nativeValue(child, struct[child.name])]));
  }
  if (DataType.isList(field.type)) {
    return Array.from(value as Iterable<unknown>, (item) => nativeValue(children?.[0] as Field, item));
  }
  if (DataType.isMap(field.type)) {
    const entry = children?.[0]?.type.children as Field[];
    return Object.fromEntries(
      Array.from(value as Iterable<[unknown, unknown]>, ([key, item]) => [
        String(key),
        nativeValue(entry[1] as Field, item),
      ]),
    );
  }
  return value;
}

/**
 * Arrow batches from one query, converted on demand.
 *
 * Collected by draining {@link Bifrost.stream}, so a collected result and a
 * streamed one are the same rows read the same way — only the batches are
 * retained rather than yielded.
 */
export class QueryResult {
  readonly #batches: readonly RecordBatch[];
  readonly #terminal: QueryTerminal;
  readonly #schema: Schema;

  /**
   * Hold one completed query's batches; {@link Bifrost.sql} builds these.
   *
   * @param batches - Every batch the query produced, in arrival order.
   * @param terminal - The validated terminal frame.
   * @param schema - The server-supplied result schema.
   */
  constructor(batches: readonly RecordBatch[], terminal: QueryTerminal, schema: Schema) {
    this.#batches = batches;
    this.#terminal = terminal;
    this.#schema = schema;
  }

  /** The server-supplied result schema, present even with no batches. */
  get schema(): Schema {
    return this.#schema;
  }

  /** Every batch the query produced, in arrival order. */
  get batches(): readonly RecordBatch[] {
    return this.#batches;
  }

  /** The validated terminal frame the server closed the stream with. */
  get terminal(): QueryTerminal {
    return this.#terminal;
  }

  /** Total rows across every batch. */
  get numRows(): number {
    return this.#batches.reduce((total, batch) => total + batch.numRows, 0);
  }

  /**
   * The whole result as one Apache Arrow `Table`.
   *
   * A view over the batches this result already holds, under the schema the
   * server sent — no copy, no re-decode, and no second schema mapping — so a
   * caller reaching for columns, `toArray`, or `get` uses the same Arrow
   * implementation the batches were decoded with, and a zero-row result still
   * reports its selected fields.
   *
   * @returns The batches as one Arrow `Table`.
   */
  toArrow(): Table {
    return new Table(this.#schema, [...this.#batches]);
  }

  /**
   * The whole result encoded as one Arrow IPC stream.
   *
   * The handoff format for anything outside this process — a file, another
   * Arrow runtime, a worker — and the exact bytes {@link QueryResult.toArrow}
   * represents, because both are built from the same retained batches.
   *
   * @returns One Arrow IPC stream.
   */
  toBytes(): Uint8Array {
    return tableToIPC(this.toArrow(), "stream");
  }
}

/**
 * The one Bifrost client: query any authorized table, write to the active one.
 *
 * Rows are batched, so a write is durable only once {@link Bifrost.flush} or
 * {@link Bifrost.shutdown} resolves. `insert` is synchronous because enqueueing
 * is a bounded, non-blocking operation that propagates queue-full to the
 * caller; the drains and reads are async because they wait on the server.
 */
export class Bifrost {
  readonly #native: NativeBifrost;

  private constructor(native: NativeBifrost) {
    this.#native = native;
  }

  /**
   * Connect one client, optionally already bound to a write target.
   *
   * Connecting performs IO, so this is a static factory rather than a
   * constructor.
   *
   * @param options - `client` to read and write as, possibly delegated;
   * omitted, the ambient client ({@link WyrdClient.connect} with no options)
   * is used. `table` binds the write target. `clientByteLimitBytes` overrides
   * the handle-wide ingestion byte budget (256 MiB by default).
   * @returns The connected client.
   * @throws {@link WyrdError}: `WYRD_CLIENT_401_NO_CREDENTIALS` when no
   * credential resolves, `WYRD_CLIENT_400_CONFIG_INVALID` for a byte budget
   * too small to seal one message, or the transport error when the ingest
   * channel cannot be dialed.
   */
  static async connect(
    options: ClientOptions & { readonly table?: TableConfig; readonly clientByteLimitBytes?: number } = {},
  ): Promise<Bifrost> {
    const connection = await wyrdClientNative(clientOf(options)).connectBifrost(
      options.table?.native,
      options.clientByteLimitBytes,
    );
    return new Bifrost(nativeHandle(connection.bifrost, connection.error));
  }

  /**
   * Create the active table.
   *
   * @returns `created`, or `already_exists` for an identical registration.
   * @throws {@link WyrdError} with no active table, for a fingerprint or
   * compaction conflict, or for a transport or authorization failure.
   */
  async register(): Promise<"created" | "already_exists"> {
    return lifecycleValue<"created" | "already_exists">(await this.#native.register());
  }

  /**
   * Bind `table` as the write target, returning the previous binding.
   *
   * The previous table's producer stays pooled, so its buffered rows still
   * flush; a swap loses nothing.
   *
   * @param table - The new write target.
   * @returns The previous binding, or undefined when there was none.
   * @throws {@link WyrdError} only for a config this SDK did not build.
   */
  useTable(table: TableConfig): TableConfig | undefined {
    const previous = this.#native.useTable(table.native);
    return previous === null || previous === undefined ? undefined : TableConfig.fromNative(previous);
  }

  /**
   * Bind an already-registered table by name, describing it first.
   *
   * @param table - The table's `namespace.name`.
   * @throws {@link WyrdError} when the table is unknown or unauthorized, or
   * for a transport failure.
   */
  async useTableByName(table: string): Promise<void> {
    lifecycleValue<null>(await this.#native.useTableByName(table));
  }

  /** The active write binding, if any. */
  get table(): TableConfig | undefined {
    const native = this.#native.table;
    return native === null || native === undefined ? undefined : TableConfig.fromNative(native);
  }

  /**
   * Enqueue one row into the active table.
   *
   * Synchronous and non-blocking; durable after {@link Bifrost.flush}. A
   * saturated queue throws the stable refusal rather than dropping the row.
   *
   * @param row - One row object matching the active table's columns.
   * @param correlation - Optional `subjectCardUid` and `runId` stamped on the row.
   * @throws {@link WyrdError} with no active table, for a malformed
   * `subjectCardUid`, or when the queue is full.
   */
  insert(row: Readonly<Record<string, unknown>>, correlation: Correlation = {}): void {
    lifecycleValue<null>(this.#native.insert(JSON.stringify(row), correlation.subjectCardUid, correlation.runId));
  }

  /**
   * Write one already-built Arrow batch to `table` and await durability.
   *
   * The precision write door, beside {@link Bifrost.insert}: it names its
   * destination instead of using the active binding, carries correlation as
   * ordinary columns, and is durable when it resolves, so no flush follows it.
   * Build the batch against {@link TableConfig.schema} from
   * `describeTableConfig`. Columns match the table's declared columns by name,
   * in any order; the server judges every column's type and refuses a stale
   * declaration.
   *
   * @param table - The destination's `namespace.name`.
   * @param batch - One Arrow batch matching the table's declared fields.
   * @throws {@link WyrdError} for a batch the table refuses, or for a
   * transport or authorization failure.
   */
  async writeBatch(table: string, batch: RecordBatch): Promise<void> {
    const ipc = tableToIPC(new Table(batch), "stream");
    lifecycleValue<null>(await this.#native.writeBatch(table, Buffer.from(ipc)));
  }

  /**
   * Flush every pooled producer and await each durable acknowledgement.
   *
   * @throws {@link WyrdError} for the first producer or sink failure.
   */
  async flush(): Promise<void> {
    lifecycleValue<null>(await this.#native.flush());
  }

  /**
   * Drain every producer and stop its background task.
   *
   * @throws {@link WyrdError} for the first producer or sink failure.
   */
  async shutdown(): Promise<void> {
    lifecycleValue<null>(await this.#native.shutdown());
  }

  /**
   * Run one SQL SELECT over any authorized table and collect every batch.
   *
   * Drains {@link Bifrost.stream}, so the two cannot disagree about the rows a
   * query returns or about the terminal frame each requires. `params` bind
   * the `$1..$n` placeholders in order and are never interpolated into SQL.
   *
   * @param query - One SELECT statement.
   * @param params - Values bound to `$1..$n`, in order.
   * @returns Every batch, the terminal frame, and the result schema.
   * @throws {@link WyrdError} for an invalid or refused query, a transport
   * failure, or a failed query; {@link IncompleteQueryStreamError} when the
   * stream ends without its terminal.
   */
  async sql(query: string, params?: readonly QueryParam[]): Promise<QueryResult>;
  /**
   * Run one SQL SELECT and return each row parsed by `rows`.
   *
   * A purely local projection over the completed result: the query, its
   * authorization, its limits, and its terminal are the same ones raw
   * {@link Bifrost.sql} runs. The schema never reaches the server and says
   * nothing about the table's stored layout. Every cell reaches `rows` as its
   * native value: a Struct is a plain object, a List an array, a Map an
   * object, a Variant its decoded JSON value, and a 64-bit integer a
   * `bigint`. A top-level timestamp column's cell is its Wyrd timestamp
   * type's text: `TIMESTAMP_NTZ` with no offset, `TIMESTAMP_LTZ` in UTC, and
   * `TIMESTAMP_TZ` in the writer's offset.
   *
   * @param query - One SELECT statement.
   * @param params - Values bound to `$1..$n`, in order.
   * @param rows - Parses one row object, such as a Zod schema.
   * @returns Every row, parsed.
   * @throws whatever `rows.parse` throws for the first row it rejects, so a
   * partially valid result is never returned as success, and the errors of
   * the raw form.
   */
  async sql<T>(query: string, params: readonly QueryParam[], rows: RowSchema<T>): Promise<T[]>;
  async sql<T>(query: string, params?: readonly QueryParam[], rows?: RowSchema<T>): Promise<QueryResult | T[]> {
    const stream = await this.stream(query, params);
    const batches: RecordBatch[] = [];
    for await (const batch of stream) {
      batches.push(batch);
    }
    const terminal = stream.terminal;
    const schema = stream.schema;
    if (terminal === undefined || schema === undefined) {
      throw new IncompleteQueryStreamError(
        502,
        "Query stream incomplete",
        "query stream completed without terminal metadata",
      );
    }
    const result = new QueryResult(batches, terminal, schema);
    if (rows === undefined) {
      return result;
    }
    const kinds = stream.timestampKinds;
    return result
      .toArrow()
      .toArray()
      .map((row: { toJSON(): Record<string, unknown> }) => {
        const values = row.toJSON();
        for (const field of schema.fields) {
          const kind = kinds[field.name];
          values[field.name] =
            kind === undefined ? nativeValue(field, values[field.name]) : timestampValue(kind, values[field.name]);
        }
        return rows.parse(values);
      });
  }

  /**
   * Run one SQL SELECT and iterate its batches as they arrive.
   *
   * @param query - One SELECT statement.
   * @param params - Values bound to `$1..$n`, in order.
   * @param options - `deadlineMs`, the query deadline from 1 to 4294967295
   * milliseconds; omitted, the server's default deadline applies. `profile`
   * requests the executed profile on the terminal and records it in query
   * history for {@link Bifrost.profile}. `rowLimit`, from 1 to 4294967295,
   * makes the server produce at most that many rows, applied as the
   * statement's outermost `LIMIT`; a result of exactly that many rows may
   * have had more. `signal` stops a query still
   * starting by closing its request. Once the stream is returned, close it
   * with `return()`.
   * @returns The running stream.
   * @throws {@link WyrdError} for an invalid request, a refused or
   * unauthorized query, or a transport failure when the query starts; later
   * failures throw during iteration. The signal's reason once it aborts
   * before the stream starts.
   */
  async stream(
    query: string,
    params?: readonly QueryParam[],
    options: {
      readonly deadlineMs?: number;
      readonly profile?: boolean;
      readonly rowLimit?: number;
      readonly signal?: AbortSignal;
    } = {},
  ): Promise<BifrostQueryStream> {
    const start = await abortable(options.signal, (abort) =>
      this.#native.query(
        {
          sql: query,
          deadlineMs: options.deadlineMs,
          profile: options.profile,
          rowLimit: options.rowLimit,
          params: params?.map((value) => {
            switch (typeof value) {
              case "boolean":
                return { kind: "boolean", bool: value };
              case "number":
                return { kind: "number", number: value };
              case "string":
                return { kind: "string", string: value };
              default:
                return { kind: value === null ? "null" : typeof value };
            }
          }),
        },
        abort,
      ),
    );
    const error = projectedError(start);
    if (error !== undefined) {
      throw error;
    }
    const native = start.takeStream();
    if (native === null || native === undefined) {
      throw new IncompleteQueryStreamError(
        502,
        "Query stream incomplete",
        "native query startup returned neither a stream nor structured error",
      );
    }
    return BifrostQueryStream.fromNative(native);
  }

  /** Number of distinct table producers currently pooled. */
  get producerCount(): number {
    return this.#native.producerCount;
  }

  /**
   * List active queries visible to the authenticated tenant.
   *
   * @returns Every active query.
   * @throws {@link WyrdError} for a transport or authorization failure.
   */
  async running(): Promise<RunningQuery[]> {
    return lifecycleValue<RunningQuerySummary[]>(await this.#native.running()).map(runningQuery);
  }

  /**
   * Return one active query by its canonical request ID.
   *
   * @param requestId - The query's {@link BifrostQueryStream.requestId}.
   * @returns The query's lifecycle state and progress.
   * @throws {@link WyrdError} for a malformed ID, an unknown query, or a
   * transport or authorization failure.
   */
  async status(requestId: string): Promise<RunningQuery> {
    return runningQuery(lifecycleValue<RunningQuerySummary>(await this.#native.status(requestId)));
  }

  /**
   * Reopen one profiled query's executed profile from query history.
   *
   * Reopening never reruns the query. Only the query's creator or a holder
   * of `audit:read` may reopen it, and only while still holding read access
   * to everything the query read.
   *
   * @param requestId - The profiled query's {@link BifrostQueryStream.requestId}.
   * @returns The recorded profile and when it was recorded.
   * @throws {@link WyrdError} for a malformed ID, a profile that was never
   * recorded or has expired, a refused reader, or a transport failure.
   */
  async profile(requestId: string): Promise<QueryProfileHistoryEntry> {
    return lifecycleValue<QueryProfileHistoryEntry>(await this.#native.profile(requestId));
  }

  /**
   * Request server-side cancellation without closing a local stream.
   *
   * @param requestId - The query's {@link BifrostQueryStream.requestId}.
   * @returns Whether cancellation started.
   * @throws {@link WyrdError} for a malformed ID, an unknown query, or a
   * transport or authorization failure.
   */
  async cancel(requestId: string): Promise<CancelRunningQueryResult> {
    const wire = lifecycleValue<CancelRunningQueryResponse>(await this.#native.cancel(requestId));
    return {
      requestId: wire.request_id,
      cancellationStarted: wire.cancellation_started,
    };
  }

  /**
   * Read one trace's span tree plus each trace linking directly to it.
   *
   * Spans come back deduplicated, ordered by start time, then trace id, then
   * span id. A trace no span names reads as an empty array.
   *
   * @param traceId - The 32-character lowercase hex W3C trace id.
   * @returns The canonical span records.
   * @throws {@link WyrdError} `WYRD_SPEC_400_VALIDATION` for a malformed or
   * all-zero id, before any request; otherwise a query, authorization, or
   * transport failure.
   */
  async traceTimeline(traceId: string): Promise<SpanRecord[]> {
    return lifecycleValue<SpanRecord[]>(await this.#native.traceTimeline(traceId));
  }

  /**
   * List the compact entries of every table the caller may read, or one
   * bounded page of them.
   *
   * Visible built-in tables and the tenant's own, without schemas; call
   * {@link Bifrost.describeTable} for one table's schema when it is needed.
   *
   * @param query - Omitted, every table. Otherwise one page in byte order of
   * the fully qualified name `<namespace>.<name>`: at most `limit` entries
   * (1 to 500, default 500) whose name starts with `prefix` and sorts after
   * `after`. Pass the last name received as `after` for the next page.
   * @returns The server's authorized table entries.
   * @throws {@link WyrdError} when the principal lacks `bifrost_table:read`,
   * for a limit outside 1 to 500, or for a transport failure.
   */
  async listTables(query?: ListTablesQuery): Promise<TableEntry[]> {
    return lifecycleValue<TableEntry[]>(await this.#native.listTables(query && JSON.stringify(query)));
  }

  /**
   * Describe one registered table's stored physical schema.
   *
   * @param namespace - The table's namespace, such as `bifrost.datasets`.
   * @param name - The table's name within `namespace`.
   * @returns The server's projection of the stored schema.
   * @throws {@link WyrdError} when the table is unknown or unauthorized, or
   * for a transport failure.
   */
  async describeTable(namespace: string, name: string): Promise<TableDescription> {
    return tableDescription(await this.#native.describeTable(namespace, name));
  }

  /**
   * Check one `WHERE` predicate over a table without running a query.
   *
   * Only the table's columns, literals, comparisons, `AND`/`OR`/`NOT`,
   * `IS [NOT] NULL`, `IN`, `BETWEEN`, `LIKE`, and `ILIKE` are allowed, up to
   * 8 KiB.
   *
   * @param namespace - The table's namespace, such as `bifrost.logs`.
   * @param name - The table's name within `namespace`, such as `records`.
   * @param expression - The predicate without the `WHERE` keyword.
   * @returns The normalized predicate; `""` for a blank one.
   * @throws {@link WyrdError} `WYRD_VALA_400_QUERY_INVALID_SQL` for a predicate
   * outside the grammar or the table's columns, `WYRD_VALA_403_QUERY_FORBIDDEN`
   * for a table the caller may not query, or a not-found, authorization, or
   * transport failure.
   */
  async validatePredicate(namespace: string, name: string, expression: string): Promise<string> {
    return lifecycleValue<string>(await this.#native.validatePredicate(namespace, name, expression));
  }

  /**
   * Edit one registered table's layout or custom columns.
   *
   * @param namespace - The table's namespace, such as `bifrost.datasets`.
   * @param name - The table's name within `namespace`.
   * @param alteration - The edit and the table version it was built from.
   * @returns The server's projection of the committed table version.
   * @throws {@link WyrdError} when the edit is invalid, the table moved past
   * `expected_table_version`, the table is unknown or unauthorized, or for a
   * transport failure.
   */
  async alterTable(namespace: string, name: string, alteration: TableAlteration): Promise<TableDescription> {
    const request: AlterTableRequestWire = {
      ...alteration,
      expected_table_version: String(alteration.expected_table_version),
    };
    return tableDescription(await this.#native.alterTable(namespace, name, JSON.stringify(request)));
  }
}

/** Machine-readable result of a published hydration. */
export interface PullSummary {
  readonly root: CardRef;
  readonly destination: string;
  readonly mode: "complete" | "metadata";
  readonly card_count: number;
  readonly artifact_count: number;
  readonly downloaded_artifact_count: number;
}

/** Card references cross the native boundary as text or serialized JSON. */
function cardRefText(ref: CardRef | string): string {
  return typeof ref === "string" ? ref : JSON.stringify(ref);
}

/** Reads a {@link WyrdClient}'s native handle for the surfaces that call the server. */
let wyrdClientNative: (client: WyrdClient) => NativeWyrdClient;

/**
 * The one identity option every server-facing surface takes.
 *
 * The server URL, credential, and gRPC URL are {@link WyrdClient.connect}
 * options only; every other surface takes the client built from them.
 */
export interface ClientOptions {
  /**
   * Client to call the server as; omitted, the ambient client
   * ({@link WyrdClient.connect} with no options) is resolved.
   */
  readonly client?: WyrdClient;
}

/** The caller's client, or the ambient one. */
function clientOf(options: ClientOptions): WyrdClient {
  return options.client ?? WyrdClient.connect();
}

/**
 * Authenticated Wyrd client over the shared Rust `WyrdClient`.
 *
 * Token exchange, caching, and renewal run in Rust; failures throw a
 * structured {@link WyrdError}.
 */
export class WyrdClient {
  readonly #native: NativeWyrdClient;

  static {
    wyrdClientNative = (client) => client.#native;
  }

  private constructor(native: NativeWyrdClient) {
    this.#native = native;
  }

  /** @internal Wrap a native client another handle resolved, such as a state's. */
  static fromNative(native: NativeWyrdClient): WyrdClient {
    return new WyrdClient(native);
  }

  /**
   * Build a client without performing IO.
   *
   * Omitted options resolve from the environment, then the saved
   * `wyrd auth login` for this server (the one for `WYRD_TENANT` when set,
   * otherwise the newest), then
   * `~/.config/wyrd/credentials.toml`.
   *
   * @param options - `serverUrl`, the Wyrd server's HTTP base URL (else
   * `WYRD_SERVER_URL`). `credential`, an API key (`wyrd_sk_…`), which is
   * exchanged for an access token, or an access token, which is presented
   * as-is (else `WYRD_ACCESS_TOKEN`, then `WYRD_WORKLOAD_TOKEN` with its
   * tenant, then `WYRD_API_KEY`, then a saved login). `grpcUrl`, the Bifrost
   * ingest endpoint (else `WYRD_GRPC_URL`, else the server's host on port
   * `50051`). `workloadUid`, the exact Service Card UID the client
   * runs as, as {@link WyrdClient.forWorkload} selects it (else
   * `WYRD_WORKLOAD_UID`, else rootless work).
   * @returns The client.
   * @throws {@link WyrdError}: `WYRD_CLIENT_401_NO_CREDENTIALS` when no
   * credential resolves, `WYRD_CLIENT_401_SAVED_LOGIN_UNUSABLE` when a
   * `WYRD_TENANT` matches none of this server's saved logins or a saved login
   * cannot be used, and `WYRD_SPEC_400_VALIDATION` when `workloadUid` is not
   * a UUIDv7.
   */
  static connect(
    options: {
      readonly serverUrl?: string;
      readonly credential?: string;
      readonly grpcUrl?: string;
      readonly workloadUid?: string;
    } = {},
  ): WyrdClient {
    const result = connectWyrdClient(options.serverUrl, options.credential, options.grpcUrl, options.workloadUid);
    return new WyrdClient(nativeHandle(result.client, result.error));
  }

  /**
   * Build a client that acts as one forwarded browser session, without IO.
   *
   * For a server-side web host, such as the Wyrd UI's server, serving a
   * browser signed in through Wyrd's Rust-owned browser sessions. Each request
   * presents the browser's tenant session cookie and the public origin it was
   * issued at; nothing is minted, cached, or renewed, and no ambient
   * credential is consulted. The client reaches the tenant `/v1` HTTP
   * surface only, so Cards, Bifrost queries, and verification reads work,
   * while gRPC ingest, MCP, and {@link WyrdClient.accessToken} refuse it.
   * Never construct one in browser code: the cookie is the browser's
   * credential and must not leave the server.
   *
   * @param options - `serverUrl`, the Wyrd server's HTTP base URL; `cookie`,
   * the single `wyrd_session_<tenant>=<value>` cookie pair; `origin`, the
   * browser-facing origin the session was issued at.
   * @returns The client.
   * @throws {@link WyrdError} `WYRD_CLIENT_400_CONFIG_INVALID` for a malformed
   * cookie, origin, or server URL.
   */
  static forBrowserSession(options: {
    readonly serverUrl: string;
    readonly cookie: string;
    readonly origin: string;
  }): WyrdClient {
    const result = connectBrowserSessionClient(options.serverUrl, options.cookie, options.origin);
    return new WyrdClient(nativeHandle(result.client, result.error));
  }

  /** The effective HTTP server URL this client sends requests to. */
  get serverUrl(): string {
    return this.#native.serverUrl;
  }

  /**
   * The effective gRPC endpoint: the explicit `grpcUrl` when one was given,
   * else the server URL's scheme and host on the public gRPC port `50051`.
   */
  get grpcUrl(): string {
    return this.#native.grpcUrl;
  }

  /** The exact Service Card UID this client runs as, or `undefined` for rootless work. */
  get workloadUid(): string | undefined {
    return this.#native.workloadUid ?? undefined;
  }

  /** The deployment environment correlation tag requests carry, or `undefined`. */
  get deploymentEnvironment(): string | undefined {
    return this.#native.deploymentEnvironment ?? undefined;
  }

  /**
   * Return a client that runs as the exact Service root `workloadUid`.
   *
   * The returned client shares this client's credential and connection pools
   * but keeps its own token cache: an API key or workload token requests the
   * root in its exchange and every renewal, and every request carries it as
   * `x-wyrd-workload-uid`. No network call is made; the server validates the
   * root on first use.
   *
   * @param workloadUid - The exact Service Card UID to run as.
   * @returns The rooted client.
   * @throws {@link WyrdError}: `WYRD_SPEC_400_VALIDATION` when `workloadUid`
   * is not a UUIDv7.
   */
  forWorkload(workloadUid: string): WyrdClient {
    const result = this.#native.forWorkload(workloadUid);
    return new WyrdClient(nativeHandle(result.client, result.error));
  }

  /**
   * Return a current bearer for this client's credential.
   *
   * Hand it to a third-party client, such as an OpenAI SDK pointed at the
   * Gateway. The token is renewed in Rust when it nears expiry, so call this
   * again rather than holding the value.
   *
   * @returns The current bearer.
   * @throws {@link WyrdError} when the key exchange is refused or the server
   * is unreachable.
   */
  async accessToken(): Promise<string> {
    const result = await this.#native.accessToken();
    return nativeHandle(result.token, result.error);
  }

  /**
   * A `fetch` that authenticates every request to Wyrd as this client.
   *
   * Hand it to any client that takes a `fetch`: a provider SDK pointed at the
   * gateway, `new OpenAI({ baseURL, apiKey: "wyrd", fetch: wyrd.httpAuth })`,
   * or an MCP transport against `/mcp`. Each request drops `authorization`,
   * `x-api-key`, and `x-goog-api-key`, which on a client wired to Wyrd hold
   * only a placeholder provider key, and carries this client's current access
   * token as `X-Wyrd-Access-Token: Bearer <token>`, plus `x-wyrd-workload-uid`
   * when the client runs as a workload root. The token is read per request,
   * so a long-lived client keeps working after any one token expires.
   *
   * @returns The authenticating `fetch`; a request rejects with the client's
   * {@link WyrdError} when the credential is missing or refused.
   */
  get httpAuth(): typeof fetch {
    return async (input, init) => {
      const headers = new Headers(init?.headers ?? (input instanceof Request ? input.headers : undefined));
      for (const name of ["authorization", "x-api-key", "x-goog-api-key"]) headers.delete(name);
      headers.set("x-wyrd-access-token", `Bearer ${await this.accessToken()}`);
      const workloadUid = this.workloadUid;
      if (workloadUid !== undefined) headers.set("x-wyrd-workload-uid", workloadUid);
      return fetch(input, { ...init, headers });
    };
  }

  /**
   * Return a client that acts for the holder of `subjectToken` (RFC 8693).
   *
   * This client's credential is the actor. The issued token's subject is the
   * inbound principal, its actor is this client, and its permissions are the
   * intersection of both. The first exchange runs here; the returned client
   * re-exchanges before expiry.
   *
   * @param subjectToken - The inbound principal's bearer.
   * @param options - `audience`, the service the token is bound to;
   * `bifrost` by default.
   * @returns The delegated client.
   * @throws {@link WyrdError}: `WYRD_SPEC_400_VALIDATION` for an unknown
   * audience, else the server's exchange refusal or a transport failure.
   */
  async onBehalfOf(subjectToken: string, options: { readonly audience?: TokenAudience } = {}): Promise<WyrdClient> {
    const result = await this.#native.onBehalfOf(subjectToken, options.audience ?? "bifrost");
    return new WyrdClient(nativeHandle(result.client, result.error));
  }

  /** Experiment tracking as this client; nothing is sent until the first tracking call. */
  get experiments(): Experiments {
    return new Experiments(this.#native.experiments(), this);
  }
}

/**
 * Tenant-scoped Card registry client over the shared Rust `Cards` handle.
 *
 * Registration, reads, hydration, and deletion run in Rust; failures throw
 * a structured {@link WyrdError}.
 */
export class Cards {
  readonly #native: NativeCards;

  private constructor(native: NativeCards) {
    this.#native = native;
  }

  /**
   * Connect a registry client, completing any credential exchange the client
   * requires before resolving. A presented-as-is bearer or fresh cached token
   * is reused without a request, so a later call may still be refused.
   *
   * @param options - `client` to call the registry as; omitted, the ambient
   * client is resolved.
   * @returns The registry client.
   * @throws {@link WyrdError} when the ambient client cannot be resolved or a
   * required credential exchange is refused or unreachable.
   */
  static async connect(options: ClientOptions = {}): Promise<Cards> {
    const connection = await wyrdClientNative(clientOf(options)).cards();
    return new Cards(nativeHandle(connection.handle, connection.error));
  }

  /**
   * Load a Card file or a bundle directory and declare it as one composite.
   *
   * @param path - A Card file, or a directory of Card files.
   * @returns The graph root and each Card's dependency-first outcome.
   * @throws {@link WyrdError} for a file that does not load or validate, or
   * the registry's refusal.
   */
  async declareFromPath(path: string): Promise<DeclarationReceipt> {
    return lifecycleValue<DeclarationReceipt>(await this.#native.declareFromPath(path));
  }

  /**
   * Declare a Card file, a bundle directory, or an authored Card and every
   * Card it references as one composite, publishing each local Artifact
   * first; an authored Card declares exactly as its equivalent files would.
   *
   * @param root - A Card file or directory, loaded as
   * {@link Cards.declareFromPath} loads it, or the root Card from
   * the `verify` namespace, copied as it is now.
   * @returns The graph root and each Card's dependency-first outcome.
   * @throws {@link WyrdError} for a file that does not load or validate, from
   * the shared validation, such as `WYRD_LOADER_400_INVALID_ENVELOPE`, or the
   * registry's refusal.
   */
  async declare(root: string | AuthoredCard): Promise<DeclarationReceipt> {
    if (typeof root === "string") {
      return this.declareFromPath(root);
    }
    return lifecycleValue<DeclarationReceipt>(await this.#native.declare(authoredOf(root)));
  }

  /**
   * Publish one file or directory as an Artifact Card.
   *
   * A file keeps its basename; a directory keeps every regular file at its
   * relative path, byte for byte; nothing is parsed or added.
   *
   * @param source - The regular file or directory to publish.
   * @param options - The Card `metadata` (name, version, bump), the
   * Artifact `spec` (defaults to `{ artifact_kind: "file" }`).
   * @returns The exact Active reference, carrying its `uid`.
   * @throws {@link WyrdError} for a blank kind, an invalid source, a symlink,
   * or the registry's refusal.
   */
  async uploadArtifact(
    source: string,
    options: {
      readonly metadata: Metadata;
      readonly spec?: ArtifactSpec;
    },
  ): Promise<CardRef> {
    const spec: ArtifactSpec = options.spec ?? { artifact_kind: "file" };
    return lifecycleValue<CardRef>(
      await this.#native.uploadArtifact(source, JSON.stringify(options.metadata), JSON.stringify(spec)),
    );
  }

  /**
   * List the files one declared Card holds, from the server inventory.
   *
   * @param ref - A Card reference, or its text form.
   * @returns Each file's path, size, base64 SHA-256, and content type.
   * @throws {@link WyrdError} for a malformed reference, an unknown Card, or
   * a transport or authorization failure.
   */
  async listArtifacts(ref: CardRef | string): Promise<ArtifactInventoryResponse> {
    return lifecycleValue<ArtifactInventoryResponse>(await this.#native.listArtifacts(cardRefText(ref)));
  }

  /**
   * Fetch one declared Card envelope by exact reference, without artifacts.
   *
   * The envelope is discriminated by `kind`: `spec` and `status` are typed for
   * Data, Model, Artifact, Experiment, Prompt, Agent, Mcp, Service, Audit,
   * Verifier, Trigger, Operator, and Repository Cards, including a Drift
   * Verifier's `status.verification.baseline` state and a Repository's
   * `status.repository` selection. Other kinds return
   * {@link RegisteredUntypedCard}, whose `spec` is a plain record.
   *
   * @param ref - A Card reference, or its `Kind/name@version[#uid]` text.
   * @returns The declared envelope.
   * @throws {@link WyrdError} for a malformed reference, an unknown Card, or
   * a transport or authorization failure.
   */
  async get(ref: CardRef | string): Promise<RegisteredCard> {
    return lifecycleValue<RegisteredCard>(await this.#native.get(cardRefText(ref)));
  }

  /**
   * Count the Card versions the caller may read, per kind, with the newest
   * registrations.
   *
   * @returns Counts in the server's display order (Verifier, Service, Agent,
   * Prompt, Model, Data, then any other kind) and the newest registrations,
   * newest first; both cover exactly the versions `list` returns.
   * @throws {@link WyrdError}: `WYRD_PERMISSION_403_DENIED_RBAC` when the
   * caller holds no Card read grant, else a transport failure.
   */
  async inventory(): Promise<CardInventoryResponse> {
    return lifecycleValue<CardInventoryResponse>(await this.#native.inventory());
  }

  /**
   * Read many Cards by exact ref or UID in one request.
   *
   * @param request - Up to 1000 `refs` and `uids` together; `include_spec`
   * adds each stored spec, `include_inbound` the first 50 readable Cards
   * referencing each, with `more_inbound` when there are more.
   * @returns Every live Card named that the caller may read, once, ordered by
   * kind, name and version; absent, deleted and hidden Cards are omitted.
   * @throws {@link WyrdError}: `WYRD_REGISTRY_400_LIST_LIMIT_OUT_OF_RANGE`
   * above 1000 entries, `WYRD_PERMISSION_403_DENIED_RBAC` without Card read,
   * else a transport failure.
   */
  async lookup(request: CardLookupRequest): Promise<CardLookupResponse> {
    return lifecycleValue<CardLookupResponse>(await this.#native.lookup(JSON.stringify(request)));
  }

  /**
   * Resolve exact requirement and set references into a preview manifest.
   * @param request - Ordered sets and direct requirements to select.
   * @returns The complete server resolved selection.
   * @throws {@link WyrdError} when a dependency is unavailable or the request fails.
   */
  async resolveRequirements(request: RequirementSelection): Promise<RequirementManifest> {
    return lifecycleValue<RequirementManifest>(await this.#native.resolveRequirements(JSON.stringify(request)));
  }

  /** Read a permission scoped page of actual rule invocations. */
  async requirementHistory(request: RequirementHistoryRequest): Promise<RequirementHistoryPage> {
    return lifecycleValue<RequirementHistoryPage>(await this.#native.requirementHistory(JSON.stringify(request)));
  }

  /** Publish an operator configured protected Verifier. */
  async publishProtected(verifier: CardRef): Promise<void> {
    lifecycleValue<unknown>(await this.#native.changeProtected(JSON.stringify({ verifier }), true));
  }

  /** Revoke a protected Verifier publication. */
  async revokeProtected(verifier: CardRef): Promise<void> {
    lifecycleValue<unknown>(await this.#native.changeProtected(JSON.stringify({ verifier }), false));
  }

  /** Inspect a private root with explicit inspection authority. */
  async inspectProtected(verifier: CardRef): Promise<GetCardResponse> {
    return lifecycleValue<GetCardResponse>(await this.#native.inspectProtected(JSON.stringify({ verifier })));
  }

  /** Execute a published protected Verifier against inline evidence. */
  async executeProtected(request: ProtectedExecutionRequest): Promise<ProtectedExecutionReceipt> {
    return lifecycleValue<ProtectedExecutionReceipt>(await this.#native.executeProtected(JSON.stringify(request)));
  }

  /** Read an approved protected execution projection. */
  async protectedResult(executionId: string): Promise<ProtectedExecutionResult> {
    return lifecycleValue<ProtectedExecutionResult>(await this.#native.protectedResult(executionId));
  }

  /**
   * Read one page of the live, readable Cards related to one exact Card.
   *
   * @param request - The exact `card_ref`, `direction` (`inbound`: Cards
   * referencing it; `outbound`: Cards it references), optional `kinds`,
   * `include_spec`, `include_inbound` and the previous page's `cursor`.
   * @returns At most 50 related Cards by kind, name, version and UID, with
   * `next_cursor` for the rest; empty when `card_ref` is absent or unreadable.
   * @throws {@link WyrdError}: `WYRD_REGISTRY_400_INVALID_CARD_SPEC` for a
   * foreign cursor, `WYRD_PERMISSION_403_DENIED_RBAC` without Card read, else
   * a transport failure.
   */
  async related(request: RelatedCardsRequest): Promise<RelatedCardsResponse> {
    return lifecycleValue<RelatedCardsResponse>(await this.#native.related(JSON.stringify(request)));
  }

  /**
   * List one page of Repository families with their selected version,
   * `owner/name`, Verifier binding count and readiness.
   *
   * @param request - Optional text `query`, readiness `show`, one
   * `repository_id`, `reachable` only, page `limit` (1 to 200) and `cursor`.
   * @returns Declared families by name, then the undeclared repositories the
   * GitHub connection reaches when the caller may read it, with the total
   * across pages and `undeclared_included`.
   * @throws {@link WyrdError}: `WYRD_REGISTRY_400_LIST_LIMIT_OUT_OF_RANGE`
   * outside 1 to 200, `WYRD_REGISTRY_400_INVALID_CARD_SPEC` for a foreign
   * cursor, `WYRD_PERMISSION_403_DENIED_RBAC` without Card read, else a
   * transport failure.
   */
  async repositories(request: ListRepositoriesRequest = {}): Promise<ListRepositoriesResponse> {
    return lifecycleValue<ListRepositoriesResponse>(await this.#native.repositories(JSON.stringify(request)));
  }

  /**
   * List metadata-only Card summaries.
   *
   * @param request - Optional filters, page size, and cursor.
   * @param options - `signal` stops the list while its page is still
   * pending by closing its request.
   * @returns One page of summaries and the next page's cursor.
   * @throws {@link WyrdError} for a malformed filter or a transport or
   * authorization failure; the signal's reason once it aborts first.
   */
  async list(
    request: ListCardsRequest = {},
    options: { readonly signal?: AbortSignal } = {},
  ): Promise<ListCardsResponse> {
    return lifecycleValue<ListCardsResponse>(
      await abortable(options.signal, (abort) => this.#native.list(JSON.stringify(request), abort)),
    );
  }

  /**
   * Resolve the latest Active version of one named Card to its exact reference.
   *
   * @param kind - The Card kind, such as `Model`.
   * @param name - The Card name.
   * @returns The exact reference, carrying its `uid`.
   * @throws {@link WyrdError}: `WYRD_SPEC_400_VALIDATION` for a malformed
   * kind or name, else the registry's not-found or a transport or
   * authorization failure.
   */
  async resolveLatest(kind: string, name: string): Promise<CardRef> {
    return lifecycleValue<CardRef>(await this.#native.resolveLatest(kind, name));
  }

  /**
   * Pull a declared Card's reachable graph into a local bundle for
   * {@link WyrdState}.
   *
   * Publication is atomic: a failed pull leaves any prior bundle intact.
   *
   * @param ref - The root Card's reference, or its text form.
   * @param destination - The bundle directory to publish.
   * @param options - `metadataOnly` skips artifact payload downloads.
   * @returns What was published.
   * @throws {@link WyrdError} for a malformed reference, an unresolvable
   * graph, an invalid destination, or an artifact that cannot be downloaded
   * or verified.
   */
  async pull(
    ref: CardRef | string,
    destination: string,
    options: { readonly metadataOnly?: boolean } = {},
  ): Promise<PullSummary> {
    return lifecycleValue<PullSummary>(
      await this.#native.pull(cardRefText(ref), destination, options.metadataOnly ?? false),
    );
  }

  /**
   * Soft-delete one Card by exact reference.
   *
   * @param ref - A Card reference, or its text form.
   * @throws {@link WyrdError} for a malformed reference, an unknown Card, or
   * a transport or authorization failure.
   */
  async delete(ref: CardRef | string): Promise<void> {
    lifecycleValue<null>(await this.#native.delete(cardRefText(ref)));
  }
}

/** The provider an Operator connection authenticates to. */
export type OperatorProvider = OperatorConnectionView["provider"];

/**
 * Tenant-scoped Operator connection client over the shared Rust handle.
 *
 * The server encrypts each secret, authorizes and audits each request, and
 * returns only redacted metadata; failures throw a structured
 * {@link WyrdError}. Rotating a secret never requires a Card revision.
 */
export class OperatorConnections {
  readonly #native: NativeOperatorConnections;

  private constructor(native: NativeOperatorConnections) {
    this.#native = native;
  }

  /**
   * Connect an Operator connection client, completing any credential exchange the client
   * requires before resolving. A presented-as-is bearer or fresh cached token
   * is reused without a request, so a later call may still be refused.
   *
   * @param options - `client` to call the server as; omitted, the ambient
   * client is resolved.
   * @returns The connection client.
   * @throws {@link WyrdError} when the ambient client cannot be resolved or a
   * required credential exchange is refused or unreachable.
   */
  static async connect(options: ClientOptions = {}): Promise<OperatorConnections> {
    const connection = await wyrdClientNative(clientOf(options)).operatorConnections();
    return new OperatorConnections(nativeHandle(connection.handle, connection.error));
  }

  /**
   * Create one connection; requires `operators:write`.
   *
   * @param request - The provider config and its write-only secret.
   * @returns The connection's redacted view.
   * @throws {@link WyrdError} for a malformed request, a duplicate name, or
   * a transport or authorization failure.
   */
  async create(request: CreateOperatorConnectionRequest): Promise<OperatorConnectionView> {
    return lifecycleValue<OperatorConnectionView>(await this.#native.create(JSON.stringify(request)));
  }

  /**
   * List the caller tenant's connections; requires `operators:read`.
   *
   * @returns Every connection's redacted view.
   * @throws {@link WyrdError} for a transport or authorization failure.
   */
  async list(): Promise<readonly OperatorConnectionView[]> {
    return lifecycleValue<readonly OperatorConnectionView[]>(await this.#native.list());
  }

  /**
   * Read one connection; requires `operators:read`.
   *
   * @param connectionId - The connection's UUID.
   * @returns The connection's redacted view.
   * @throws {@link WyrdError} for a malformed ID, an unknown connection, or a
   * transport or authorization failure.
   */
  async get(connectionId: string): Promise<OperatorConnectionView> {
    return lifecycleValue<OperatorConnectionView>(await this.#native.get(connectionId));
  }

  /**
   * Update config, re-enable, or rotate the secret; requires `operators:write`.
   *
   * @param connectionId - The connection's UUID.
   * @param request - The fields to replace; omitted fields are preserved.
   * @returns The connection's redacted view.
   * @throws {@link WyrdError} for a malformed argument, an unknown
   * connection, a provider mismatch, or a transport or authorization failure.
   */
  async update(connectionId: string, request: UpdateOperatorConnectionRequest): Promise<OperatorConnectionView> {
    return lifecycleValue<OperatorConnectionView>(await this.#native.update(connectionId, JSON.stringify(request)));
  }

  /**
   * Disable one connection; requires `operators:write`.
   *
   * @param connectionId - The connection's UUID.
   * @returns The connection's redacted view.
   * @throws {@link WyrdError} for a malformed ID, an unknown connection, or a
   * transport or authorization failure.
   */
  async disable(connectionId: string): Promise<OperatorConnectionView> {
    return lifecycleValue<OperatorConnectionView>(await this.#native.disable(connectionId));
  }
}

/**
 * Saved queries, charts and dashboards over the shared Rust handle.
 *
 * The server versions every save as an immutable revision, authorizes and
 * audits each request, and runs every execution with the caller's own data
 * authority; a refusal or failure of one run is its `outcome`, while a refused
 * request throws a structured {@link WyrdError}.
 */
export class Analytics {
  readonly #native: NativeAnalytics;

  private constructor(native: NativeAnalytics) {
    this.#native = native;
  }

  /**
   * Connect an analytics client, completing any credential exchange the client
   * requires before resolving.
   *
   * @param options - `client` to call the server as; omitted, the ambient
   * client is resolved.
   * @returns The analytics client.
   * @throws {@link WyrdError} when the ambient client cannot be resolved or a
   * required credential exchange is refused or unreachable.
   */
  static async connect(options: ClientOptions = {}): Promise<Analytics> {
    const connection = await wyrdClientNative(clientOf(options)).analytics();
    return new Analytics(nativeHandle(connection.handle, connection.error));
  }

  /**
   * List one page of the assets the caller may read, most recently saved first.
   *
   * @param query - Optional kind, Service family and archived filters, and
   * `after`, the previous page's `next_cursor`.
   * @returns The page's readable asset summaries and, when more remain, `next_cursor`.
   * @throws {@link WyrdError} for a transport or authorization failure.
   */
  async list(query: ListAnalyticsAssetsQuery = {}): Promise<AnalyticsAssetList> {
    return lifecycleValue<AnalyticsAssetList>(await this.#native.list(JSON.stringify(query)));
  }

  /**
   * Save one new asset at revision 1.
   *
   * @param request - Title, definition and optional Service association.
   * @returns The saved asset.
   * @throws {@link WyrdError} for an invalid definition, an unreadable or
   * archived reference, or a transport or authorization failure.
   */
  async create(request: CreateAnalyticsAssetRequest): Promise<AnalyticsAsset> {
    return lifecycleValue<AnalyticsAsset>(await this.#native.create(JSON.stringify(request)));
  }

  /**
   * Read one asset at its current revision.
   *
   * @param id - The asset id.
   * @returns The asset.
   * @throws {@link WyrdError} `WYRD_ANALYTICS_404_ASSET_NOT_FOUND` when the
   * caller cannot read it.
   */
  async get(id: string): Promise<AnalyticsAsset> {
    return lifecycleValue<AnalyticsAsset>(await this.#native.get(id));
  }

  /**
   * Read one asset at one exact revision.
   *
   * @param id - The asset id.
   * @param revision - The revision number.
   * @returns The asset at that revision.
   * @throws {@link WyrdError} when the asset or revision is not readable.
   */
  async revision(id: string, revision: number): Promise<AnalyticsAsset> {
    return lifecycleValue<AnalyticsAsset>(await this.#native.revision(id, revision));
  }

  /**
   * List one page of an asset's revisions, newest first.
   *
   * @param id - The asset id.
   * @param query - `after`, the previous page's `next_cursor`; the first page when absent.
   * @returns At most 50 revision summaries and `next_cursor` when more remain.
   * @throws {@link WyrdError} when the asset is not readable or `after` is not a returned cursor.
   */
  async revisions(id: string, query: AssetPageQuery = {}): Promise<AssetRevisionList> {
    return lifecycleValue<AssetRevisionList>(await this.#native.revisions(id, JSON.stringify(query)));
  }

  /**
   * Save a new revision from `base_revision`.
   *
   * @param id - The asset id.
   * @param request - The base revision and the full new content.
   * @returns The asset at its new revision.
   * @throws {@link WyrdError} `WYRD_ANALYTICS_409_REVISION_CONFLICT` for a
   * stale base, or a definition, reference or authorization failure.
   */
  async update(id: string, request: UpdateAnalyticsAssetRequest): Promise<AnalyticsAsset> {
    return lifecycleValue<AnalyticsAsset>(await this.#native.update(id, JSON.stringify(request)));
  }

  /**
   * Copy one readable revision into a new asset the caller maintains.
   *
   * @param id - The source asset id.
   * @param request - The source revision and the new title.
   * @returns The copy.
   * @throws {@link WyrdError} when the source is not readable.
   */
  async copy(id: string, request: CopyAnalyticsAssetRequest): Promise<AnalyticsAsset> {
    return lifecycleValue<AnalyticsAsset>(await this.#native.copy(id, JSON.stringify(request)));
  }

  /**
   * Archive one asset; existing pins keep working.
   *
   * @param id - The asset id.
   * @returns The archived summary.
   * @throws {@link WyrdError} when the caller cannot edit the asset.
   */
  async archive(id: string): Promise<AnalyticsAssetSummary> {
    return lifecycleValue<AnalyticsAssetSummary>(await this.#native.archive(id));
  }

  /**
   * List one page of readable references to an asset and how many
   * references in unreadable assets are hidden across every page.
   *
   * @param id - The asset id.
   * @param query - `after`, the previous page's `next_cursor`; the first page when absent.
   * @returns At most 50 references, the hidden count and `next_cursor` when more remain.
   * @throws {@link WyrdError} when the asset is not readable or `after` is not a returned cursor.
   */
  async references(id: string, query: AssetPageQuery = {}): Promise<AssetReferenceList> {
    return lifecycleValue<AssetReferenceList>(await this.#native.references(id, JSON.stringify(query)));
  }

  /**
   * Show the maintainer, association and one page of explicit grants.
   *
   * @param id - The asset id.
   * @param query - `after`, the previous page's `next_cursor`; the first page when absent.
   * @returns The asset's access with at most 100 grants and `next_cursor` when more remain.
   * @throws {@link WyrdError} when the caller cannot manage the asset or `after` is not a returned cursor.
   */
  async access(id: string, query: ListAssetAccessQuery = {}): Promise<AssetAccessList> {
    return lifecycleValue<AssetAccessList>(await this.#native.access(id, JSON.stringify(query)));
  }

  /**
   * Grant an account or group access.
   *
   * @param id - The asset id.
   * @param request - Subject, level and whether to share private dependencies.
   * @returns The asset's access after the grant.
   * @throws {@link WyrdError} `WYRD_ANALYTICS_409_PRIVATE_DEPENDENCY` when a
   * pinned dependency is private and `include_dependencies` is not set.
   */
  async grant(id: string, request: GrantAssetAccessRequest): Promise<AssetAccessList> {
    return lifecycleValue<AssetAccessList>(await this.#native.grant(id, JSON.stringify(request)));
  }

  /**
   * Revoke one explicit grant.
   *
   * @param id - The asset id.
   * @param bindingId - The grant's binding id from {@link Analytics.access}.
   * @returns The asset's access after the revocation.
   * @throws {@link WyrdError} when the caller cannot manage the asset.
   */
  async revoke(id: string, bindingId: string): Promise<AssetAccessList> {
    return lifecycleValue<AssetAccessList>(await this.#native.revoke(id, bindingId));
  }

  /**
   * Reassign who maintains one asset.
   *
   * @param id - The asset id.
   * @param request - The new maintainer.
   * @returns The updated summary.
   * @throws {@link WyrdError} when the caller cannot manage the asset.
   */
  async setMaintainer(id: string, request: SetMaintainerRequest): Promise<AnalyticsAssetSummary> {
    return lifecycleValue<AnalyticsAssetSummary>(await this.#native.setMaintainer(id, JSON.stringify(request)));
  }

  /**
   * Run one saved or draft query or chart as the caller.
   *
   * @param request - The target and selections.
   * @returns The execution; a refusal or failure is its `outcome`.
   * @throws {@link WyrdError} when the target is not readable.
   */
  async execute(request: ExecuteAnalyticsRequest): Promise<AnalyticsExecution> {
    return lifecycleValue<AnalyticsExecution>(await this.#native.execute(JSON.stringify(request)));
  }

  /**
   * Run one dashboard's visible panels as the caller.
   *
   * @param id - The dashboard id.
   * @param request - Optional revision, panel subset and selections.
   * @returns Every panel's execution, each with its own outcome.
   * @throws {@link WyrdError} when the dashboard is not readable.
   */
  async executeDashboard(id: string, request: ExecuteDashboardRequest = {}): Promise<DashboardExecution> {
    return lifecycleValue<DashboardExecution>(await this.#native.executeDashboard(id, JSON.stringify(request)));
  }

  /**
   * Run one unsaved dashboard definition's panels as the caller; nothing is
   * stored, and every saved chart a panel pins is read-checked.
   *
   * @param request - The definition and selections.
   * @returns Every panel's execution, each with its own outcome; `dashboard` is absent.
   * @throws {@link WyrdError} when the definition is invalid or a scoped Service is not readable.
   */
  async executeDashboardDefinition(request: ExecuteDashboardDefinitionRequest): Promise<DashboardExecution> {
    return lifecycleValue<DashboardExecution>(await this.#native.executeDashboardDefinition(JSON.stringify(request)));
  }

  /**
   * Read the caller's personal Home selection; never writes.
   *
   * @returns The selected dashboard at its current revision, or `dashboard: null` for Home's defaults.
   * @throws {@link WyrdError} `WYRD_ANALYTICS_404_ASSET_NOT_FOUND` when the selected dashboard is missing or unreadable.
   */
  async home(): Promise<AnalyticsHome> {
    return lifecycleValue<AnalyticsHome>(await this.#native.home());
  }

  /**
   * Select one readable, unassociated, unarchived dashboard as the caller's Home.
   * Selecting the current dashboard again changes nothing.
   *
   * @param dashboardId - The dashboard asset id.
   * @throws {@link WyrdError} when the dashboard is unreadable, Service-associated or archived.
   */
  async selectHome(dashboardId: string): Promise<void> {
    lifecycleValue<null>(await this.#native.selectHome(dashboardId));
  }

  /**
   * Clear the caller's Home selection; no dashboard is deleted.
   */
  async resetHome(): Promise<void> {
    lifecycleValue<null>(await this.#native.resetHome());
  }
}

/**
 * Tenant GitHub connection client over the shared Rust handle.
 *
 * Connects, reads, and disconnects the deployment's configured GitHub App,
 * and requests fresh reviews of its connected pull requests.
 * The server verifies, associates, authorizes, and audits; every response is
 * the redacted {@link GithubConnectionView} or the transaction receipt, and
 * failures throw a structured {@link WyrdError}.
 */
export class GithubConnection {
  readonly #native: NativeGithubConnection;

  private constructor(native: NativeGithubConnection) {
    this.#native = native;
  }

  /**
   * Connect a GitHub connection client, completing any credential exchange
   * the client requires before resolving. A presented-as-is bearer or fresh
   * cached token is reused without a request, so a later call may still be
   * refused.
   *
   * @param options - `client` to call the server as; omitted, the ambient
   * client is resolved.
   * @returns The connection client.
   * @throws {@link WyrdError} when the ambient client cannot be resolved or a
   * required credential exchange is refused or unreachable.
   */
  static async connect(options: ClientOptions = {}): Promise<GithubConnection> {
    const connection = await wyrdClientNative(clientOf(options)).githubConnection();
    return new GithubConnection(nativeHandle(connection.handle, connection.error));
  }

  /**
   * Begin a connection transaction; requires `github_connections:write`.
   * Open `authorization_url` in a browser signed in to Wyrd as the same
   * principal to complete it.
   *
   * @returns GitHub's install URL and the instant the transaction expires.
   * @throws {@link WyrdError} `WYRD_GITHUB_503_NOT_CONFIGURED` when the
   * deployment has no GitHub App, or a transport or authorization failure.
   */
  async begin(): Promise<GithubConnectResponse> {
    return lifecycleValue<GithubConnectResponse>(await this.#native.begin());
  }

  /**
   * Read the tenant's connection; requires `github_connections:read`.
   *
   * @returns The redacted connection view, `not_connected` when none.
   * @throws {@link WyrdError} `WYRD_GITHUB_503_NOT_CONFIGURED` when the
   * deployment has no GitHub App, or a transport or authorization failure.
   */
  async get(): Promise<GithubConnectionView> {
    return lifecycleValue<GithubConnectionView>(await this.#native.get());
  }

  /**
   * Release the tenant's installation; requires `github_connections:write`.
   *
   * @returns The released, `not_connected` view.
   * @throws {@link WyrdError} `WYRD_GITHUB_404_NOT_CONNECTED` when no
   * installation is associated, `WYRD_GITHUB_503_NOT_CONFIGURED` when the
   * deployment has no GitHub App, or a transport or authorization failure.
   */
  async disconnect(): Promise<GithubConnectionView> {
    return lifecycleValue<GithubConnectionView>(await this.#native.disconnect());
  }

  /**
   * Request a fresh review of one connected pull request by its selected
   * Repository's whole `pull_request` binding set, even at an unchanged head;
   * requires `cards:read`, and `verifier:read` and `verifier:run` on every
   * selected Verifier. Members run under the Repository declaration's
   * authority.
   *
   * @param request - The connection's `host`, GitHub's numeric
   * `repository_id` and the pull request `number`.
   * @param idempotencyKey - Names the request: a retry with the same key for
   * the same pull request returns the same generation and members; a new key
   * admits a new generation and supersedes the older one.
   * @returns The accepted generation and every member execution ID in
   * binding order, refused members included.
   * @throws {@link WyrdError} `WYRD_GITHUB_409_PULL_REQUEST_NOT_REVIEWABLE`
   * (`details.reason` `not_found`, `closed`, `draft` or `no_bindings`) accepting
   * nothing, `WYRD_PERMISSION_403_DENIED_RBAC` without the permissions above,
   * or `WYRD_GITHUB_503_PROVIDER_UNAVAILABLE`, retryable under the same key.
   */
  async reviewPullRequest(
    request: GithubPullRequestReviewRequest,
    idempotencyKey: string,
  ): Promise<GithubPullRequestReviewResponse> {
    return lifecycleValue<GithubPullRequestReviewResponse>(
      await this.#native.reviewPullRequest(request.host, request.repository_id, request.number, idempotencyKey),
    );
  }
}

/**
 * Browser RUM client over the shared Rust handle: register applications,
 * relay browser batches, and upload private source maps. Collected events are
 * explored over HTTP in the Wyrd UI.
 *
 * The server validates every batch against the application's Service,
 * release, and environment, and stores each event once; failures throw a
 * structured {@link WyrdError}. Browser code uses `wyrd-ai/browser`, never this client.
 */
export class Rum {
  readonly #native: NativeRum;

  private constructor(native: NativeRum) {
    this.#native = native;
  }

  /**
   * Connect a RUM client, completing any credential exchange the client
   * requires before resolving.
   *
   * @param options - `client` to call the server as; omitted, the ambient
   * client is resolved.
   * @returns The RUM client.
   * @throws {@link WyrdError} when the ambient client cannot be resolved or a
   * required credential exchange is refused or unreachable.
   */
  static async connect(options: ClientOptions = {}): Promise<Rum> {
    const connection = await wyrdClientNative(clientOf(options)).rum();
    return new Rum(nativeHandle(connection.handle, connection.error));
  }

  /**
   * Create or replace application `name`; requires `cards:write` on the
   * Service family.
   *
   * @throws {@link WyrdError} `WYRD_RUM_400_INVALID_REQUEST` for an unknown
   * Service, or `WYRD_PERMISSION_403_DENIED_RBAC`.
   */
  async putApplication(name: string, application: RumApplicationWrite): Promise<RumApplication> {
    return lifecycleValue<RumApplication>(await this.#native.putApplication(name, JSON.stringify(application)));
  }

  /**
   * Read application `name`.
   *
   * @throws {@link WyrdError} `WYRD_RUM_404_NOT_FOUND` when it is not in the
   * caller's tenant.
   */
  async application(name: string): Promise<RumApplication> {
    return lifecycleValue<RumApplication>(await this.#native.application(name));
  }

  /** List one page of the caller tenant's applications, by name; pass the answer's `next_after` as `page.after` for the next page. */
  async applications(page: Partial<RumApplicationPage> = {}): Promise<RumApplicationList> {
    return lifecycleValue<RumApplicationList>(await this.#native.applications(JSON.stringify(page)));
  }

  /**
   * Delete application `name`.
   *
   * @throws {@link WyrdError} `WYRD_RUM_404_NOT_FOUND` when it does not exist.
   */
  async deleteApplication(name: string): Promise<void> {
    lifecycleValue<null>(await this.#native.deleteApplication(name));
  }

  /**
   * Relay one browser batch to application `name`, as a same-origin relay
   * does; the caller must run as the application's Service and hold
   * `bifrost_record:write`. A retried batch, or its events under another
   * batch id, count as duplicates and are stored once.
   *
   * @throws {@link WyrdError} `WYRD_RUM_400_INVALID_REQUEST` for an invalid
   * batch or an unregistered release or environment,
   * `WYRD_VALA_403_BIFROST_CARD_SCOPE` for a caller running as another
   * Service, or `WYRD_AUTH_403_WORKLOAD_CONTEXT_REQUIRED` for one running as
   * no Service.
   */
  async ingest(name: string, batch: RumBatch): Promise<RumBatchReceipt> {
    return lifecycleValue<RumBatchReceipt>(await this.#native.ingest(name, JSON.stringify(batch)));
  }

  /**
   * Upload one private source map of application `name`; requires
   * `rum_source:write`.
   *
   * @throws {@link WyrdError} `WYRD_RUM_400_INVALID_REQUEST` for an invalid
   * map or a debug id the map does not declare.
   */
  async uploadSource(
    name: string,
    identity: RumSourceArtifactIdentity,
    sourceMap: Uint8Array,
  ): Promise<RumSourceArtifact> {
    return lifecycleValue<RumSourceArtifact>(
      await this.#native.uploadSource(name, JSON.stringify(identity), sourceMap),
    );
  }

  /** List application `name`'s live source maps; requires `rum_source:read`. */
  async sources(name: string): Promise<RumSourceArtifactList> {
    return lifecycleValue<RumSourceArtifactList>(await this.#native.sources(name));
  }

  /**
   * Delete one source map; errors it resolved then report `unavailable`.
   *
   * @throws {@link WyrdError} `WYRD_RUM_404_NOT_FOUND` when it does not exist.
   */
  async deleteSource(name: string, artifactId: string): Promise<void> {
    lifecycleValue<null>(await this.#native.deleteSource(name, artifactId));
  }
}

/**
 * Tenant usage client over the shared Rust handle: the caller tenant's
 * accepted logical bytes by hour or day and source, with how current they
 * are. Failures throw a structured {@link WyrdError}.
 */
export class Usage {
  readonly #native: NativeUsage;

  private constructor(native: NativeUsage) {
    this.#native = native;
  }

  /**
   * Connect a usage client, completing any credential exchange the client
   * requires before resolving.
   *
   * @param options - `client` to call the server as; omitted, the ambient
   * client is resolved.
   * @returns The usage client.
   * @throws {@link WyrdError} when the ambient client cannot be resolved or a
   * required credential exchange is refused or unreachable.
   */
  static async connect(options: ClientOptions = {}): Promise<Usage> {
    const connection = await wyrdClientNative(clientOf(options)).usage();
    return new Usage(nativeHandle(connection.handle, connection.error));
  }

  /**
   * Read the caller tenant's usage over a range; requires `usage:read`.
   *
   * @param query - The UTC range, widened to whole buckets, and its
   * `granularity` (`day` when omitted).
   * @returns Exact totals per bucket and source, the meter version,
   * accounting start, retention start, freshness and whether the totals may
   * still grow.
   * @throws {@link WyrdError} `WYRD_SPEC_400_VALIDATION` for a malformed or
   * over-long range, `WYRD_PERMISSION_403_DENIED_RBAC` without `usage:read`,
   * or `WYRD_VALA_503_QUERY_VISIBILITY_UNAVAILABLE` when accounting cannot
   * be read.
   */
  async read(query: UsageQuery): Promise<UsageReport> {
    return lifecycleValue<UsageReport>(await this.#native.read(JSON.stringify(query)));
  }
}

/**
 * Tenant principal client over the shared Rust handle: Service principals,
 * their credentials, discovery, and direct Role assignment.
 *
 * A Role change reaches the principal at its next token; tokens already
 * issued keep their Roles. Failures throw a structured {@link WyrdError}.
 */
export class Principals {
  readonly #native: NativePrincipals;

  private constructor(native: NativePrincipals) {
    this.#native = native;
  }

  /**
   * Connect a principal client, completing any credential exchange the client
   * requires before resolving. A presented-as-is bearer or fresh cached token
   * is reused without a request, so a later call may still be refused.
   *
   * @param options - `client` to call the server as; omitted, the ambient
   * client is resolved.
   * @returns The principal client.
   * @throws {@link WyrdError} when the ambient client cannot be resolved or a
   * required credential exchange is refused or unreachable.
   */
  static async connect(options: ClientOptions = {}): Promise<Principals> {
    const connection = await wyrdClientNative(clientOf(options)).principals();
    return new Principals(nativeHandle(connection.handle, connection.error));
  }

  /**
   * Create a Service account; requires `service_accounts:write`, and a
   * family `workload_restriction` also requires tenant administration.
   *
   * @param request - The account's name, Roles, optional description, and
   * optional workload restriction (omitted means unrestricted).
   * @returns The principal id and its first credential.
   * @throws {@link WyrdError} for a malformed request or a transport or authorization failure.
   */
  async createServicePrincipal(request: CreateServicePrincipalRequest): Promise<CreateServicePrincipalResponse> {
    return lifecycleValue(await this.#native.createServicePrincipal(JSON.stringify(request)));
  }

  /**
   * Issue one more credential; requires `service_accounts:write`.
   *
   * @param principalId - The Service account.
   * @returns The credential and its plaintext secret.
   * @throws {@link WyrdError} for an unknown principal or a transport or authorization failure.
   */
  async issueCredential(principalId: string): Promise<IssuedCredential> {
    return lifecycleValue(await this.#native.issueCredential(principalId));
  }

  /**
   * List a principal's credential metadata; requires `service_accounts:write`.
   *
   * @param principalId - The principal whose credentials to list.
   * @returns The credentials, without secrets.
   * @throws {@link WyrdError} for an unknown principal or a transport or authorization failure.
   */
  async listCredentials(principalId: string): Promise<CredentialList> {
    return lifecycleValue(await this.#native.listCredentials(principalId));
  }

  /**
   * Read one page of a principal's credential metadata, newest first; an
   * omitted `limit` reads 50. Pass a page's `next_cursor` as `cursor` with
   * the same principal to read the following page.
   *
   * @param principalId - The principal whose credentials to list.
   * @param query - Page size (1–100) and the previous page's continuation.
   * @returns One page, with `next_cursor` only when more rows remain.
   * @throws {@link WyrdError} for a bad limit, another principal's cursor, or a transport or authorization failure.
   */
  async listCredentialsPage(principalId: string, query: CredentialListQuery = {}): Promise<CredentialList> {
    return lifecycleValue(await this.#native.listCredentialsPage(principalId, JSON.stringify(query)));
  }

  /**
   * Read the calling User's safe profile; `permissions` are informational.
   *
   * @returns The tenant, username, account authentication and effective permissions.
   * @throws {@link WyrdError} when the caller is not a User, or a transport failure.
   */
  async me(): Promise<CurrentUserProfile> {
    return lifecycleValue(await this.#native.me());
  }

  /**
   * Revoke one credential of a principal; requires `service_accounts:write`.
   *
   * @param principalId - The credential's principal.
   * @param credentialId - The credential to revoke.
   * @throws {@link WyrdError} when the credential is not the principal's, or a transport or authorization failure.
   */
  async revokeCredential(principalId: string, credentialId: string): Promise<void> {
    lifecycleValue<null>(await this.#native.revokeCredential(principalId, credentialId));
  }

  /**
   * Revoke a principal and every credential it holds.
   *
   * @param principalId - The principal to revoke.
   * @param request - Its kind and the audited reason.
   * @throws {@link WyrdError} for an unknown principal or a transport or authorization failure.
   */
  async revokePrincipal(principalId: string, request: RevokePrincipalRequest): Promise<void> {
    lifecycleValue<null>(await this.#native.revokePrincipal(principalId, JSON.stringify(request)));
  }

  /**
   * Replace a Service principal's workload restriction. A family restriction
   * makes the account that family's one runtime account and requires tenant
   * administration (`*`).
   *
   * @param principalId - The Service principal to restrict.
   * @param restriction - `{ mode: "unrestricted" }` or a family restriction.
   * @returns The principal with its new restriction.
   * @throws {@link WyrdError} `WYRD_AUTH_409_WORKLOAD_BINDING_CONFLICT` when the family already has a runtime account, or for an unknown principal or a transport or authorization failure.
   */
  async setWorkloadRestriction(principalId: string, restriction: WorkloadRestriction): Promise<PrincipalSummary> {
    return lifecycleValue(await this.#native.setWorkloadRestriction(principalId, JSON.stringify(restriction)));
  }

  /**
   * One page of assignable principals ordered by id; requires `service_accounts:write`.
   *
   * @param query - Exact filters, page size, and the previous page's `next`.
   * @returns The page.
   * @throws {@link WyrdError} for an invalid filter or a transport or authorization failure.
   */
  async list(query: PrincipalQuery = {}): Promise<PrincipalPage> {
    return lifecycleValue(await this.#native.list(JSON.stringify(query)));
  }

  /**
   * One account's current access: one page of at most 50 bindings with their
   * sources, and the scoped permissions every binding compiles to; requires
   * `service_accounts:write`.
   *
   * @param principalId - The account to read.
   * @param query - `after`, the previous page's `next_cursor` for this account.
   * @returns The grant page, its `next_cursor`, and the combined permissions.
   * @throws {@link WyrdError} for an account that is not assignable, a cursor of another account, or a transport or authorization failure.
   */
  async access(principalId: string, query: AccessQuery = {}): Promise<AccessSummary> {
    return lifecycleValue(await this.#native.access(principalId, JSON.stringify(query)));
  }

  /**
   * One page of at most 50 roles and the operations they bundle, in name
   * order; requires `service_accounts:write`.
   *
   * @param query - Optional name prefix `q`, exact `name`, or `after` cursor.
   * @returns The roles and the `next_cursor` of the following page.
   * @throws {@link WyrdError} for `name` beside `q` or `after`, a cursor of another search, or a transport or authorization failure.
   */
  async roles(query: RoleQuery = {}): Promise<RoleList> {
    return lifecycleValue(await this.#native.roles(JSON.stringify(query)));
  }

  /**
   * Create or replace a custom role; requires tenant administration. Built-in roles are read-only.
   *
   * @param role - The custom role name.
   * @param request - The operations the role bundles.
   * @returns The stored role.
   * @throws {@link WyrdError} for a built-in or empty role, or a transport or authorization failure.
   */
  async putRole(role: string, request: PutRoleRequest): Promise<RoleView> {
    return lifecycleValue(await this.#native.putRole(role, JSON.stringify(request)));
  }

  /**
   * Delete a custom role no binding uses; requires tenant administration.
   *
   * @param role - The custom role name.
   * @returns The deleted role.
   * @throws {@link WyrdError} for a built-in, unknown, or still-bound role, or a transport or authorization failure.
   */
  async deleteRole(role: string): Promise<RoleView> {
    return lifecycleValue(await this.#native.deleteRole(role));
  }

  /**
   * Bindings, optionally for one account, group, or role; requires `service_accounts:write`.
   *
   * @param query - Exact filters.
   * @returns The matching bindings.
   * @throws {@link WyrdError} for an invalid filter or a transport or authorization failure.
   */
  async bindings(query: RoleBindingQuery = {}): Promise<RoleBindingList> {
    return lifecycleValue(await this.#native.bindings(JSON.stringify(query)));
  }

  /**
   * Idempotently bind a role at an explicit scope to an account or group;
   * requires tenant administration.
   *
   * @param request - The subject, role, and scope.
   * @returns The binding; granting the same binding again returns it unchanged.
   * @throws {@link WyrdError} for an unknown role, an inapplicable scope, an
   * account that is not assignable, or a transport or authorization failure.
   */
  async bind(request: CreateRoleBindingRequest): Promise<RoleBindingView> {
    return lifecycleValue(await this.#native.bind(JSON.stringify(request)));
  }

  /**
   * Remove one directly administered binding; requires tenant administration.
   * Authority another binding still grants remains.
   *
   * @param bindingId - The binding to remove.
   * @returns The removed binding.
   * @throws {@link WyrdError} for an unknown or provider binding, or a transport or authorization failure.
   */
  async unbind(bindingId: string): Promise<RoleBindingView> {
    return lifecycleValue(await this.#native.unbind(bindingId));
  }

  /**
   * Every local group and its members; requires `service_accounts:write`.
   *
   * @returns The groups ordered by name.
   * @throws {@link WyrdError} for a transport or authorization failure.
   */
  async groups(): Promise<GroupList> {
    return lifecycleValue(await this.#native.groups());
  }

  /**
   * Create a local group; requires tenant administration.
   *
   * @param request - The tenant-unique group name.
   * @returns The new, empty group.
   * @throws {@link WyrdError} for a taken name, or a transport or authorization failure.
   */
  async createGroup(request: CreateGroupRequest): Promise<GroupView> {
    return lifecycleValue(await this.#native.createGroup(JSON.stringify(request)));
  }

  /**
   * Delete a local group with its memberships and bindings; requires tenant administration.
   *
   * @param groupId - The group to delete.
   * @returns The deleted group.
   * @throws {@link WyrdError} for an unknown group, or a transport or authorization failure.
   */
  async deleteGroup(groupId: string): Promise<GroupView> {
    return lifecycleValue(await this.#native.deleteGroup(groupId));
  }

  /**
   * Add an account to a local group; requires tenant administration.
   *
   * @param groupId - The group.
   * @param principalId - The account to add.
   * @returns The group with its members.
   * @throws {@link WyrdError} for an unknown group or account, or a transport or authorization failure.
   */
  async addGroupMember(groupId: string, principalId: string): Promise<GroupView> {
    return lifecycleValue(await this.#native.addGroupMember(groupId, principalId));
  }

  /**
   * Remove an account from a local group; requires tenant administration.
   *
   * @param groupId - The group.
   * @param principalId - The account to remove.
   * @returns The group with its members.
   * @throws {@link WyrdError} for an unknown group or account, or a transport or authorization failure.
   */
  async removeGroupMember(groupId: string, principalId: string): Promise<GroupView> {
    return lifecycleValue(await this.#native.removeGroupMember(groupId, principalId));
  }
}

/**
 * Serialize one observation input as JSON text, refusing what `JSON.stringify`
 * would silently drop or coerce.
 *
 * `JSON.stringify` omits `undefined`, functions, symbols, symbol keys,
 * non-enumerable properties, and non-element array properties, turns non-finite
 * numbers into `null`, cannot keep an unsafe integer exact, throws on bigint
 * and cycles, and flattens a `Map` or `Date` through its own rules. Rust only
 * ever sees the resulting text, so the one place such a change is detectable
 * is here, before it happens. Only plain objects, arrays, strings, booleans,
 * `null`, and finite safe numbers pass; durable validation stays in Rust.
 * Traversal reads every property and element exactly once into a plain
 * snapshot, and that snapshot is what gets stringified, so a getter cannot
 * return one value to validation and another to serialization.
 *
 * @throws a `WYRD_SPEC_400_VALIDATION` {@link WyrdError} naming the offending
 * path.
 */
function strictJson(field: string, value: unknown): string {
  return JSON.stringify(jsonSnapshot(field, value).value);
}

/**
 * The application's `@opentelemetry/api`, resolved once on first use; `null`
 * when it is not installed. Loaded lazily rather than imported so the SDK does
 * not make OpenTelemetry a required dependency.
 */
let otelApi: typeof import("@opentelemetry/api") | null | undefined;

/**
 * Node's active OpenTelemetry span as W3C `traceparent`/`tracestate`; `null`
 * when no API is installed, no span is active, or its context is invalid.
 * Every native call reads it on entry, so the Wyrd requests it sends join the
 * caller's trace. Given `producerTable`, a queued write's `bifrost.enqueue`
 * PRODUCER span opens and ends under the active span first, and its context
 * is returned instead.
 */
function activeTraceContext(producerTable?: string | null): { traceparent: string; tracestate?: string } | null {
  const api = otel();
  if (api === null) {
    return null;
  }
  let span = api.trace.getActiveSpan();
  if (typeof producerTable === "string") {
    span = api.trace.getTracer("wyrd.bifrost").startSpan("bifrost.enqueue", {
      kind: api.SpanKind.PRODUCER,
      attributes: {
        "messaging.system": "bifrost",
        "messaging.operation.type": "create",
        "messaging.destination.name": producerTable,
      },
    });
    span.end();
  }
  const spanContext = span?.spanContext();
  if (spanContext === undefined || !api.isSpanContextValid(spanContext)) {
    return null;
  }
  const flags = spanContext.traceFlags.toString(16).padStart(2, "0");
  return {
    traceparent: `00-${spanContext.traceId}-${spanContext.spanId}-${flags}`,
    tracestate: spanContext.traceState?.serialize(),
  };
}

nativeBinding.setTraceSource(activeTraceContext);

/** One entered {@link Run.scope}: the state it was opened on and its subject and Run. */
interface ScopedRun {
  readonly state: WyrdState | undefined;
  readonly cardUid: string;
  readonly runId: string;
}

/** Every entered {@link Run.scope}, innermost last, across awaits. */
const STATE_RUNS = new AsyncLocalStorage<readonly ScopedRun[]>();

/** Identity headers a state-bound `httpAuth` owns; an explicit differing value conflicts. */
const CONTEXT_HEADERS = ["x-wyrd-workload-uid", "wyrd-card-uid", "wyrd-run-id"] as const;

/** The application's `@opentelemetry/api`, or `null` when it is not installed. */
function otel(): typeof import("@opentelemetry/api") | null {
  if (otelApi === undefined) {
    try {
      otelApi = require("@opentelemetry/api") as typeof import("@opentelemetry/api");
    } catch {
      otelApi = null;
    }
  }
  return otelApi;
}

/**
 * One slot value: JSON for a `json` slot, a trace-ID string for a `trace`
 * slot, a feature object (or one metric value) for a `samples` slot, or a
 * {@link verify.File} or {@link verify.ArtifactRef} for a `media` slot.
 */
export type VerifierInput = JsonValue | verify.File | verify.ArtifactRef;

/** Slot values keyed by the Verifier's input slot names. */
export type VerifierInputs = Readonly<Record<string, VerifierInput>>;

/** How `verify` and `submit` read their `inputs`. */
export interface VerifierInputOptions {
  /**
   * Pass `inputs` whole as the one value of a single-slot Verifier, even when
   * it is a JSON object that would otherwise read as slot names.
   */
  readonly positional?: boolean;
  /**
   * The caller's group, such as a conversation or order ID, that grouped
   * Verifiers judge together. Never an input slot; omitted, the execution is
   * ungrouped.
   */
  readonly group_id?: string;
}

/** What `submit` did: Window samples were recorded, or Run evidence was queued. */
export type Submission =
  | { readonly kind: "recorded" }
  | { readonly kind: "queued"; readonly execution: verify.Execution };

/**
 * Project slot values onto the native boundary, refusing values JSON cannot
 * carry exactly. A plain object is named slot values unless `positional` is
 * set; any other value is the one positional value, sent without a slot.
 */
function nativeInputs(inputs: VerifierInput | VerifierInputs, options?: VerifierInputOptions): NativeVerifierInput[] {
  const named =
    !options?.positional &&
    typeof inputs === "object" &&
    inputs !== null &&
    !Array.isArray(inputs) &&
    !(inputs instanceof verify.File) &&
    !(inputs instanceof verify.ArtifactRef);
  if (!named) {
    return [nativeInput(undefined, inputs as VerifierInput)];
  }
  return Object.entries(inputs as VerifierInputs).map(([slot, value]) => nativeInput(slot, value));
}

/** Project one value, filling `slot` or, without one, the only slot. */
function nativeInput(slot: string | undefined, value: VerifierInput): NativeVerifierInput {
  if (value instanceof verify.File) {
    const bytes = value.bytes && Buffer.from(value.bytes.buffer, value.bytes.byteOffset, value.bytes.byteLength);
    return { slot, file: { path: value.path, bytes, ...value.options } };
  }
  if (value instanceof verify.ArtifactRef) {
    return { slot, artifact: cardRefText(value.artifact), artifactPath: value.path };
  }
  return { slot, valueJson: strictJson(slot === undefined ? "inputs" : `inputs.${slot}`, value) };
}

/** The wire Card reference, named here because `verify.CardRef` is the definition class. */
type WireCardRef = CardRef;

/**
 * Card definitions and the evidence Verifiers accept: each named Card class,
 * such as `verify.Service` or `verify.Verifier`, with its sub-values and the
 * original native `verify.Prompt`; and `verify.File`, `verify.ArtifactRef`, and
 * `verify.Execution` for `media` slots and queued executions.
 */
export namespace verify {
  export import Action = definitions.Action;
  export import Agent = definitions.Agent;
  export import Artifact = definitions.Artifact;
  export import ArtifactFile = definitions.ArtifactFile;
  export import Audit = definitions.Audit;
  export import AuthoredCard = definitions.AuthoredCard;
  export import Binding = definitions.Binding;
  export import CardRef = definitions.CardRef;
  export import Check = definitions.Check;
  export import ChoiceQuestion = definitions.ChoiceQuestion;
  export import CodeSource = definitions.CodeSource;
  export import Component = definitions.Component;
  export import Data = definitions.Data;
  export import Experiment = definitions.Experiment;
  export import InputSlot = definitions.InputSlot;
  export import Mcp = definitions.Mcp;
  export import Model = definitions.Model;
  export import NoulQuestion = definitions.NoulQuestion;
  export import Operator = definitions.Operator;
  export import Prompt = definitions.Prompt;
  export import Requirement = definitions.Requirement;
  export import ScoreQuestion = definitions.ScoreQuestion;
  export import Service = definitions.Service;
  export import Step = definitions.Step;
  export import Table = definitions.Table;
  export import Trace = definitions.Trace;
  export import Trigger = definitions.Trigger;
  export import Verifier = definitions.Verifier;
  export type Authorable<T> = definitions.Authorable<T>;
  export type BindingArg = definitions.BindingArg;
  export type InputSlotArg = definitions.InputSlotArg;
  export type ServiceOptions = definitions.ServiceOptions;
  export type AgentOptions = definitions.AgentOptions;
  export type VerifierOptions = definitions.VerifierOptions;
  export type ArtifactOptions = definitions.ArtifactOptions;
  export type ModelOptions = definitions.ModelOptions;
  export type DataOptions = definitions.DataOptions;
  export type ExperimentOptions = definitions.ExperimentOptions;
  export type McpOptions = definitions.McpOptions;
  export type AuditOptions = definitions.AuditOptions;
  export type TriggerOptions = definitions.TriggerOptions;
  export type OperatorOptions = definitions.OperatorOptions;
  export type ComponentOptions = definitions.ComponentOptions;
  export type BindingOptions = definitions.BindingOptions;
  export type StepOptions = definitions.StepOptions;
  export type MediaSlotOptions = definitions.MediaSlotOptions;
  export type AgentActionOptions = definitions.AgentActionOptions;
  export type CodeActionOptions = definitions.CodeActionOptions;
  export type AgentCheckOptions = definitions.AgentCheckOptions;
  export type CodeCheckOptions = definitions.CodeCheckOptions;
  export type ResponseFormat = definitions.ResponseFormat;
  export type OpenAiChatOptions = definitions.OpenAiChatOptions;
  export type PromptOptions = definitions.PromptOptions;
  export type PromptContent = definitions.PromptContent;
  export type MediaRef = definitions.MediaRef;
  export type NoulCriteria = definitions.NoulCriteria;
  export type DecisionQuestion = definitions.DecisionQuestion;
  export type JevQuestion = definitions.JevQuestion;
  export type JevPromptOptions = definitions.JevPromptOptions;
  export type GoogleDecisionsQuestion = definitions.GoogleDecisionsQuestion;
  export type GoogleDecisionsContent = definitions.GoogleDecisionsContent;
  export type GeminiDecisionsPromptOptions = definitions.GeminiDecisionsPromptOptions;
  export type VerdictTransform = definitions.VerdictTransform;
  export type ChoiceTransform = definitions.ChoiceTransform;
  export type ProbabilityTransform = definitions.ProbabilityTransform;
  export type ScoreTransform = definitions.ScoreTransform;
  export type AllTransform = definitions.AllTransform;
  export type LeafTransform = definitions.LeafTransform;

  /** How a {@link File} declares its format and display name. */
  export interface FileOptions {
    /** Canonical format name, such as `pdf`; omitted, the filename extension or the slot's only format decides. */
    readonly format?: string;
    /** Display name sent with the declaration; it selects no storage path. */
    readonly filename?: string;
  }

  /**
   * A local file for a `media` slot. Constructing one reads nothing: `verify`
   * and `submit` hash it, upload it only when the server lacks its digest, and
   * pin it by SHA-256. It never becomes an Artifact Card.
   */
  export class File {
    private constructor(
      /** The file on disk, when it is one. */
      readonly path: string | undefined,
      /** The in-memory contents, when they are. */
      readonly bytes: Uint8Array | undefined,
      /** Declared format and display name. */
      readonly options: FileOptions,
    ) {}

    /** A file on disk; its name supplies the filename and default format. */
    static path(path: string, options: FileOptions = {}): File {
      return new File(path, undefined, options);
    }

    /** In-memory bytes; declare `format` unless the slot accepts only one. */
    static bytes(bytes: Uint8Array, options: FileOptions = {}): File {
      return new File(undefined, bytes, options);
    }
  }

  /** A registered Artifact's file for a `media` slot, read with its own identity and authorization. */
  export class ArtifactRef {
    constructor(
      /** The exact Artifact Card. */
      readonly artifact: WireCardRef | string,
      /** The file inside the Artifact, when it holds several. */
      readonly path?: string,
    ) {}
  }

  /**
   * Publishes evidence for a Verifier input declared `deferred: true`.
   *
   * Every Verifier bound to the repository, or already executing for the
   * commit, that declares the input receives the evidence, and its waiting
   * executions resume; publishing never starts an execution.
   */
  export class Evidence {
    readonly #native: NativeEvidence;

    private constructor(native: NativeEvidence) {
      this.#native = native;
    }

    /**
     * Connect a publisher, completing any credential exchange the client requires.
     *
     * @param options - `client` to publish as; omitted, the ambient client is resolved.
     * @throws {@link WyrdError} when the client cannot be resolved or its
     * credential exchange is refused.
     */
    static async connect(options: ClientOptions = {}): Promise<Evidence> {
      const connection = await wyrdClientNative(clientOf(options)).evidence();
      return new Evidence(nativeHandle(connection.handle, connection.error));
    }

    /**
     * Publish `value` as the deferred input `name` and return the durable receipt.
     *
     * @param name - The deferred input name.
     * @param value - JSON for a `json` input; a {@link File} (uploaded unless
     * the tenant already holds it) or {@link ArtifactRef} for a `media` input.
     * @param source - `repository` as `owner/name`, else `WYRD_REPOSITORY`,
     * else the working directory's Git `origin`; `commit`, the full SHA the
     * evidence is about, else `WYRD_COMMIT`, else the checkout's `HEAD`.
     * @returns `accepted` on first acceptance, `replayed` when every
     * subscriber already held the same evidence.
     * @throws {@link WyrdError} `WYRD_VERIFICATION_400_INPUT_INVALID` when no
     * source names the repository or commit, or the value does not fit;
     * `WYRD_GITHUB_403_REPOSITORY_INACCESSIBLE` for a repository the tenant has
     * not connected; `WYRD_VERIFICATION_409_EVIDENCE_UNMATCHED` when no Verifier
     * subscribes; `WYRD_VERIFICATION_409_EVIDENCE_CONFLICT` when different
     * evidence was already accepted.
     */
    async publish(
      name: string,
      value: VerifierInput,
      source: { readonly repository?: string; readonly commit?: string } = {},
    ): Promise<PublishEvidenceResponse> {
      return lifecycleValue(
        await this.#native.publish(name, nativeInput(name, value), source.repository, source.commit),
      );
    }
  }

  /**
   * One queued Verifier execution, addressed by its server-issued ID.
   *
   * Any process can rebuild it with {@link Execution.connect}; the
   * queue, retries, and results stay server-owned.
   */
  export class Execution {
    readonly #native: NativeExecution;

    private constructor(native: NativeExecution) {
      this.#native = native;
    }

    /** @internal Wrap one native execution handle. */
    static fromNative(native: NativeExecution): Execution {
      return new Execution(native);
    }

    /**
     * Rebuild the handle of execution `id`, such as in another process.
     *
     * @param id - The execution ID `submit` returned.
     * @param options - `client` to read as; omitted, the ambient client is resolved.
     * @throws {@link WyrdError} for a malformed ID, or when the client cannot be
     * resolved or its credential exchange is refused.
     */
    static async connect(id: string, options: ClientOptions = {}): Promise<Execution> {
      const connection = await wyrdClientNative(clientOf(options)).connectExecution(id);
      return new Execution(nativeHandle(connection.execution, connection.error));
    }

    /** The execution ID. */
    get id(): string {
      return this.#native.id;
    }

    /**
     * Read the execution's status, terminal error, and visible result.
     *
     * @throws {@link WyrdError} not-found for an execution not visible yet or at
     * all, and the authorization or transport failure.
     */
    async status(): Promise<VerificationExecutionState> {
      const state = lifecycleValue<
        Omit<VerificationExecutionState, "result"> & { readonly result?: WireResult | null }
      >(await this.#native.status());
      return state.result == null
        ? (state as VerificationExecutionState)
        : { ...state, result: withVerdict(state.result) };
    }

    /**
     * Poll with capped backoff until a result, the execution's own error, or
     * `timeoutMs`. A result is never invented from a status.
     *
     * @throws {@link WyrdError} the settled execution's error,
     * `WYRD_SDK_409_VERIFICATION_CANCELLED` for a cancelled execution,
     * `WYRD_SDK_504_VERIFICATION_WAIT_TIMEOUT`,
     * or a non-transient read failure.
     */
    async wait(options: { readonly timeoutMs: number }): Promise<VerificationResult> {
      return withVerdict(lifecycleValue<WireResult>(await this.#native.wait(options.timeoutMs)));
    }

    /**
     * {@link Execution.status}, with a present result's custom `data` parsed
     * by `parser`.
     *
     * @param parser - Parses each present `data`, such as a Zod schema.
     * @throws {@link WyrdError} the errors of {@link Execution.status}, then
     * `WYRD_SDK_422_VERIFICATION_DATA_INVALID` when present data does not parse.
     */
    async statusTyped<T>(parser: VerdictDataParser<T>): Promise<VerificationExecutionState<T>> {
      const { result, ...state } = await this.status();
      return result == null ? state : { ...state, result: typedResult(result, parser) };
    }

    /**
     * {@link Execution.wait}, with the result's custom `data` parsed by
     * `parser`; a mismatch never repeats the execution.
     *
     * @param options - `timeoutMs`, as for {@link Execution.wait}.
     * @param parser - Parses each present `data`, such as a Zod schema.
     * @throws {@link WyrdError} the errors of {@link Execution.wait}, then
     * `WYRD_SDK_422_VERIFICATION_DATA_INVALID` when present data does not parse.
     */
    async waitTyped<T>(
      options: { readonly timeoutMs: number },
      parser: VerdictDataParser<T>,
    ): Promise<VerificationResult<T>> {
      return typedResult(await this.wait(options), parser);
    }

    /**
     * Read one stable page of the execution's invocation attempts, with its
     * status and history projection position.
     *
     * @param page - `limit` (1–200, default 50) and the previous page's `cursor`.
     * @throws {@link WyrdError} validation for a bad limit or cursor, not-found
     * for an execution not visible to the caller, and `verifier:read` denial.
     */
    async invocations(page: ExecutionPageQuery = {}): Promise<InvocationPage> {
      return lifecycleValue(await this.#native.invocations(JSON.stringify(page)));
    }

    /**
     * Read one stable page of the execution's accepted publications, without content.
     *
     * @param page - As for {@link Execution.invocations}.
     * @throws {@link WyrdError} the errors of {@link Execution.invocations}.
     */
    async publications(page: ExecutionPageQuery = {}): Promise<PublicationPage> {
      return lifecycleValue(await this.#native.publications(JSON.stringify(page)));
    }

    /**
     * Read publication `name` of `stepId`'s exact producer attempt: a JSON
     * value, or a file or directory manifest.
     *
     * @throws {@link WyrdError} validation for a zero attempt or a `path`,
     * `WYRD_VERIFICATION_404_PUBLICATION_NOT_FOUND` when that attempt published
     * no such name, and the errors of {@link Execution.invocations}.
     */
    async publication(stepId: string, name: string, selector: PublicationSelector): Promise<Publication> {
      return lifecycleValue(await this.#native.publication(stepId, name, JSON.stringify(selector)));
    }

    /**
     * Plan the download of a file publication, or of the directory publication
     * file `selector.path` names.
     *
     * @throws {@link WyrdError} validation for a JSON publication, a path on a
     * file, or a missing or unlisted directory path, and the errors of
     * {@link Execution.publication}.
     */
    async download(stepId: string, name: string, selector: PublicationSelector): Promise<DownloadInitResponse> {
      return lifecycleValue(await this.#native.download(stepId, name, JSON.stringify(selector)));
    }

    /**
     * Cancel the execution durably; a terminal execution keeps its status, so
     * a repeated cancel answers the same.
     *
     * @throws {@link WyrdError} not-found for an execution not visible to the
     * caller, and `verifier:run` denial.
     */
    async cancel(): Promise<CancelExecutionResponse> {
      return lifecycleValue(await this.#native.cancel());
    }

    /**
     * Approve or reject a pending approval occurrence, one of
     * {@link Execution.status}'s `approvals`, and return its receipt once the
     * decision is durable; the same execution then continues. The same
     * decision and reason again return the same receipt.
     *
     * @param approvalId - The pending occurrence's `approval_id`.
     * @param decision - `approved` or `rejected`.
     * @param reason - Why, recorded with the decision.
     * @returns The receipt: `approval_id`, `status`, `actor_id`, `decided_at`, `reason`.
     * @throws {@link WyrdError} `WYRD_PERMISSION_403_DENIED_RBAC` without
     * `verifier:approve` on the execution's Verifier;
     * `WYRD_VERIFICATION_404_APPROVAL_NOT_FOUND` for an occurrence the
     * execution never reached; `WYRD_VERIFICATION_409_APPROVAL_NOT_PENDING` once
     * another decision was accepted or the execution ended or expired.
     */
    async decide(approvalId: ApprovalId, decision: ApprovalDecision, reason?: string): Promise<ApprovalReceipt> {
      return lifecycleValue(await this.#native.decide(approvalId, decision, reason));
    }

    /**
     * Read what the completed execution ran: each requirement's authored
     * check and provenance, every step, and the pinned evidence, beside the
     * same judgments as its result. One read, never polled; no Prompt is
     * compiled to decode it.
     *
     * @throws {@link WyrdError} `WYRD_VERIFICATION_404_EXECUTION_NOT_FOUND` when
     * no complete details are visible to the caller, `verifier:read` denial,
     * and the transport failure.
     */
    async details(): Promise<VerificationDetails> {
      return lifecycleValue(await this.#native.details());
    }

    /**
     * {@link Execution.details}, with each present custom `data` parsed by
     * `parser`.
     *
     * @param parser - Parses each present `data`, such as a Zod schema.
     * @throws {@link WyrdError} the errors of {@link Execution.details}, then
     * `WYRD_SDK_422_VERIFICATION_DATA_INVALID` when present data does not parse.
     */
    async detailsTyped<T>(parser: VerdictDataParser<T>): Promise<VerificationDetails<T>> {
      const details = await this.details();
      return {
        ...details,
        outcome: { ...details.outcome, requirements: typedRequirements(details.outcome.requirements, parser) },
      };
    }
  }
}

/**
 * Caller-table writes attributed to one scoped {@link Run}.
 *
 * Every row carries the view's Card UID and the run's `runId`. Resolving a
 * write is buffered submission, not a durable acknowledgement: a successful
 * {@link WyrdState.shutdown} drains the queue.
 */
export class RunBifrost {
  readonly #native: NativeRun;

  private constructor(native: NativeRun) {
    this.#native = native;
  }

  /** @internal Wrap the native run this surface writes through. */
  static fromNative(native: NativeRun): RunBifrost {
    return new RunBifrost(native);
  }

  /**
   * Buffer one row for the state's active table: the root Service's sole
   * declared table, else the one bound by `startBifrost({ table })` or
   * {@link WyrdState.useTableByName}. It was described when bound, so this
   * awaits no lookup. The row is durable only once {@link WyrdState.shutdown}
   * succeeds.
   *
   * @param row - One JSON row matching the active table's columns.
   * @throws a {@link WyrdError} `WYRD_VALA_412_NO_ACTIVE_TABLE` when no table is
   * active, and otherwise as {@link RunBifrost.writeTo}.
   */
  async write(row: unknown): Promise<void> {
    lifecycleValue<null>(await this.#native.write(undefined, strictJson("row", row)));
  }

  /**
   * Buffer one row for a named `bifrost.datasets.<name>` table, leaving the
   * active table unchanged, so concurrent runs may each write their own.
   *
   * The first call for a table describes it; later calls reuse the cached
   * schema and producer, so only the first awaits a lookup. The row is durable
   * only once {@link WyrdState.shutdown} succeeds.
   *
   * @param table - The table's `bifrost.datasets.<name>`.
   * @param row - One JSON row matching the table's columns.
   * @throws a {@link WyrdError} for a table outside `bifrost.datasets`, an unknown
   * or unauthorized table, before startup, or after shutdown.
   */
  async writeTo(table: string, row: unknown): Promise<void> {
    lifecycleValue<null>(await this.#native.write(table, strictJson("row", row)));
  }
}

/**
 * The Verifier execution and submission available on one scoped {@link Run}.
 */
export class Observe {
  readonly #native: NativeRun;

  private constructor(native: NativeRun) {
    this.#native = native;
  }

  /** @internal Wrap the native run this surface emits through. */
  static fromNative(native: NativeRun): Observe {
    return new Observe(native);
  }

  /**
   * Execute a bound Verifier now on named slot values and return its result.
   *
   * `verifier` names a Verifier bound to this view's subject. Files are hashed
   * and uploaded during the call. A `failed` verdict resolves normally; the
   * request is never replayed.
   *
   * @param verifier - The bound Verifier's name.
   * @param inputs - Values keyed by input slot name, or the one value of a
   * single-slot Verifier: a scalar, array, `verify.File`, or `verify.ArtifactRef`.
   * @param options - `{ positional: true }` passes a JSON object whole as that
   * one value; `group_id` names the caller group the execution belongs to.
   * @throws a {@link WyrdError}: `WYRD_SDK_404_UNKNOWN_VERIFIER`,
   * `WYRD_VERIFICATION_400_INPUT_INVALID`, `WYRD_VERIFICATION_413_INPUT_TOO_LARGE`,
   * `WYRD_VERIFICATION_422_INPUT_UNSUPPORTED` for a scheduled-window Verifier,
   * or the server's refusal.
   */
  async verify(
    verifier: string,
    inputs: VerifierInput | VerifierInputs,
    options?: VerifierInputOptions,
  ): Promise<VerificationResult> {
    return withVerdict(
      lifecycleValue<WireResult>(await this.#native.verify(verifier, nativeInputs(inputs, options), options?.group_id)),
    );
  }

  /**
   * {@link Observe.verify}, with every requirement's custom `data` parsed by
   * `parser` after the ordinary execution; a mismatch never repeats it.
   *
   * @param verifier - The bound Verifier's name.
   * @param inputs - As {@link Observe.verify}.
   * @param parser - Parses each present `data`, such as a Zod schema.
   * @param options - As {@link Observe.verify}.
   * @throws a {@link WyrdError}: the errors of {@link Observe.verify}, then
   * `WYRD_SDK_422_VERIFICATION_DATA_INVALID` when present data does not parse.
   */
  async verifyTyped<T>(
    verifier: string,
    inputs: VerifierInput | VerifierInputs,
    parser: VerdictDataParser<T>,
    options?: VerifierInputOptions,
  ): Promise<VerificationResult<T>> {
    return typedResult(await this.verify(verifier, inputs, options), parser);
  }

  /**
   * Submit slot values: Window samples are recorded for the Verifier's
   * schedule, and Run evidence is queued for one execution. Acceptance confirms
   * durable admission; read the outcome through the execution's `wait`.
   *
   * @param verifier - The bound Verifier's name.
   * @param inputs - As {@link Observe.verify}.
   * @param options - As {@link Observe.verify}.
   * @throws a {@link WyrdError} for the input refusals of {@link Observe.verify},
   * the Bifrost lifecycle refusals for samples, or the server's refusal.
   */
  async submit(
    verifier: string,
    inputs: VerifierInput | VerifierInputs,
    options?: VerifierInputOptions,
  ): Promise<Submission> {
    const submission = await this.#native.submit(verifier, nativeInputs(inputs, options), options?.group_id);
    if (submission.execution == null && submission.error == null) {
      return { kind: "recorded" };
    }
    const execution = nativeHandle(submission.execution, submission.error);
    return { kind: "queued", execution: verify.Execution.fromNative(execution) };
  }
}

/**
 * One invocation, and one Card-scoped view of it.
 *
 * Reached through {@link WyrdState.run}. Opening a run is local: no network IO
 * and no server-side Run resource. Views are immutable — {@link Run.forCard}
 * returns a sibling instead of retargeting this one — so concurrent emits
 * cannot observe a moved subject.
 */
export class Run {
  readonly #native: NativeRun;
  /** The state this view was opened on, so only its `httpAuth` adopts the view. */
  readonly #state: WyrdState | undefined;

  private constructor(native: NativeRun, state: WyrdState | undefined) {
    this.#native = native;
    this.#state = state;
  }

  /** @internal Unwrap one closed native open result of `state`. */
  static fromOpen(open: NativeRunOpen, state?: WyrdState): Run {
    return new Run(nativeHandle(open.run, open.error), state);
  }

  /** The UUIDv7 invocation identity this run and every view of it share. */
  get runId(): string {
    return this.#native.runId;
  }

  /**
   * The alias this view was opened with; {@link WyrdState.cardRef} returns
   * its exact typed reference.
   */
  get alias(): string {
    return this.#native.alias;
  }

  /** The verification and submission surface for this view. */
  get observe(): Observe {
    return Observe.fromNative(this.#native);
  }

  /** The caller-table write surface for this view. */
  get bifrost(): RunBifrost {
    return RunBifrost.fromNative(this.#native);
  }

  /**
   * An immutable sibling view scoped to a registered alias.
   *
   * @param alias - A bundle alias.
   * @returns The sibling view, sharing this run's `runId`.
   * @throws a {@link WyrdError} when the bundle does not register `alias`. No
   * network IO occurs.
   */
  forCard(alias: string): Run {
    return Run.fromOpen(this.#native.forCard(alias), this.#state);
  }

  /**
   * Run `fn` inside this view's scope: spans started in it, across awaits,
   * carry this run and Card once {@link WyrdState.configure} installed
   * telemetry, and requests through the state's {@link WyrdState.httpAuth}
   * carry this run and Card. Without `@opentelemetry/api` spans are untouched.
   *
   * @param fn - The work to scope.
   * @returns What `fn` returns.
   */
  scope<T>(fn: () => T): T {
    const entry: ScopedRun = { state: this.#state, cardUid: this.#native.subjectUid, runId: this.#native.runId };
    return STATE_RUNS.run([...(STATE_RUNS.getStore() ?? []), entry], () => {
      const api = otel();
      if (api === null) {
        return fn();
      }
      const scoped = api.context
        .active()
        .setValue(api.createContextKey("wyrd.run_scope"), [this.#native.subjectUid, this.#native.runId]);
      return api.context.with(scoped, fn);
    });
  }
}

/**
 * A hydrated Prompt Card: its stored envelope, exact registered identity, and
 * the metadata the shared Rust runtime derives from its spec. The derived
 * fields are read-only views; they are never stored or sent back.
 */
export interface PromptCard extends RegisteredPromptCard {
  /** The exact reference, carrying the registered version and UID. */
  readonly ref: CardRef;
  /** Text placeholder names rendering requires, in first-appearance order. */
  readonly variables: readonly string[];
  /** Media placeholder names (`${media:name}`) left to bind. */
  readonly mediaVariables: readonly string[];
  /** The declared structured-output JSON Schema; `null` for a plain-text Prompt. */
  readonly responseSchema: Readonly<Record<string, JsonValue>> | null;
  /** The structured-output schema name; `null` for a plain-text Prompt. */
  readonly responseSchemaName: string | null;
}

/** The native projection of a hydrated Prompt: its envelope plus derived metadata. */
interface NativeHydratedPrompt {
  card: RegisteredPromptCard;
  variables: string[];
  media_variables: string[];
  response_schema: Readonly<Record<string, JsonValue>> | null;
  response_schema_name: string | null;
}

/** Shape a native hydrated Prompt projection as the public {@link PromptCard}. */
function promptCard(prompt: NativeHydratedPrompt, ref: CardRef): PromptCard {
  return {
    ...prompt.card,
    ref,
    variables: prompt.variables,
    mediaVariables: prompt.media_variables,
    responseSchema: prompt.response_schema,
    responseSchemaName: prompt.response_schema_name,
  };
}

/** A hydrated Agent Card, navigable to the registered Prompt Card it pins. */
export interface AgentCard extends RegisteredAgentCard {
  /** The exact Prompt reference the Agent's spec stores. */
  readonly promptRef: CardRef;
  /** The hydrated Prompt Card this Agent pins; a local read. */
  prompt(): PromptCard;
}

/** A Card {@link WyrdState.get} returns, discriminated by `kind`. */
export type HydratedCard = AgentCard | PromptCard | Exclude<RegisteredCard, RegisteredAgentCard | RegisteredPromptCard>;

/**
 * The fields of an Agents SDK span's data the processor reads. Declared here,
 * not imported, so the package's types never require the optional
 * `@openai/agents-core`; every one of its `SpanData` values is assignable.
 */
interface AgentsSpanData {
  readonly type: string;
  readonly name?: unknown;
  readonly model?: unknown;
  readonly usage?: AgentsUsage;
  readonly _response?: { readonly model?: unknown; readonly usage?: AgentsUsage };
}

/** The token counts an Agents SDK model span may supply. */
interface AgentsUsage {
  readonly input_tokens?: unknown;
  readonly output_tokens?: unknown;
}

/** The fields of an Agents SDK span the processor reads. */
interface AgentsSpan {
  readonly traceId: string;
  readonly spanId: string;
  readonly parentId: string | null;
  readonly spanData: AgentsSpanData;
  readonly error: unknown;
  readonly startedAt: string | null;
  readonly endedAt: string | null;
}

/** The fields of an Agents SDK trace the processor reads. */
interface AgentsTrace {
  readonly traceId: string;
  readonly name: string;
}

/**
 * An OpenAI Agents SDK trace processor that records each Agents SDK trace and
 * span as an OpenTelemetry span on the global tracer provider.
 *
 * Pass it to the Agents SDK yourself: `addTraceProcessor` keeps the SDK's
 * default OpenAI exporter alongside it, `setTraceProcessors` replaces it. Wyrd
 * never registers it. Spans export wherever the application's OpenTelemetry
 * pipeline does.
 *
 * An SDK trace becomes a span started in the active context, so it nests
 * under any enclosing OpenTelemetry span and carries the {@link Run.scope}
 * active when it started; each SDK span becomes a child of its SDK parent,
 * else its trace. Framework timestamps are kept when valid. Agent, tool, and
 * model spans follow the GenAI conventions for operation, agent and tool
 * name, model, and token usage, read when the span ends. Prompts, completions,
 * tool arguments and results, and error messages are never recorded: an SDK
 * error sets ERROR status and `error.type` only.
 *
 * A repeated start is ignored, as are ends with no start and every callback
 * after {@link WyrdAgentsTraceProcessor.shutdown}, which ends unfinished spans
 * with ERROR. Neither `shutdown` nor `forceFlush` touches the provider.
 * Without `@opentelemetry/api` installed it records nothing.
 */
export class WyrdAgentsTraceProcessor {
  /** The OpenTelemetry span for each open SDK trace or span, by SDK id. */
  readonly #open = new Map<string, OtelSpan>();
  /** Set by {@link WyrdAgentsTraceProcessor.shutdown}; later callbacks are ignored. */
  #closed = false;

  /** Start the span for `trace` in the active context. */
  async onTraceStart(trace: AgentsTrace): Promise<void> {
    this.#start(trace.traceId, [], trace.name, null);
  }

  /** End the span for `trace`. */
  async onTraceEnd(trace: AgentsTrace): Promise<void> {
    this.#end(trace.traceId, undefined, null);
  }

  /** Start a child of `span`'s SDK parent, else its trace, else the active context. */
  async onSpanStart(span: AgentsSpan): Promise<void> {
    const parents = span.parentId ? [span.parentId, span.traceId] : [span.traceId];
    this.#start(span.spanId, parents, agentsSpanName(span.spanData), span.startedAt);
  }

  /** Record `span`'s GenAI attributes and error status, then end it. */
  async onSpanEnd(span: AgentsSpan): Promise<void> {
    this.#end(span.spanId, span, span.endedAt);
  }

  /** End every unfinished span with ERROR and ignore later callbacks. */
  async shutdown(): Promise<void> {
    this.#closed = true;
    for (const span of this.#open.values()) {
      span.setStatus({ code: 2 /* SpanStatusCode.ERROR */, message: AGENTS_INTERRUPTED });
      span.end();
    }
    this.#open.clear();
  }

  /** Nothing to flush: the application's tracer provider owns export. */
  async forceFlush(): Promise<void> {}

  /**
   * Start the span for SDK id `id` under the first open SDK id in `parents`,
   * placed in the active context so the Run scope is the one active now.
   */
  #start(id: string, parents: readonly string[], name: string, startedAt: string | null): void {
    const api = otel();
    if (api === null || this.#closed || this.#open.has(id)) {
      return;
    }
    const parent = parents.map((candidate) => this.#open.get(candidate)).find((span) => span !== undefined);
    const active = api.context.active();
    const parentContext = parent === undefined ? active : api.trace.setSpan(active, parent);
    const span = api.trace
      .getTracer("wyrd.agents")
      .startSpan(name, { startTime: agentsTime(startedAt) }, parentContext);
    this.#open.set(id, span);
  }

  /** Record `span`'s final data on, and end, the open span for SDK id `id`. */
  #end(id: string, span: AgentsSpan | undefined, endedAt: string | null): void {
    const open = this.#open.get(id);
    if (open === undefined) {
      return;
    }
    this.#open.delete(id);
    if (span !== undefined) {
      const { name, attributes } = agentsGenAi(span.spanData);
      if (name !== undefined) {
        open.updateName(name);
      }
      open.setAttributes(attributes);
      if (span.error != null) {
        open.setAttribute("error.type", "_OTHER");
        open.setStatus({ code: 2 /* SpanStatusCode.ERROR */ });
      }
    }
    open.end(agentsTime(endedAt));
  }
}

/**
 * Classify a rejected `forceFlush` without reading any message into the
 * result. OpenTelemetry JS rejects with an array of per-processor errors and
 * marks an expired bound only in the message text, so a `TimeoutError` name or
 * a message naming the timeout is a timeout; the cause is the error type name.
 */
function telemetryFlushFailure(rejection: unknown): { timedOut: boolean; cause: string } {
  const errors = Array.isArray(rejection) ? rejection : [rejection];
  // ponytail: OTEL JS has no typed timeout error; match its message until it exports one.
  const timedOut = errors.some(
    (error) => error instanceof Error && (error.name === "TimeoutError" || /timeout/i.test(error.message)),
  );
  const first: unknown = errors[0];
  const cause = first instanceof Error ? first.name : typeof first;
  return { timedOut, cause: timedOut ? `forceFlush timed out (${cause})` : cause };
}

/** The fixed, payload-free status description of a span ended by processor shutdown. */
const AGENTS_INTERRUPTED = "span did not finish before the trace processor shut down";

/** An SDK ISO-8601 timestamp as epoch milliseconds, or `undefined` for callback time. */
function agentsTime(timestamp: string | null | undefined): number | undefined {
  const millis = timestamp == null ? Number.NaN : Date.parse(timestamp);
  return Number.isFinite(millis) ? millis : undefined;
}

/** The GenAI start-time span name for agent and tool spans, else the SDK name or type. */
function agentsSpanName(data: AgentsSpanData): string {
  const name = typeof data.name === "string" && data.name !== "" ? data.name : undefined;
  if (data.type === "agent" && name !== undefined) {
    return `invoke_agent ${name}`;
  }
  if (data.type === "function" && name !== undefined) {
    return `execute_tool ${name}`;
  }
  return name ?? data.type;
}

/**
 * The final span name, if it changes, and the GenAI attributes `data`
 * supplies. Only identity, model, and token counts are read; content never is.
 */
function agentsGenAi(data: AgentsSpanData): { name?: string; attributes: Record<string, string | number> } {
  if (data.type === "agent") {
    return {
      attributes: suppliedAttributes({ "gen_ai.operation.name": "invoke_agent", "gen_ai.agent.name": data.name }),
    };
  }
  if (data.type === "function") {
    return {
      attributes: suppliedAttributes({ "gen_ai.operation.name": "execute_tool", "gen_ai.tool.name": data.name }),
    };
  }
  const call = data.type === "generation" ? data : data.type === "response" ? data._response : undefined;
  if (call === undefined) {
    return { attributes: {} };
  }
  const attributes = suppliedAttributes({
    "gen_ai.operation.name": "chat",
    "gen_ai.request.model": call.model,
    "gen_ai.usage.input_tokens": call.usage?.input_tokens,
    "gen_ai.usage.output_tokens": call.usage?.output_tokens,
  });
  return { name: typeof call.model === "string" && call.model !== "" ? `chat ${call.model}` : "chat", attributes };
}

/** The string and number values of `supplied`; any other value is omitted. */
function suppliedAttributes(supplied: Record<string, unknown>): Record<string, string | number> {
  const attributes: Record<string, string | number> = {};
  for (const [key, value] of Object.entries(supplied)) {
    if (typeof value === "string" || typeof value === "number") {
      attributes[key] = value;
    }
  }
  return attributes;
}

/** The explicit fields {@link WyrdState.configure} fixes, and whether it installs telemetry; omitted ones default. */
export type ConfigureOptions = {
  /** The loaded Service's name; must match it. */
  readonly serviceName?: string;
  /** The loaded Service's exact version; must match it. */
  readonly serviceVersion?: string;
  /** The deployment environment correlation tag copied onto rows; it never selects or refuses execution. */
  readonly deploymentEnvironment?: string;
  /** Whether to install Wyrd's managed tracer provider; default `true`. */
  readonly telemetry?: boolean;
};

/**
 * Offline view of a hydrated Card bundle over the shared Rust `WyrdState`.
 *
 * Reads never contact Wyrd; an unknown alias or invalid bundle throws a
 * structured {@link WyrdError}. The state's identity is fixed when it is
 * created: Bifrost startup and every verify run as its client.
 */
export class WyrdState {
  readonly #native: NativeWyrdState;
  /** The tracer provider {@link WyrdState.configure} installed. */
  #telemetry: { forceFlush(): Promise<void> } | undefined;

  /**
   * Flush completed spans from the provider {@link WyrdState.configure}
   * installed, within its configured `forceFlushTimeoutMillis`. Resolves to
   * the payload-free failure, or `undefined` when there is no managed provider
   * or it flushed; never rejects.
   */
  async #flushTelemetry(): Promise<{ timedOut: boolean; cause: string } | undefined> {
    try {
      await this.#telemetry?.forceFlush();
      return undefined;
    } catch (error) {
      return telemetryFlushFailure(error);
    }
  }

  /**
   * Throw the managed telemetry failure, carrying the native drain's code,
   * else the native drain's own error.
   */
  static #settle(telemetry: { timedOut: boolean; cause: string } | undefined, native: NativeLifecycleResult): void {
    if (telemetry !== undefined) {
      throw projectedError(telemetryFlushError(telemetry.timedOut, telemetry.cause, native.errorCode ?? null));
    }
    lifecycleValue<null>(native);
  }

  private constructor(native: NativeWyrdState) {
    this.#native = native;
  }

  /**
   * Load and validate one Card bundle.
   *
   * @param path - The bundle directory {@link Cards.pull} published.
   * @param options - `client`, whose principal every server call of this
   * state runs as; omitted, the ambient client is resolved once, at the first
   * server call, and kept.
   * @returns The loaded state.
   * @throws {@link WyrdError} for an incomplete, malformed, or inconsistent
   * bundle.
   */
  static fromPath(path: string, options: ClientOptions = {}): WyrdState {
    const state = new WyrdState(
      options.client === undefined ? openWyrdState(path) : wyrdClientNative(options.client).openWyrdState(path),
    );
    void state.rootRef;
    return state;
  }

  /**
   * Declare a Card file or an authored Card graph and return the state of its
   * graph, ready to run.
   *
   * The file and the files its `./path` references name, or the authored Card
   * and everything it references, are declared as {@link Cards.declare}
   * declares them, under
   * the registry's usual version rules, so an unchanged rerun declares
   * nothing new; the declared graph is then pulled and loaded as
   * {@link WyrdState.fromPath} loads a bundle. Every call runs as one client.
   * Without `bundleDir` the graph is held in memory and no files are kept.
   *
   * @param root - The root Service: its Card file, or an authored Card from
   * the `verify` namespace, copied as it is now.
   * @param options - `client`, whose principal every call runs as (omitted,
   * the ambient client), and `bundleDir`, a directory the complete bundle is
   * published to and kept in, loadable offline with {@link WyrdState.fromPath}.
   * @returns The ready state.
   * @throws {@link WyrdError} `WYRD_LOADER_400_INVALID_ENVELOPE` for an
   * unreadable or invalid Card file, the registry's refusal (such as
   * `WYRD_REGISTRY_409_SPEC_DRIFT` or `WYRD_PERMISSION_403_DENIED_RBAC`), or a
   * {@link WyrdState.fromPath} error. A refusal after the registry accepted
   * the declaration leaves it declared.
   */
  static async declare(
    root: string | AuthoredCard,
    options: ClientOptions & { readonly bundleDir?: string } = {},
  ): Promise<WyrdState> {
    const client = wyrdClientNative(clientOf(options));
    const declared =
      typeof root === "string"
        ? await client.declareWyrdState(root, options.bundleDir)
        : await client.declareAuthoredWyrdState(authoredOf(root), options.bundleDir);
    return new WyrdState(nativeHandle(declared.state, declared.error));
  }

  /** The exact root Card reference. */
  get rootRef(): CardRef {
    return lifecycleValue<CardRef>(this.#native.rootRef());
  }

  /** The root Service Card the bundle was hydrated from, as stored. */
  get service(): RegisteredServiceCard {
    return lifecycleValue<RegisteredServiceCard>(this.#native.service());
  }

  /** Every persisted alias in stable sorted order. */
  get aliases(): readonly string[] {
    return lifecycleValue<string[]>(this.#native.aliases());
  }

  /**
   * The stored Card envelope for an alias.
   *
   * @param alias - A bundle alias.
   * @returns The envelope.
   * @throws {@link WyrdError} `WYRD_SDK_404_UNKNOWN_ALIAS` for an unknown alias.
   */
  card(alias: string): RegisteredCard {
    return lifecycleValue<RegisteredCard>(this.#native.card(alias));
  }

  /**
   * The exact Card reference for an alias.
   *
   * @param alias - A bundle alias.
   * @returns The exact reference.
   * @throws {@link WyrdError} `WYRD_SDK_404_UNKNOWN_ALIAS` for an unknown alias.
   */
  cardRef(alias: string): CardRef {
    return lifecycleValue<CardRef>(this.#native.cardRef(alias));
  }

  /**
   * The Verifier Card an alias names.
   *
   * @param alias - A bundle alias of a Verifier Card.
   * @returns The envelope; its building blocks are `spec.inputs`,
   * `spec.steps`, `spec.requirements`, `spec.decide`, and
   * `spec.context_capture`.
   * @throws {@link WyrdError} `WYRD_SDK_404_UNKNOWN_ALIAS` for an unknown
   * alias, or `WYRD_SDK_400_CARD_KIND_MISMATCH` for another kind.
   */
  verifier(alias: string): RegisteredVerifierCard {
    return lifecycleValue<RegisteredVerifierCard>(this.#native.verifier(alias));
  }

  /**
   * The hydrated Card an alias names, discriminated by `kind`.
   *
   * Agents and Prompts are their hydrated {@link AgentCard} and
   * {@link PromptCard}; every other kind is its stored envelope. A local read.
   *
   * @param alias - A bundle alias.
   * @returns The hydrated Card; narrow it by `kind`.
   * @throws {@link WyrdError} `WYRD_SDK_404_UNKNOWN_ALIAS` for an unknown alias.
   */
  get(alias: string): HydratedCard {
    const { kind } = this.cardRef(alias);
    if (kind === "Agent") {
      return this.agent(alias);
    }
    if (kind === "Prompt") {
      return this.prompt(alias);
    }
    return lifecycleValue<HydratedCard>(this.#native.card(alias));
  }

  /**
   * The hydrated Agent Card an alias names.
   *
   * @param alias - A bundle alias of an Agent Card.
   * @returns The envelope, navigable to its Prompt Card by `prompt()`.
   * @throws {@link WyrdError} as {@link WyrdState.verifier}.
   */
  agent(alias: string): AgentCard {
    const {
      card,
      prompt_ref: promptRef,
      prompt,
    } = lifecycleValue<{
      card: RegisteredAgentCard;
      prompt_ref: CardRef;
      prompt: NativeHydratedPrompt;
    }>(this.#native.agent(alias));
    const hydrated = promptCard(prompt, promptRef);
    return { ...card, promptRef, prompt: () => hydrated };
  }

  /**
   * The hydrated Prompt Card an alias names.
   *
   * @param alias - A bundle alias of a Prompt Card.
   * @returns The envelope with its exact identity at `ref` and its derived metadata.
   * @throws {@link WyrdError} as {@link WyrdState.verifier}.
   */
  prompt(alias: string): PromptCard {
    return promptCard(lifecycleValue<NativeHydratedPrompt>(this.#native.prompt(alias)), this.cardRef(alias));
  }

  /**
   * The Model Card an alias names.
   *
   * @param alias - A bundle alias of a Model Card.
   * @returns The envelope.
   * @throws {@link WyrdError} as {@link WyrdState.verifier}.
   */
  model(alias: string): RegisteredModelCard {
    return lifecycleValue<RegisteredModelCard>(this.#native.model(alias));
  }

  /**
   * The Data Card an alias names.
   *
   * @param alias - A bundle alias of a Data Card.
   * @returns The envelope.
   * @throws {@link WyrdError} as {@link WyrdState.verifier}.
   */
  data(alias: string): RegisteredDataCard {
    return lifecycleValue<RegisteredDataCard>(this.#native.data(alias));
  }

  /**
   * Connect this state's one Bifrost writer and describe the fixed table.
   *
   * Runs as the state's client. Startup describes `bifrost.drift.observations`
   * before resolving, so submitted samples can never enqueue against a
   * missing, unauthorized, or incompatible system table.
   *
   * @param options - `table` is the active table {@link RunBifrost.write}
   * writes, in place of the root Service's sole declared table, which is
   * active when `table` is omitted.
   * `clientByteLimitBytes` overrides the handle-wide ingestion byte budget
   * (256 MiB by default).
   * @throws {@link WyrdError} for a second start, a closed state, a byte
   * budget too small to seal one message (`WYRD_CLIENT_400_CONFIG_INVALID`), a
   * missing credential, an undialable ingest channel, or a fixed table that is
   * absent, unauthorized, or incompatible.
   */
  async startBifrost(
    options: { readonly table?: TableConfig; readonly clientByteLimitBytes?: number } = {},
  ): Promise<void> {
    lifecycleValue<null>(await this.#native.startBifrost(options.table?.native, options.clientByteLimitBytes));
  }

  /**
   * Bind a registered table as the active table {@link RunBifrost.write}
   * writes, describing it first. Every run of this state shares it; the
   * previous table's buffered rows still drain. Runs writing different tables
   * concurrently use {@link RunBifrost.writeTo} instead.
   *
   * @param table - The registered `<namespace>.<name>` table.
   * @throws {@link WyrdError} before startup, after shutdown, or for an
   * unknown, unauthorized, or unavailable table.
   */
  async useTableByName(table: string): Promise<void> {
    lifecycleValue<null>(await this.#native.useTableByName(table));
  }

  /** Install the managed tracer provider {@link WyrdState.configure} documents. */
  async #startTelemetry(): Promise<void> {
    const native = this.#native.client();
    const client = WyrdClient.fromNative(nativeHandle(native.client, native.error));
    const { startTelemetry } = await import("./otel.js");
    const provider = startTelemetry(client, this.rootRef, this.deploymentEnvironment);
    if (provider === undefined) {
      throw projectedError(telemetryProviderExists());
    }
    this.#telemetry = provider;
  }

  /**
   * Open one invocation over this state, targeting `alias` or the root Service.
   *
   * Local only: no network IO and no server-side Run resource. `alias`
   * selects a registered Card before the run mints its `runId`; later
   * {@link Run.forCard} views share that id.
   *
   * @param alias - A bundle alias; omitted, the root Service.
   * @returns The run's view of that Card.
   * @throws {@link WyrdError} when `alias` is not registered in this bundle.
   */
  run(alias?: string): Run {
    return Run.fromOpen(this.#native.run(alias), this);
  }

  /**
   * Fix this state's Service release and deployment environment before its
   * first use, then, unless `telemetry` is `false`, install the global
   * OpenTelemetry tracer provider exporting spans to Wyrd.
   *
   * Omitted `serviceName` and `serviceVersion` default to the loaded Service;
   * an omitted `deploymentEnvironment` defaults to a non-empty
   * `WYRD_DEPLOYMENT_ENVIRONMENT`, else stays `undefined`. Without a call, the
   * first Run, client, Bifrost, or shutdown use applies the same defaults and
   * installs no telemetry. Another loaded state keeps its own configuration.
   *
   * The provider's resource names the root Service's name and version and the
   * configured `deployment.environment.name`. Spans export through the stock
   * OTLP/HTTP exporter `spanExporter` builds, which asks the client for a
   * fresh access token on every export; spans started inside
   * {@link Run.scope} carry that run and Card. Node's `AsyncLocalStorage`
   * context manager is registered unless the application registered one, and
   * {@link WyrdState.shutdown} flushes only this provider. Telemetry needs the
   * optional `@opentelemetry/api`, `@opentelemetry/context-async-hooks`,
   * `@opentelemetry/resources`, `@opentelemetry/sdk-trace-base`, and
   * `@opentelemetry/exporter-trace-otlp-proto` peers. The configuration is
   * fixed before the provider installs, so a failed install is fixed in code,
   * not by configuring again.
   *
   * @param options - The explicit name, version, and environment, and
   * `telemetry: false` when the application owns its tracer provider (add
   * `spanExporter` to it instead).
   * @throws {@link WyrdError} `WYRD_SDK_409_STATE_CONFIG_FROZEN` once
   * configuration is fixed, even after shutdown;
   * `WYRD_CLIENT_400_CONFIG_INVALID` for an empty field or a mismatched name
   * or version; `WYRD_SDK_409_TELEMETRY_PROVIDER_EXISTS` when a global tracer
   * provider is already registered; or the credential error when the state's
   * client cannot resolve.
   */
  async configure(options: ConfigureOptions = {}): Promise<void> {
    lifecycleValue<null>(
      this.#native.configure({
        serviceName: options.serviceName,
        serviceVersion: options.serviceVersion,
        deploymentEnvironment: options.deploymentEnvironment,
      }),
    );
    if (options.telemetry ?? true) {
      await this.#startTelemetry();
    }
  }

  /** The configured deployment environment correlation tag, or `undefined`; reading it fixes defaults. */
  get deploymentEnvironment(): string | undefined {
    return lifecycleValue<string | null>(this.#native.deploymentEnvironment()) ?? undefined;
  }

  /**
   * A `fetch` that authenticates every request to Wyrd as this state's client,
   * in this state's context.
   *
   * Hand it to provider clients created once:
   * `new OpenAI({ baseURL, apiKey: "wyrd", fetch: state.httpAuth })`. Each
   * request carries what {@link WyrdClient.httpAuth} sends, plus the Service as
   * `x-wyrd-workload-uid`, the configured `x-wyrd-deployment-environment`, this
   * state's innermost {@link Run.scope} as `wyrd-card-uid` and `wyrd-run-id`
   * (the Service and no Run outside one), and the active W3C trace context
   * unless the request names its own `traceparent`. The context is read when
   * the request starts, before any token refresh. Reading it fixes defaults
   * and resolves the client without network IO.
   *
   * The deployment environment is a pass-through correlation tag, never an
   * identity: the state's configured tag replaces an explicit one, and an
   * unconfigured state sends the request's own tag, if any, unchanged.
   *
   * @returns The authenticating `fetch`; a request rejects with
   * `WYRD_CLIENT_400_CONFIG_INVALID`, before it is sent, when an explicit
   * identity header differs from that context, else as
   * {@link WyrdClient.httpAuth} does.
   * @throws {@link WyrdError} the credential error when the state's client
   * cannot resolve.
   */
  get httpAuth(): typeof fetch {
    const native = this.#native.client();
    const auth = WyrdClient.fromNative(nativeHandle(native.client, native.error)).httpAuth;
    const service = this.rootRef.uid ?? undefined;
    const environment = this.deploymentEnvironment ?? undefined;
    return async (input, init) => {
      const headers = new Headers(init?.headers ?? (input instanceof Request ? input.headers : undefined));
      const run = STATE_RUNS.getStore()?.findLast((entry) => entry.state === this);
      const context: Partial<Record<(typeof CONTEXT_HEADERS)[number], string>> = {
        "x-wyrd-workload-uid": service,
        "wyrd-card-uid": run?.cardUid ?? service,
        "wyrd-run-id": run?.runId,
      };
      for (const name of CONTEXT_HEADERS) {
        const explicit = headers.get(name);
        if (explicit !== null && explicit !== context[name]) {
          throw new WyrdError(
            "WYRD_CLIENT_400_CONFIG_INVALID",
            400,
            "Client configuration is invalid",
            `${name} ${JSON.stringify(explicit)} conflicts with the state-bound context; select the intended state or Run instead`,
            "Correct the client configuration field named in details and rebuild the client.",
            { header: name },
          );
        }
        const value = context[name];
        if (value !== undefined) headers.set(name, value);
      }
      if (environment !== undefined) headers.set("x-wyrd-deployment-environment", environment);
      const trace = headers.has("traceparent") ? null : activeTraceContext();
      if (trace !== null) {
        headers.set("traceparent", trace.traceparent);
        if (trace.tracestate !== undefined) headers.set("tracestate", trace.tracestate);
      }
      return auth(input, { ...init, headers });
    };
  }

  /**
   * Export completed spans from the provider {@link WyrdState.configure}
   * installed, then drain every producer of this state's writer without
   * closing it.
   *
   * The explicit durability barrier for a test or a finite job. The provider
   * flush leaves active spans active, and the native drain is attempted even
   * when it fails. An application's own provider is never touched.
   *
   * @throws a {@link WyrdError}: `WYRD_SDK_504_TELEMETRY_FLUSH_TIMEOUT` or
   * `WYRD_SDK_503_TELEMETRY_FLUSH_FAILED` when the managed provider did not
   * flush, with any drain failure's code as `details.native_code`; otherwise
   * after shutdown, or for the first producer or sink failure. A state that
   * never started Bifrost has no writer to drain.
   */
  async flush(): Promise<void> {
    const telemetry = await this.#flushTelemetry();
    WyrdState.#settle(telemetry, await this.#native.flush());
  }

  /**
   * Drain every producer of this state's writer and close it to writes.
   *
   * Call this once at graceful shutdown, not after each observation: queue
   * admission is not a durable acknowledgement, so an abrupt exit before it
   * resolves can lose pending rows. After an ambiguous failure, retry
   * `shutdown()` on the same state rather than replacing the writer; a
   * successfully closed state stays closed. A tracer provider
   * {@link WyrdState.configure} installed is flushed first but stays
   * installed and usable; the drain is attempted even when that flush fails.
   *
   * @throws a {@link WyrdError}: `WYRD_SDK_504_TELEMETRY_FLUSH_TIMEOUT` or
   * `WYRD_SDK_503_TELEMETRY_FLUSH_FAILED` when the managed provider did not
   * flush, with any drain failure's code as `details.native_code`; otherwise
   * the first producer or sink failure.
   */
  async shutdown(): Promise<void> {
    const telemetry = await this.#flushTelemetry();
    WyrdState.#settle(telemetry, await this.#native.shutdown());
  }
}

/**
 * Tenant gateway administration over the shared Rust `Gateway` handle.
 *
 * Bodies are validated in Rust and by the server; credential reads are always
 * redacted, and failures throw a structured {@link WyrdError}. A decode
 * failure names the argument and its position and quotes none of the body.
 *
 * Provider credential mutation is absent here and on the exported native
 * class beneath it, so no JavaScript value can reach a managed secret write
 * from this SDK. Use the Wyrd CLI or the scoped MCP tool to submit, rotate,
 * revoke, or delete a credential.
 */
export class Gateway {
  readonly #native: NativeGateway;

  private constructor(native: NativeGateway) {
    this.#native = native;
  }

  /**
   * Connect an administration client, completing any credential exchange the client
   * requires before resolving. A presented-as-is bearer or fresh cached token
   * is reused without a request, so a later call may still be refused.
   *
   * @param options - `client` to call the server as; omitted, the ambient
   * client is resolved.
   * @returns The administration client.
   * @throws {@link WyrdError} when the ambient client cannot be resolved or a
   * required credential exchange is refused or unreachable.
   */
  static async connect(options: ClientOptions = {}): Promise<Gateway> {
    const connection = await wyrdClientNative(clientOf(options)).gateway();
    return new Gateway(nativeHandle(connection.handle, connection.error));
  }

  /**
   * Read one redacted provider credential.
   *
   * @param name - The credential's name.
   * @returns The redacted view.
   * @throws {@link WyrdError} for an invalid name, an unknown credential, or a
   * transport or authorization failure.
   */
  async credential(name: string): Promise<ProviderCredentialView> {
    return lifecycleValue(await this.#native.credential(name));
  }

  /**
   * List redacted provider credentials ordered by name.
   *
   * @returns Every redacted view.
   * @throws {@link WyrdError} for a transport or authorization failure.
   */
  async credentials(): Promise<ProviderCredentialView[]> {
    return lifecycleValue(await this.#native.credentials());
  }

  /**
   * Create or replace a provider deployment.
   *
   * @param deployment - The deployment to store under its `name`.
   * @returns The stored deployment.
   * @throws {@link WyrdError} for a malformed body (the body is never quoted),
   * an unknown credential, or a transport or authorization failure.
   */
  async putDeployment(deployment: ProviderDeployment): Promise<ProviderDeployment> {
    return lifecycleValue(await this.#native.putDeployment(JSON.stringify(deployment)));
  }

  /**
   * Read one provider deployment.
   *
   * @param name - The deployment's name.
   * @returns The deployment.
   * @throws {@link WyrdError} for an invalid name, an unknown deployment, or a
   * transport or authorization failure.
   */
  async deployment(name: string): Promise<ProviderDeployment> {
    return lifecycleValue(await this.#native.deployment(name));
  }

  /**
   * List provider deployments ordered by name.
   *
   * @returns Every deployment.
   * @throws {@link WyrdError} for a transport or authorization failure.
   */
  async deployments(): Promise<ProviderDeployment[]> {
    return lifecycleValue(await this.#native.deployments());
  }

  /**
   * Delete a provider deployment; an absent name succeeds.
   *
   * @param name - The deployment's name.
   * @throws {@link WyrdError} for an invalid name or a transport or
   * authorization failure.
   */
  async deleteDeployment(name: string): Promise<void> {
    lifecycleValue<null>(await this.#native.deleteDeployment(name));
  }

  /**
   * Replace the tenant fallback policy.
   *
   * @param policy - The complete new policy.
   * @returns The stored policy.
   * @throws {@link WyrdError} for a malformed policy or a transport or
   * authorization failure.
   */
  async putFallbackPolicy(policy: GatewayFallbackPolicy): Promise<GatewayFallbackPolicy> {
    return lifecycleValue(await this.#native.putFallbackPolicy(JSON.stringify(policy)));
  }

  /**
   * Read the tenant fallback policy, or the default.
   *
   * @returns The stored policy, or the default with no rules.
   * @throws {@link WyrdError} for a transport or authorization failure.
   */
  async fallbackPolicy(): Promise<GatewayFallbackPolicy> {
    return lifecycleValue(await this.#native.fallbackPolicy());
  }

  /**
   * Restore the default fallback policy.
   *
   * @throws {@link WyrdError} for a transport or authorization failure.
   */
  async deleteFallbackPolicy(): Promise<void> {
    lifecycleValue<null>(await this.#native.deleteFallbackPolicy());
  }

  /**
   * Replace the tenant governance policy.
   *
   * @param policy - The complete new policy.
   * @returns The stored policy.
   * @throws {@link WyrdError} for a malformed policy or a transport or
   * authorization failure.
   */
  async putGovernancePolicy(policy: GatewayGovernancePolicy): Promise<GatewayGovernancePolicy> {
    return lifecycleValue(await this.#native.putGovernancePolicy(JSON.stringify(policy)));
  }

  /**
   * Read the tenant governance policy, or the default.
   *
   * @returns The stored policy, or the default.
   * @throws {@link WyrdError} for a transport or authorization failure.
   */
  async governancePolicy(): Promise<GatewayGovernancePolicy> {
    return lifecycleValue(await this.#native.governancePolicy());
  }

  /**
   * Restore the default governance policy.
   *
   * @throws {@link WyrdError} for a transport or authorization failure.
   */
  async deleteGovernancePolicy(): Promise<void> {
    lifecycleValue<null>(await this.#native.deleteGovernancePolicy());
  }

  /**
   * Replace the tenant capture policy.
   *
   * @param policy - The capture mode and, in payload mode, its fields.
   * @returns The stored policy with its version.
   * @throws {@link WyrdError} for a malformed policy or a transport or
   * authorization failure.
   */
  async putCapturePolicy(policy: GatewayCapturePolicyWrite): Promise<GatewayCapturePolicy> {
    return lifecycleValue(await this.#native.putCapturePolicy(JSON.stringify(policy)));
  }

  /**
   * Read the tenant capture policy, or the disabled default.
   *
   * @returns The stored policy, or the disabled default.
   * @throws {@link WyrdError} for a transport or authorization failure.
   */
  async capturePolicy(): Promise<GatewayCapturePolicy> {
    return lifecycleValue(await this.#native.capturePolicy());
  }

  /**
   * Read Gateway status as the answering server's enforcement owners hold
   * it: price catalog freshness, analytics and enforcement prices in force,
   * each quota's limit, consumption, remaining allowance, reset and refusal
   * code, server-local deployment cooldown, and metadata recording health.
   * Consumption is approximate across servers; `null` is unknown.
   *
   * @returns The tenant's Gateway status.
   * @throws {@link WyrdError} without `gateway:read`, or for a transport
   * failure.
   */
  async status(): Promise<GatewayStatusView> {
    return lifecycleValue(await this.#native.status());
  }
}

/** The raw JSON text of one already-serialized JSON value. */
const rawJson = (JSON as unknown as { rawJSON(text: string): unknown }).rawJSON;

/** JSON text of `value` with every `bigint` written as its exact integer. */
function losslessJson(value: unknown): string {
  return JSON.stringify(value, (_key, item: unknown) => (typeof item === "bigint" ? rawJson(item.toString()) : item));
}

/** A tracking read's value, with each integer outside the safe range read as a `bigint`. */
function trackingValue<T>(result: NativeLifecycleResult): T {
  const error = projectedError(result);
  if (error !== undefined) {
    throw error;
  }
  return JSON.parse(result.valueJson ?? "null", (_key, value: unknown, context?: { readonly source?: string }) =>
    typeof value === "number" && !Number.isSafeInteger(value) && /^-?\d+$/.test(context?.source ?? "")
      ? BigInt(context?.source ?? "")
      : value,
  ) as T;
}

/**
 * A parameter value as written: a boolean, a safe-integer `number` or a
 * `bigint` (int), any other `number` (float), a string, or another JSON
 * value. A `number` outside the safe range is a float; pass a `bigint` for
 * an exact 64-bit integer.
 */
export type ParameterInputValue = JsonValue | bigint;

/** A parameter value as read back; an int outside the safe range is a `bigint`. */
export type ParameterValue =
  | Exclude<ParameterValueWire, { readonly type: "int" }>
  | { readonly type: "int"; readonly value: number | bigint };

/** One metric sample as read back; a step outside the safe range is a `bigint`. */
export type MetricPoint = Omit<MetricPointWire, "step"> & { readonly step: number | bigint };

/** Resolved Bifrost table reference returned by {@link ExperimentRun.logTable}. */
export type RunTableOutput = {
  /** Logical output name within the Run. */
  readonly name: string;
  /** Resolved Bifrost table identity. */
  readonly table_uid: string;
  /** Resolved Bifrost table name (`<namespace>.<name>`). */
  readonly table_name: string;
};

/** A Run's summary as read back. */
export type RunSummary = Omit<RunSummaryWire, "parameters" | "metrics"> & {
  readonly parameters: Readonly<Record<string, ParameterValue>>;
  readonly metrics: readonly MetricPoint[];
};

/** A Run read in full. */
export type RunRecord = Omit<RunRecordWire, "parameters" | "metrics"> & {
  readonly parameters: Readonly<Record<string, ParameterValue>>;
  readonly metrics: readonly MetricPoint[];
};

/**
 * `summary` with each JSON parameter holding JSON numbers: the tracking
 * reviver reads every unsafe integer as a `bigint`, which only the signed
 * 64-bit fields carry.
 */
function runRead<T extends { readonly parameters: Readonly<Record<string, ParameterValue>> }>(summary: T): T {
  const parameters = Object.fromEntries(
    Object.entries(summary.parameters).map(([name, parameter]) => [
      name,
      parameter.type === "json"
        ? { type: "json", value: JSON.parse(losslessJson(parameter.value)) as JsonValue }
        : parameter,
    ]),
  );
  return { ...summary, parameters };
}

/** One page of a tracking read. */
export type Page<T> = {
  readonly items: readonly T[];
  readonly next_cursor?: string;
};

/** Metric sample fields as written; `step` defaults to 0 and `timestamp` (RFC 3339) to the logging instant. */
export type MetricInput = {
  readonly name: string;
  readonly value: number;
  readonly step?: number | bigint;
  readonly timestamp?: string;
};

/** Parameter fields as written. */
export type ParameterInput = { readonly name: string; readonly value: ParameterInputValue };

/** One immutable metric sample; validated by the shared Rust client when logged. */
export class Metric implements MetricInput {
  readonly name: string;
  readonly value: number;
  readonly step: number | bigint;
  readonly timestamp?: string;

  /**
   * @param name - The metric name.
   * @param value - The finite sample value.
   * @param options - `step`, nonnegative, 0 by default; `timestamp`, an
   * RFC 3339 instant with an offset, the logging instant by default.
   */
  constructor(
    name: string,
    value: number,
    options: { readonly step?: number | bigint; readonly timestamp?: string } = {},
  ) {
    this.name = name;
    this.value = value;
    this.step = options.step ?? 0;
    if (options.timestamp !== undefined) {
      this.timestamp = options.timestamp;
    }
  }
}

/** A portable table cell: a string, a finite safe-integer or float `number`, a boolean or `null`. */
export type TableCell = string | number | boolean | null;

/**
 * Portable table rows: ordered, unique column names and equal-width rows of
 * {@link TableCell}s; validated by the shared Rust client when logged.
 */
export class TableData {
  readonly columns: readonly string[];
  readonly rows: readonly (readonly TableCell[])[];
  readonly schema?: Schema;

  /**
   * @param columns - The column names, in order.
   * @param rows - The rows, one cell per column.
   * @param options - `schema`, the Arrow column types; omitted, each column is
   * inferred from its non-null cells as `Bool`, `Int64`, `Float64` (also for
   * mixed integers and floats) or `Utf8`. An empty or all-null column, or one
   * of mixed kinds, needs it. Pass an exact 64-bit integer beyond the safe
   * range as an Arrow `Int64` table instead.
   */
  constructor(
    columns: readonly string[],
    rows: readonly (readonly TableCell[])[],
    options: { readonly schema?: Schema } = {},
  ) {
    this.columns = columns;
    this.rows = rows;
    if (options.schema !== undefined) {
      this.schema = options.schema;
    }
  }
}

/** One immutable Run parameter; validated by the shared Rust client when logged. */
export class Parameter implements ParameterInput {
  readonly name: string;
  readonly value: ParameterInputValue;

  /**
   * @param name - The parameter name.
   * @param value - Its value; see {@link ParameterInputValue}.
   */
  constructor(name: string, value: ParameterInputValue) {
    this.name = name;
    this.value = value;
  }
}

/** One parameter in its tagged wire shape, keeping any other field for the shared validation to refuse. */
function parameterWire(parameter: ParameterInput): object {
  const { value } = parameter;
  const tagged = (): unknown => {
    switch (typeof value) {
      case "undefined":
        return undefined;
      case "boolean":
        return { type: "bool", value };
      case "bigint":
        return { type: "int", value };
      case "string":
        return { type: "str", value };
      case "number":
        return { type: Number.isSafeInteger(value) ? "int" : "float", value };
      default:
        return { type: "json", value: jsonSnapshot(`parameters.${parameter.name}`, value).value };
    }
  };
  return { ...parameter, value: tagged() };
}

/** Options naming the Run `startRun` starts. */
export type StartRunOptions = {
  /** Name of the Experiment, declared when missing, or its exact reference. */
  readonly experiment: string | CardRef;
  readonly runName?: string;
  readonly description?: string;
  readonly labels?: Readonly<Record<string, string>>;
  readonly parentRunId?: RunId;
  readonly source?: ExperimentSource;
  /** Sample the producing host's hardware while the Run records; false by default. */
  readonly recordHardware?: boolean;
};

/**
 * Experiment tracking for one client: start or resume Runs and read what they
 * recorded. Obtained from {@link WyrdClient.experiments}.
 */
export class Experiments {
  readonly #native: NativeExperiments;
  readonly #client: WyrdClient;

  /** @internal */
  constructor(native: NativeExperiments, client: WyrdClient) {
    this.#native = native;
    this.#client = client;
  }

  /**
   * Start one Run.
   *
   * @param options - The Experiment and the Run's optional fields.
   * @returns The Run's recording handle; end it, or use {@link Experiments.withRun}.
   * @throws {@link WyrdError} for invalid options or the server's refusal.
   */
  async startRun(options: StartRunOptions): Promise<ExperimentRun> {
    const start = {
      experiment: options.experiment,
      run_name: options.runName,
      description: options.description,
      labels: options.labels,
      parent_run_id: options.parentRunId,
      source: options.source,
    };
    const opened = await this.#native.startRun(JSON.stringify(start), options.recordHardware ?? false);
    return new ExperimentRun(nativeHandle(opened.handle, opened.error), this.#client);
  }

  /**
   * Open a new recording handle for one unfinished Run whose previous writer
   * has stopped. Its accepted history is kept; records the previous writer
   * never delivered are not.
   *
   * @param runId - The Run.
   * @param options - `recordHardware`, false by default.
   * @returns The recording handle.
   * @throws {@link WyrdError} for an unknown or ended Run.
   */
  async resumeRun(runId: RunId, options: { readonly recordHardware?: boolean } = {}): Promise<ExperimentRun> {
    const opened = await this.#native.resumeRun(runId, options.recordHardware ?? false);
    return new ExperimentRun(nativeHandle(opened.handle, opened.error), this.#client);
  }

  /**
   * Start one Run, call `callback` with it, and end it: `finished` when the
   * callback returns, `killed` when it throws an `AbortError`, `failed`
   * for any other error. Ending delivers every queued record first. When
   * the callback fails and ending fails too, both surface as one
   * `AggregateError`, the callback's error first. A Run whose final delivery
   * failed stays `running` and resumable.
   *
   * @param options - As {@link Experiments.startRun}.
   * @param callback - The training work.
   * @returns The callback's value.
   * @throws The callback's error, the cleanup's {@link WyrdError}, or both
   * as an `AggregateError`.
   */
  async withRun<T>(options: StartRunOptions, callback: (run: ExperimentRun) => T | Promise<T>): Promise<T> {
    const run = await this.startRun(options);
    let value: T;
    try {
      value = await callback(run);
    } catch (error) {
      if (runEnded(run)) {
        throw error;
      }
      const status = error instanceof Error && error.name === "AbortError" ? "killed" : "failed";
      const cleanup = await run.end(status).then(
        () => undefined,
        (cleanupError: unknown) => cleanupError,
      );
      throw cleanup === undefined
        ? error
        : new AggregateError([error, cleanup], "the Run's callback and its cleanup both failed");
    }
    if (!runEnded(run)) {
      await run.end();
    }
    return value;
  }

  /**
   * Read one Run in full.
   *
   * @param runId - The Run.
   * @returns The Run.
   * @throws {@link WyrdError} `WYRD_EXPERIMENT_404_RUN_NOT_FOUND` for an unknown Run.
   */
  async getRun(runId: RunId): Promise<RunRecord> {
    return runRead(trackingValue<RunRecord>(await this.#native.getRun(runId)));
  }

  /**
   * Search the Runs the caller may read.
   *
   * @param query - Filters, sort and paging.
   * @returns One page of summaries.
   * @throws {@link WyrdError} for an invalid query.
   */
  async searchRuns(query: RunQuery = {}): Promise<Page<RunSummary>> {
    const page = trackingValue<Page<RunSummary>>(await this.#native.searchRuns(losslessJson(query)));
    return { ...page, items: page.items.map(runRead) };
  }

  /**
   * Read one page of a metric's samples.
   *
   * @param runId - The Run.
   * @param name - The metric name.
   * @param query - Order, time bounds and paging.
   * @returns One page of samples.
   * @throws {@link WyrdError} for an unknown Run or invalid query.
   */
  async getMetricHistory(runId: RunId, name: string, query: MetricHistoryQuery = {}): Promise<Page<MetricPoint>> {
    return trackingValue(await this.#native.getMetricHistory(runId, name, JSON.stringify(query)));
  }

  /**
   * Read one page of a Run's Artifact outputs, current ones by default.
   *
   * @param runId - The Run.
   * @param query - `path`, `history` and paging.
   * @returns One page of outputs.
   * @throws {@link WyrdError} for an unknown Run or invalid query.
   */
  async listArtifacts(runId: RunId, query: RunArtifactsQuery = {}): Promise<Page<RunArtifact>> {
    return trackingValue(await this.#native.listArtifacts(runId, JSON.stringify(query)));
  }

  /**
   * Download and verify the Artifact a Run recorded at `path` into the
   * directory `destination`. A file keeps its basename and a directory its
   * relative paths; an existing `destination` is replaced only after every
   * file verifies. Nothing is recorded on the Run.
   *
   * @param runId - The Run that recorded the output.
   * @param path - The output's exact logical path.
   * @param destination - The directory the Artifact's files are written to.
   * @param options - `artifact`, an exact Artifact recorded at `path`, such as an earlier snapshot; omitted, the
   * path's current one.
   * @returns The bytes written.
   * @throws {@link WyrdError} `WYRD_EXPERIMENT_404_RUN_NOT_FOUND` for an unknown or unreadable Run,
   * `WYRD_EXPERIMENT_422_INVALID_INPUT` for a path without an output or an `artifact` not recorded there, and the
   * download's authorization, transfer and integrity errors.
   */
  async downloadArtifact(
    runId: RunId,
    path: string,
    destination: string,
    options: { readonly artifact?: CardRef } = {},
  ): Promise<DownloadOutcome> {
    const artifact = options.artifact === undefined ? null : JSON.stringify(options.artifact);
    return trackingValue(await this.#native.downloadArtifact(runId, path, destination, artifact));
  }
}

/** What one Artifact download wrote. */
export type DownloadOutcome = {
  /** Total bytes written to the destination. */
  readonly bytes_written: number;
};

/** Whether `end` has been called on `run`, which closes its handle whatever the outcome. */
let runEnded: (run: ExperimentRun) => boolean;

/** Throw the catalog error a synchronous native call returned, if any. */
function queued(error: NativeErrorMetadata | null): void {
  const projected = error === null ? undefined : projectedError(error);
  if (projected !== undefined) {
    throw projected;
  }
}

/**
 * The recording handle of one Run.
 *
 * Metric, parameter, label and description calls validate and queue
 * synchronously; success means local acceptance, and delivery runs in the
 * background. Publication, links and {@link ExperimentRun.end} return
 * Promises. After `end` every call is refused with
 * `WYRD_EXPERIMENT_409_RUN_CLOSED`.
 */
export class ExperimentRun {
  readonly #native: NativeExperimentRun;
  readonly #client: WyrdClient;
  readonly #experimentRef: CardRef;
  #status: RunStatus = "running";
  #ended = false;

  static {
    runEnded = (run) => run.#ended;
  }

  /** @internal */
  constructor(native: NativeExperimentRun, client: WyrdClient) {
    this.#native = native;
    this.#client = client;
    this.#experimentRef = JSON.parse(native.experimentRefJson) as CardRef;
  }

  /** The Run's identity. */
  get runId(): RunId {
    return this.#native.runId;
  }

  /** The exact Experiment the Run belongs to. */
  get experimentRef(): CardRef {
    return this.#experimentRef;
  }

  /** The name the Run was started with. */
  get runName(): string | undefined {
    return this.#native.runName ?? undefined;
  }

  /** `running` until this handle ends the Run. */
  get status(): RunStatus {
    return this.#status;
  }

  /**
   * Queue one metric sample.
   *
   * @param metric - A {@link Metric} or its fields.
   * @throws {@link WyrdError} for an invalid sample, a full queue, or an ended handle.
   */
  logMetric(metric: MetricInput): void {
    this.logMetrics([metric]);
  }

  /**
   * Queue metric samples, all or none: records, or a name-to-value mapping
   * sharing `options`.
   *
   * @param metrics - Records, or a name-to-value mapping.
   * @param options - `step` and `timestamp` of every mapped sample; refused with records.
   * @throws {@link WyrdError} as {@link ExperimentRun.logMetric}.
   */
  logMetrics(
    metrics: readonly MetricInput[] | Readonly<Record<string, number>>,
    options?: { readonly step?: number | bigint; readonly timestamp?: string },
  ): void {
    queued(this.#native.logMetrics(losslessJson(metrics), options === undefined ? null : losslessJson(options)));
  }

  /**
   * Queue one parameter; a different value for a recorded name conflicts.
   *
   * @param parameter - A {@link Parameter} or its fields.
   * @throws {@link WyrdError} for an invalid value, a full queue, or an ended handle.
   */
  logParameter(parameter: ParameterInput): void {
    this.logParameters([parameter]);
  }

  /**
   * Queue parameters, all or none.
   *
   * @param parameters - Records, or a name-to-value mapping.
   * @throws {@link WyrdError} as {@link ExperimentRun.logParameter}.
   */
  logParameters(parameters: readonly ParameterInput[] | Readonly<Record<string, ParameterInputValue>>): void {
    const records = Array.isArray(parameters)
      ? (parameters as readonly ParameterInput[])
      : Object.entries(parameters).map(([name, value]) => ({ name, value }));
    queued(this.#native.logParameters(losslessJson(records.map(parameterWire))));
  }

  /**
   * Queue one label; a repeated key replaces its value.
   *
   * @param key - The label key.
   * @param value - The label value.
   * @throws {@link WyrdError} for a reserved key, a full queue, or an ended handle.
   */
  setLabel(key: string, value: string): void {
    this.setLabels({ [key]: value });
  }

  /**
   * Queue labels, all or none.
   *
   * @param labels - Key to value.
   * @throws {@link WyrdError} as {@link ExperimentRun.setLabel}.
   */
  setLabels(labels: Readonly<Record<string, string>>): void {
    queued(this.#native.setLabels(JSON.stringify(labels)));
  }

  /**
   * Queue a new description; `null` clears it.
   *
   * @param description - The description.
   * @throws {@link WyrdError} for an invalid description, a full queue, or an ended handle.
   */
  setDescription(description: string | null): void {
    queued(this.#native.setDescription(description));
  }

  /**
   * Attach a local file or directory, published as an Artifact, or an exact
   * registered Artifact, which is not uploaded again.
   *
   * @param source - A local path, or an exact Artifact reference.
   * @param options - `path`, the Run-relative logical path; the file or
   * directory name by default.
   * @returns The exact Artifact reference.
   * @throws {@link WyrdError} for an unsafe path or a refused publication or association.
   */
  async logArtifact(source: string | CardRef, options: { readonly path?: string } = {}): Promise<CardRef> {
    const [local, card] = typeof source === "string" ? [source, null] : [null, JSON.stringify(source)];
    return lifecycleValue(await this.#native.logArtifact(local, card, options.path));
  }

  /**
   * Publish a rendered PNG or JPEG image: its bytes, or the path of an image file.
   *
   * @param image - The encoded image, or the local path of an image file.
   * @param options - `path`, ending `.png` or `.jpg`/`.jpeg` to match the image.
   * @returns The exact Artifact reference.
   * @throws {@link WyrdError} for an unreadable file, an image that is not that encoding, or an unsafe path.
   */
  async logPlot(image: Uint8Array | string, options: { readonly path: string }): Promise<CardRef> {
    return lifecycleValue(
      typeof image === "string"
        ? await this.#native.logPlotFile(image, options.path)
        : await this.#native.logPlot(Buffer.from(image), options.path),
    );
  }

  /**
   * Publish text.
   *
   * @param text - The text.
   * @param options - `path`, the Run-relative logical path.
   * @returns The exact Artifact reference; unchanged text at the same path returns the same one.
   * @throws {@link WyrdError} for an unsafe path.
   */
  async logText(text: string, options: { readonly path: string }): Promise<CardRef> {
    return lifecycleValue(await this.#native.logText(text, options.path));
  }

  /**
   * Publish one JSON document.
   *
   * @param value - The JSON value.
   * @param options - `path`, ending `.json`.
   * @returns The exact Artifact reference.
   * @throws {@link WyrdError} for an unsafe path or one not ending `.json`.
   */
  async logJson(value: JsonValue, options: { readonly path: string }): Promise<CardRef> {
    return lifecycleValue(await this.#native.logJson(strictJson("value", value), options.path));
  }

  /**
   * Append rows to the Run's native table output `name`; the first call
   * registers its Bifrost table from the rows' Arrow schema.
   *
   * @param data - Portable {@link TableData}, an Arrow `RecordBatch`, or a `Table` of any number of batches.
   * @param options - `name`, the logical output name; `layout`, the table's physical layout on first registration.
   * @returns The resolved Bifrost table the rows land in.
   * @throws {@link WyrdError} `WYRD_SPEC_400_VALIDATION` for a {@link TableData} cell that is not finite JSON;
   * `WYRD_EXPERIMENT_422_INVALID_INPUT` for malformed rows or ones whose types cannot be inferred or do not fit
   * their schema; and for a schema that differs from the registered one. Rows accepted before a failure stay; once
   * any row of the call may be durable, the failure also stops the Run's recording, so `end` rejects with it and the
   * Run stays running.
   */
  async logTable(
    data: TableData | RecordBatch | Table,
    options: { readonly name: string; readonly layout?: PhysicalLayout },
  ): Promise<RunTableOutput> {
    const layout = options.layout === undefined ? null : JSON.stringify(options.layout);
    if (data instanceof TableData) {
      const rows = strictJson("data", { columns: data.columns, rows: data.rows });
      const schema = data.schema === undefined ? null : Buffer.from(tableToIPC(new Table(data.schema), "stream"));
      return trackingValue(await this.#native.logTableRows(options.name, rows, schema, layout));
    }
    const table = data instanceof Table ? data : new Table(data);
    const ipc = Buffer.from(tableToIPC(table, "stream"));
    return trackingValue(await this.#native.logTable(options.name, ipc, layout));
  }

  /**
   * Link a Data Card: an authored one is declared first, an exact reference as is.
   *
   * @param card - A `verify.Data` Card or an exact Data reference.
   * @returns The exact Data reference.
   * @throws {@link WyrdError} for a Card that is not Data or a refused declaration.
   */
  async logData(card: definitions.Data | CardRef): Promise<CardRef> {
    return this.#link(card, true);
  }

  /**
   * Link a Card, such as an exact Model, to the Run: an authored one is
   * declared first, an exact reference as is.
   *
   * @param card - An authored Card or an exact reference.
   * @returns The exact reference.
   * @throws {@link WyrdError} for a refused declaration or association.
   */
  async logCard(card: AuthoredCard | CardRef): Promise<CardRef> {
    return this.#link(card, false);
  }

  /** Declare `card` when authored, then link its exact reference. */
  async #link(card: AuthoredCard | CardRef, dataOnly: boolean): Promise<CardRef> {
    const ref =
      card instanceof definitions.AuthoredCard
        ? (await (await Cards.connect({ client: this.#client })).declare(card)).root
        : card;
    return lifecycleValue(await this.#native.logCard(JSON.stringify(ref), dataOnly));
  }

  /**
   * Deliver every queued record, stop hardware sampling, and end the Run.
   * The handle is closed afterwards either way; a Run whose final delivery
   * failed stays `running` and resumable. Ending again after a successful
   * end returns the ended Run for the same status and refuses another with
   * `WYRD_EXPERIMENT_409_STATUS_CONFLICT`.
   *
   * @param status - `finished` by default, `failed` or `killed`.
   * @returns The ended Run's summary.
   * @throws {@link WyrdError} for a refused delivery or end.
   */
  async end(status: Exclude<RunStatus, "running"> = "finished"): Promise<RunSummary> {
    this.#ended = true;
    const summary = runRead(trackingValue<RunSummary>(await this.#native.end(status)));
    this.#status = summary.status;
    return summary;
  }
}
