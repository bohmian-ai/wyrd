/**
 * Progressive Execution Detail (`/t/$tenantKey/verify/executions/$executionId`).
 *
 * Keeps initial reads compact, renders the authored Verifier graph from the
 * exact Verifier Card definition with recorded fallback, preserves exact
 * producer coordinates and recorded group evidence, routes publications
 * through typed inspect/text/download endpoints, and coordinates Cancel and
 * Approval mutations through one bounded recovery state machine.
 */
import { useCallback, useEffect, useId, useMemo, useRef, useState, type ReactNode } from 'react';
import { Link, useNavigate, useParams, useSearch } from '@tanstack/react-router';
import { useQuery, useQueryClient, type QueryClient, type UseQueryResult } from '@tanstack/react-query';
import {
  Activity,
  ArrowDown,
  ArrowUpRight,
  Check as Tick,
  ChevronDown,
  ChevronRight,
  ChevronUp,
  CircleCheck,
  CircleDashed,
  CircleSlash,
  CircleX,
  Clock,
  FileCheck,
  FileText,
  Link2,
  ListChecks,
  MessageSquare,
  Network,
  type LucideIcon,
} from 'lucide-react';
import { ShareDialog } from '@spa/components/ShareDialog';
import { CodeBlock } from '@spa/components/ui/CodeBlock';
import {
  Button,
  CONTROL,
  CopyButton,
  EmptyState,
  FOCUS,
  Input,
  KeyValueList,
  LINK,
  MONO,
  Notice,
  PageHeader,
  ProblemNotice,
  TAB,
  TAB_ACTIVE,
  TAB_STRIP,
  Table,
  TableHeaderCell,
  cn,
  dropPointerFocus,
} from '@spa/components/ui/core';
import type {
  ApprovalDecision,
  CallProvenance,
  Check,
  Citation,
  CodeReviewReport,
  DependsOn,
  ExecutionDetailTab,
  ExecutionPublicationLinkSelection,
  ExecutionShortLinkState,
  Finding,
  FindingFeedbackPage,
  InputDeclaration,
  JsonValue,
  Producer,
  PublicationSelector,
  RequirementDetails,
  RequirementOutcome,
  RequirementResult,
  ReviewInspection,
  Step,
  StepResult,
  StepStatus,
  ToolCallRecord,
  VerificationExecutionState,
  VerifierSpec,
  VerifySearchResponse,
} from '@spa/generated/contracts';
import { fmtBytes, fmtCode, fmtDuration, fmtShortId } from '@spa/lib/format';
import { languageOfPath, quoteRanges } from '@spa/lib/highlight';
import {
  narrowVerifierSpec,
  postCancelExecution,
  postDecideApproval,
  postExecutionPublicationDownload,
} from '@spa/lib/http';
import { SpaHttpError, shownProblem, type ShownProblem } from '@spa/lib/problems';
import {
  cardByUidQueryOptions,
  executionDetailsQueryOptions,
  executionDriftQueryOptions,
  executionFeedbackQueryOptions,
  executionGroupMembersQueryOptions,
  executionInputSlotQueryOptions,
  executionInvocationsQueryOptions,
  executionPublicationQueryOptions,
  executionPublicationsQueryOptions,
  executionPublicationTextQueryOptions,
  executionReviewQueryOptions,
  executionStateQueryOptions,
} from '@spa/lib/queries';
import { fmtTimestamp, readTimeZoneMode } from '@spa/lib/time';
import {
  FRAME_HEAD,
  layoutDefinition,
  REQ_PAD,
  type DefinitionEdge,
  type DefinitionGraph,
  type DefinitionInput,
  type DefinitionRequirement,
  type DefinitionStep,
  type LaidDefinition,
} from '@spa/lib/verifier-layout';
import { SidebarExtra, TopBarActions, useRecordRecent, useTenantSession } from '@spa/routes/tenant/TenantLayout';

export interface ExecutionRouteSearch {
  result_id?: string;
  tab?: string;
  requirement?: string;
  /** Position of one judgment when its requirement was judged more than once. */
  reqAt?: string;
  /** `graph` shows the Verifier graph in place of the requirement list. */
  view?: string;
  invStep?: string;
  invItem?: string;
  invIter?: string;
  invAttempt?: string;
  pubStep?: string;
  pubName?: string;
  pubItem?: string;
  pubIter?: string;
  pubAttempt?: string;
  pubPath?: string;
  finding?: string;
  slot?: string;
  groupOffset?: string;
  invCursor?: string;
  pubCursor?: string;
  feedbackCursor?: string;
}

export interface ExecutionSelection {
  readonly executionId: string;
  readonly resultId?: string;
  readonly tab: ExecutionDetailTab;
  readonly requirement?: string;
  readonly invocation?: Producer;
  readonly publication?: {
    readonly producer: Producer;
    readonly name: string;
    readonly path?: string;
  };
  readonly finding?: string;
  readonly slot?: string;
  readonly groupOffset?: number;
  readonly invCursor?: string;
  readonly pubCursor?: string;
  readonly feedbackCursor?: string;
}

type ExecutionAction =
  | { readonly kind: 'cancel'; readonly executionId: string }
  | {
      readonly kind: 'approval';
      readonly executionId: string;
      readonly approvalId: string;
      readonly decision: ApprovalDecision;
    };

type Recovery =
  | { readonly state: 'idle' }
  | { readonly state: 'submitting'; readonly action: ExecutionAction }
  | { readonly state: 'reading'; readonly action: ExecutionAction }
  | { readonly state: 'confirmed'; readonly action: ExecutionAction; readonly detail: string }
  | { readonly state: 'superseded'; readonly action: ExecutionAction; readonly detail: string }
  | { readonly state: 'unknown'; readonly action: ExecutionAction; readonly detail: string };

const VALID_TABS: readonly ExecutionDetailTab[] = [
  'overview',
  'invocations',
  'publications',
  'inputs',
  'group',
  'drift',
  'review',
];

const TERMINAL_STATUSES = new Set(['completed', 'cancelled', 'timed_out', 'errored']);

function parseOptionalNonNegInt(raw: string | undefined): { ok: true; value?: number } | { ok: false } {
  if (raw === undefined || raw === '') return { ok: true, value: undefined };
  if (!/^\d+$/.test(raw)) return { ok: false };
  const n = Number(raw);
  if (!Number.isSafeInteger(n) || n < 0 || n > 0xffff_ffff) return { ok: false };
  return { ok: true, value: n };
}

function parsePositiveInt(raw: string | undefined): { ok: true; value: number } | { ok: false } {
  if (raw === undefined || !/^\d+$/.test(raw)) return { ok: false };
  const n = Number(raw);
  if (!Number.isSafeInteger(n) || n < 1 || n > 0xffff_ffff) return { ok: false };
  return { ok: true, value: n };
}

function parseExecutionSelection(
  executionId: string,
  search: ExecutionRouteSearch,
): { selection: ExecutionSelection; invalidSelection: string | null } {
  let invalidSelection: string | null = null;
  let tab: ExecutionDetailTab = 'overview';
  if (search.tab !== undefined && search.tab !== '') {
    const matched = VALID_TABS.find((t) => t === search.tab);
    if (matched) {
      tab = matched;
    } else {
      invalidSelection = `Unknown execution tab "${search.tab}".`;
    }
  }

  let invocation: Producer | undefined;
  const hasAnyInv = Boolean(search.invStep || search.invItem || search.invIter || search.invAttempt);
  if (hasAnyInv) {
    const attempt = parsePositiveInt(search.invAttempt);
    const item = parseOptionalNonNegInt(search.invItem);
    const iter = parseOptionalNonNegInt(search.invIter);
    if (!search.invStep || !attempt.ok || !item.ok || !iter.ok) {
      invalidSelection = invalidSelection ?? 'Invocation coordinates require a step and positive attempt.';
    } else {
      invocation = {
        step_id: search.invStep,
        attempt: attempt.value,
        ...(item.value !== undefined ? { item_index: item.value } : { item_index: null }),
        ...(iter.value !== undefined ? { iteration_index: iter.value } : { iteration_index: null }),
      };
    }
  }

  let publication: ExecutionSelection['publication'];
  const hasAnyPub = Boolean(
    search.pubStep || search.pubName || search.pubItem || search.pubIter || search.pubAttempt || search.pubPath,
  );
  if (hasAnyPub) {
    const attempt = parsePositiveInt(search.pubAttempt);
    const item = parseOptionalNonNegInt(search.pubItem);
    const iter = parseOptionalNonNegInt(search.pubIter);
    if (!search.pubStep || !search.pubName || !attempt.ok || !item.ok || !iter.ok) {
      invalidSelection =
        invalidSelection ?? 'Publication coordinates require step, name, and a positive attempt.';
    } else {
      publication = {
        producer: {
          step_id: search.pubStep,
          attempt: attempt.value,
          item_index: item.value ?? null,
          iteration_index: iter.value ?? null,
        },
        name: search.pubName,
        ...(search.pubPath ? { path: search.pubPath } : {}),
      };
    }
  }

  let groupOffset: number | undefined;
  const parsedOffset = parseOptionalNonNegInt(search.groupOffset);
  if (!parsedOffset.ok) {
    invalidSelection = invalidSelection ?? 'Group offset must be a non-negative integer.';
  } else {
    groupOffset = parsedOffset.value;
  }

  return {
    selection: {
      executionId,
      ...(search.result_id ? { resultId: search.result_id } : {}),
      tab,
      ...(search.requirement ? { requirement: search.requirement } : {}),
      ...(invocation ? { invocation } : {}),
      ...(publication ? { publication } : {}),
      ...(search.finding ? { finding: search.finding } : {}),
      ...(search.slot ? { slot: search.slot } : {}),
      ...(groupOffset !== undefined ? { groupOffset } : {}),
      ...(search.invCursor ? { invCursor: search.invCursor } : {}),
      ...(search.pubCursor ? { pubCursor: search.pubCursor } : {}),
      ...(search.feedbackCursor ? { feedbackCursor: search.feedbackCursor } : {}),
    },
    invalidSelection,
  };
}

function producerKey(producer: Producer): string {
  return `${producer.step_id}:${producer.item_index ?? ''}:${producer.iteration_index ?? ''}:${producer.attempt}`;
}

function producersEqual(a: Producer | undefined, b: Producer | undefined): boolean {
  if (!a || !b) return false;
  return (
    a.step_id === b.step_id &&
    (a.item_index ?? null) === (b.item_index ?? null) &&
    (a.iteration_index ?? null) === (b.iteration_index ?? null) &&
    a.attempt === b.attempt
  );
}

function shortLinkToSearch(s: ExecutionShortLinkState): ExecutionRouteSearch {
  return {
    ...(s.result_id ? { result_id: s.result_id } : {}),
    ...(s.tab ? { tab: s.tab } : {}),
    ...(s.requirement ? { requirement: s.requirement } : {}),
    ...(s.invocation
      ? {
          invStep: s.invocation.step_id,
          invAttempt: String(s.invocation.attempt),
          ...(s.invocation.item_index !== null && s.invocation.item_index !== undefined
            ? { invItem: String(s.invocation.item_index) }
            : {}),
          ...(s.invocation.iteration_index !== null && s.invocation.iteration_index !== undefined
            ? { invIter: String(s.invocation.iteration_index) }
            : {}),
        }
      : {}),
    ...(s.publication
      ? {
          pubStep: s.publication.producer.step_id,
          pubName: s.publication.name,
          pubAttempt: String(s.publication.producer.attempt),
          ...(s.publication.producer.item_index !== null && s.publication.producer.item_index !== undefined
            ? { pubItem: String(s.publication.producer.item_index) }
            : {}),
          ...(s.publication.producer.iteration_index !== null &&
          s.publication.producer.iteration_index !== undefined
            ? { pubIter: String(s.publication.producer.iteration_index) }
            : {}),
          ...(s.publication.path ? { pubPath: s.publication.path } : {}),
        }
      : {}),
    ...(s.finding ? { finding: s.finding } : {}),
    ...(s.slot ? { slot: s.slot } : {}),
    ...(s.group_offset !== null && s.group_offset !== undefined ? { groupOffset: String(s.group_offset) } : {}),
    ...(s.inv_cursor ? { invCursor: s.inv_cursor } : {}),
    ...(s.pub_cursor ? { pubCursor: s.pub_cursor } : {}),
    ...(s.feedback_cursor ? { feedbackCursor: s.feedback_cursor } : {}),
  };
}

function selectionToShortLinkState(sel: ExecutionSelection): ExecutionShortLinkState {
  const pubLink: ExecutionPublicationLinkSelection | undefined = sel.publication
    ? {
        producer: sel.publication.producer,
        name: sel.publication.name,
        ...(sel.publication.path ? { path: sel.publication.path } : {}),
      }
    : undefined;
  return {
    execution_id: sel.executionId,
    ...(sel.resultId ? { result_id: sel.resultId } : {}),
    ...(sel.tab !== 'overview' ? { tab: sel.tab } : {}),
    ...(sel.requirement ? { requirement: sel.requirement } : {}),
    ...(sel.invocation ? { invocation: sel.invocation } : {}),
    ...(pubLink ? { publication: pubLink } : {}),
    ...(sel.finding ? { finding: sel.finding } : {}),
    ...(sel.slot ? { slot: sel.slot } : {}),
    ...(sel.groupOffset !== undefined ? { group_offset: sel.groupOffset } : {}),
    ...(sel.invCursor ? { inv_cursor: sel.invCursor } : {}),
    ...(sel.pubCursor ? { pub_cursor: sel.pubCursor } : {}),
    ...(sel.feedbackCursor ? { feedback_cursor: sel.feedbackCursor } : {}),
  };
}

function extractDependsOn(dependsOn: DependsOn | undefined): {
  readonly steps: readonly string[];
  readonly anySucceeded: boolean;
} {
  if (!dependsOn) return { steps: [], anySucceeded: false };
  if ('any_succeeded' in dependsOn) {
    return { steps: dependsOn.any_succeeded, anySucceeded: true };
  }
  return { steps: dependsOn, anySucceeded: false };
}

function actionLabel(step: Step): { readonly kind: string; readonly detail: string } {
  const act = step.action;
  if ('extract' in act) return { kind: 'extract', detail: 'extract' };
  if ('agent' in act) return { kind: 'agent', detail: 'agent' };
  if ('code' in act) return { kind: 'code', detail: 'code' };
  if ('approval' in act) {
    const msg =
      act.approval && typeof act.approval === 'object' && 'message' in act.approval
        ? String((act.approval as { message?: unknown }).message ?? '')
        : '';
    return { kind: 'approval', detail: msg || 'approval' };
  }
  return { kind: 'action', detail: 'action' };
}

function buildVerifierGraph(spec: VerifierSpec): DefinitionGraph {
  const inputs: DefinitionInput[] = Object.entries(spec.inputs ?? {}).map(([id, decl]) => ({
    key: `input:${id}`,
    id,
    kind: typeof decl === 'object' && decl !== null && 'type' in decl ? String(decl.type) : 'source',
    detail:
      typeof decl === 'object' && decl !== null && 'description' in decl && decl.description
        ? String(decl.description)
        : typeof decl === 'string'
          ? decl
          : 'Declared input slot',
  }));

  const declaredSteps: readonly Step[] = spec.steps ?? [];
  const edges: DefinitionEdge[] = [];
  const steps: DefinitionStep[] = declaredSteps.map((step) => {
    const dep = extractDependsOn(step.depends_on);
    for (const pred of dep.steps) {
      edges.push({
        source: `step:${pred}`,
        target: `step:${step.id}`,
        ...(dep.anySucceeded ? { label: 'any succeeded' } : {}),
      });
    }
    if (dep.steps.length === 0) {
      for (const inp of inputs) {
        edges.push({ source: inp.key, target: `step:${step.id}` });
      }
    }
    const { kind, detail } = actionLabel(step);
    const chips: string[] = [];
    if (step.foreach) chips.push('foreach');
    if (step.repeat) chips.push('repeat');
    if (step.speculative) chips.push('speculative');
    if (dep.anySucceeded) chips.push('any_succeeded');
    const stepRequirements: DefinitionRequirement[] = (step.requirements ?? []).map((r) => ({
      key: `req:${r.id}`,
      id: r.id,
      kind: r.check.kind,
      statement: r.statement,
      step: step.id,
    }));
    return {
      key: `step:${step.id}`,
      id: step.id,
      kind,
      detail,
      needs: dep.steps,
      chips,
      requirements: stepRequirements,
    };
  });

  const requirements: DefinitionRequirement[] = (spec.requirements ?? []).map((r) => {
    const key = `req:${r.id}`;
    if (steps.length > 0) {
      for (const st of steps) {
        edges.push({ source: st.key, target: key });
      }
    } else {
      for (const inp of inputs) {
        edges.push({ source: inp.key, target: key });
      }
    }
    return {
      key,
      id: r.id,
      kind: r.check.kind,
      statement: r.statement,
    };
  });

  return { inputs, steps, requirements, edges };
}

function resolveSelectedReport(
  review: ReviewInspection | null | undefined,
  steps: readonly StepResult[],
): {
  readonly state: ReviewInspection['state'] | 'absent';
  readonly source?: { readonly step: string; readonly item?: number | null };
  readonly report?: CodeReviewReport;
  readonly findingIds: readonly string[];
  readonly detail?: string;
} {
  if (!review) {
    return { state: 'absent', findingIds: [] };
  }
  if (review.state !== 'selected') {
    const detail =
      'reason' in review && typeof review.reason === 'string'
        ? review.reason
        : `Review report state: ${review.state}`;
    return { state: review.state, findingIds: [], detail };
  }
  const sourceStep = steps.find((s) => s.id === review.source.step);
  let output: JsonValue | undefined = sourceStep?.output;
  if (review.source.item !== null && review.source.item !== undefined && Array.isArray(output)) {
    output = output[review.source.item];
  }
  const report = isCodeReviewReport(output) ? output : undefined;
  return {
    state: 'selected',
    source: review.source,
    report,
    findingIds: review.findings.map((f) => f.id),
  };
}

function isCodeReviewReport(value: unknown): value is CodeReviewReport {
  return (
    typeof value === 'object' &&
    value !== null &&
    'format' in value &&
    value.format === 'code_review' &&
    'version' in value &&
    value.version === 1 &&
    'summary' in value &&
    typeof value.summary === 'string' &&
    'findings' in value &&
    Array.isArray(value.findings)
  );
}

function lifecycleStatusDisplay(exec: VerificationExecutionState): string {
  const verdict = exec.result?.outcome.verdict;
  if (verdict) return verdict;
  switch (exec.status) {
    case 'cancelled':
      return 'Cancelled (no verdict)';
    case 'timed_out':
      return 'Timed out (no verdict)';
    case 'errored':
      return 'Errored (no verdict)';
    case 'completed':
      return 'Completed (verdict unavailable)';
    case 'pending':
      return 'Pending';
    case 'running':
      return 'Running';
    case 'waiting':
      return 'Waiting';
    default:
      return exec.status;
  }
}

function evaluateReadback(action: ExecutionAction, readback: VerificationExecutionState): Recovery {
  if (action.kind === 'cancel') {
    if (readback.status === 'cancelled') {
      return {
        state: 'confirmed',
        action,
        detail: 'Confirmed via readback: execution cancelled.',
      };
    }
    if (TERMINAL_STATUSES.has(readback.status)) {
      return {
        state: 'superseded',
        action,
        detail: `Execution settled as ${readback.status} before cancellation took effect.`,
      };
    }
    return {
      state: 'unknown',
      action,
      detail: `Execution is still ${readback.status}. Cancellation outcome is not yet confirmed; check status rather than replaying.`,
    };
  }

  const found = (readback.approvals ?? []).find((a) => a.approval_id === action.approvalId);
  if (!found || found.status === 'pending') {
    return {
      state: 'unknown',
      action,
      detail:
        'Authoritative readback did not confirm a terminal approval decision. Use Check status before taking further action.',
    };
  }
  if (found.status === action.decision) {
    return {
      state: 'confirmed',
      action,
      detail: `Confirmed via readback: approval ${found.status}.`,
    };
  }
  return {
    state: 'superseded',
    action,
    detail: `Approval already settled as ${found.status}.`,
  };
}

export default function ExecutionPage({
  shortLinkOverride,
}: {
  readonly shortLinkOverride?: ExecutionShortLinkState;
} = {}) {
  const session = useTenantSession();
  const recordRecent = useRecordRecent();
  const queryClient = useQueryClient();
  const navigate = useNavigate();
  const params = useParams({ strict: false }) as { executionId?: string };
  const routeSearch = useSearch({ strict: false }) as ExecutionRouteSearch;

  const [opaqueSearch, setOpaqueSearch] = useState<ExecutionRouteSearch | null>(() =>
    shortLinkOverride ? shortLinkToSearch(shortLinkOverride) : null,
  );
  useEffect(() => {
    setOpaqueSearch(shortLinkOverride ? shortLinkToSearch(shortLinkOverride) : null);
  }, [shortLinkOverride]);

  const search = opaqueSearch ?? routeSearch;
  const executionId = shortLinkOverride?.execution_id ?? params.executionId ?? '';
  const tenant = session.tenant;
  const viewer = session.principal_id;
  const base = `/t/${encodeURIComponent(tenant)}`;

  const { selection, invalidSelection } = useMemo(
    () => parseExecutionSelection(executionId, search),
    [executionId, search],
  );
  const pinnedResultId = selection.resultId ?? null;
  const tab = selection.tab;

  const [timeZone] = useState(() => readTimeZoneMode());
  const [invHistory, setInvHistory] = useState<(string | undefined)[]>([]);
  const [pubHistory, setPubHistory] = useState<(string | undefined)[]>([]);
  const [reportRequested, setReportRequested] = useState(false);
  const [approvalReason, setApprovalReason] = useState('');
  const [recovery, setRecovery] = useState<Recovery>({ state: 'idle' });
  const [mutProblem, setMutProblem] = useState<ShownProblem | null>(null);
  const [downloadProblem, setDownloadProblem] = useState<ShownProblem | null>(null);
  const [downloadBusyKey, setDownloadBusyKey] = useState<string | null>(null);

  // Track active scope so stale async mutation/readback/download completions never mutate a new target or session.
  const scopeRef = useRef<{
    client: QueryClient;
    tenant: string;
    viewer: string;
    executionId: string;
    resultId: string | null;
    mounted: boolean;
  }>({
    client: queryClient,
    tenant,
    viewer,
    executionId,
    resultId: pinnedResultId,
    mounted: true,
  });
  scopeRef.current.client = queryClient;
  scopeRef.current.tenant = tenant;
  scopeRef.current.viewer = viewer;
  scopeRef.current.executionId = executionId;
  scopeRef.current.resultId = pinnedResultId;

  useEffect(() => {
    scopeRef.current.mounted = true;
    return () => {
      scopeRef.current.mounted = false;
    };
  }, []);

  useEffect(() => {
    setRecovery({ state: 'idle' });
    setMutProblem(null);
    setDownloadProblem(null);
    setInvHistory([]);
    setPubHistory([]);
    setReportRequested(false);
  }, [executionId, pinnedResultId, tenant, viewer]);

  function updateExecSearch(patch: Partial<ExecutionRouteSearch>) {
    const next: ExecutionRouteSearch = { ...search, ...patch };
    for (const k of Object.keys(next) as (keyof ExecutionRouteSearch)[]) {
      if (next[k] === undefined || next[k] === '') delete next[k];
    }
    if (next.tab === 'overview') delete next.tab;
    if (shortLinkOverride) {
      setOpaqueSearch(next);
    } else {
      void navigate({
        to: `${base}/verify/executions/${encodeURIComponent(executionId)}` as never,
        search: next as never,
        resetScroll: false,
      });
    }
  }

  // The execution read carries no timing, so Duration and Settled show only when the Verify list already read this row.
  const listedRow = useMemo(
    () =>
      queryClient
        .getQueriesData<VerifySearchResponse>({ queryKey: ['tenant', tenant, viewer, 'verify', 'search'] })
        .flatMap(([, page]) => page?.items ?? [])
        .find((row) => row.execution_id === executionId),
    [executionId, queryClient, tenant, viewer],
  );

  const isActionPending = recovery.state === 'submitting' || recovery.state === 'reading';

  // 1. Compact initial state read (shared key with Home & Verify).
  const stateQuery = useQuery({
    ...executionStateQueryOptions(tenant, viewer, executionId, pinnedResultId),
    enabled: executionId !== '',
    refetchInterval: (query) => {
      if (isActionPending) return false;
      if (typeof document !== 'undefined' && document.visibilityState === 'hidden') return false;
      const status = query.state.data?.status;
      if (!status || TERMINAL_STATUSES.has(status)) return false;
      return status === 'waiting' ? 30_000 : 5_000;
    },
  });

  // 2. Independent exact Verifier Card definition read.
  const verifierUid = stateQuery.data?.verifier_card_uid ?? null;
  const verifierCardQuery = useQuery({
    ...cardByUidQueryOptions(tenant, viewer, 'Verifier', verifierUid ?? ''),
    enabled: stateQuery.isSuccess && verifierUid !== null,
    retry: false,
  });

  // Record in tab-local Recent once loaded.
  useEffect(() => {
    if (!stateQuery.data || !executionId) return;
    recordRecent({
      key: `execution:${tenant}:${executionId}`,
      href: pinnedResultId
        ? `${base}/verify/executions/${encodeURIComponent(executionId)}?result_id=${encodeURIComponent(pinnedResultId)}`
        : `${base}/verify/executions/${encodeURIComponent(executionId)}`,
      label: `Execution ${fmtShortId(executionId)}`,
    });
  }, [base, executionId, pinnedResultId, recordRecent, stateQuery.data, tenant]);

  // 3. Lazy progressive sub-reads gated on exact status resolution.
  // Steps, provenance, and cited passages follow the verdict; tabs that show none of them never pay for it.
  const needsDetails =
    stateQuery.isSuccess &&
    executionId !== '' &&
    (tab === 'inputs' ||
      Boolean(selection.finding) ||
      (Boolean(stateQuery.data.result) && (tab === 'overview' || tab === 'invocations' || tab === 'publications')));

  const detailsQuery = useQuery({
    ...executionDetailsQueryOptions(tenant, viewer, executionId, pinnedResultId),
    enabled: needsDetails,
  });

  const invocationsQuery = useQuery({
    ...executionInvocationsQueryOptions(tenant, viewer, executionId, {
      limit: 200,
      ...(selection.invCursor ? { cursor: selection.invCursor } : {}),
    }),
    enabled: stateQuery.isSuccess && tab === 'invocations' && executionId !== '',
  });

  const publicationsQuery = useQuery({
    ...executionPublicationsQueryOptions(tenant, viewer, executionId, {
      limit: 200,
      ...(selection.pubCursor ? { cursor: selection.pubCursor } : {}),
    }),
    enabled: stateQuery.isSuccess && tab === 'publications' && executionId !== '',
  });

  const selectedPubSelector: PublicationSelector | null = selection.publication
    ? {
        attempt: selection.publication.producer.attempt,
        ...(selection.publication.producer.item_index !== null &&
        selection.publication.producer.item_index !== undefined
          ? { item_index: selection.publication.producer.item_index }
          : {}),
        ...(selection.publication.producer.iteration_index !== null &&
        selection.publication.producer.iteration_index !== undefined
          ? { iteration_index: selection.publication.producer.iteration_index }
          : {}),
      }
    : null;

  const publicationQuery = useQuery({
    ...executionPublicationQueryOptions(
      tenant,
      viewer,
      executionId,
      selection.publication?.producer.step_id ?? '',
      selection.publication?.name ?? '',
      selectedPubSelector ?? { attempt: 1 },
    ),
    enabled:
      stateQuery.isSuccess &&
      tab === 'publications' &&
      selection.publication !== undefined &&
      selectedPubSelector !== null,
    retry: false,
  });

  const pubTextQuery = useQuery({
    ...executionPublicationTextQueryOptions(
      tenant,
      viewer,
      executionId,
      selection.publication?.producer.step_id ?? '',
      selection.publication?.name ?? '',
      selectedPubSelector ?? { attempt: 1 },
    ),
    enabled:
      stateQuery.isSuccess &&
      tab === 'publications' &&
      publicationQuery.isSuccess &&
      publicationQuery.data.kind === 'file' &&
      selection.publication !== undefined &&
      selectedPubSelector !== null,
  });

  const resolvedReport = useMemo(
    () => resolveSelectedReport(detailsQuery.data?.review, detailsQuery.data?.outcome.steps ?? []),
    [detailsQuery.data],
  );

  const selectedFindingExists =
    Boolean(selection.finding) &&
    resolvedReport.state === 'selected' &&
    resolvedReport.findingIds.includes(selection.finding ?? '');

  const resolvedResultId = pinnedResultId ?? stateQuery.data?.result_id ?? null;

  const feedbackQuery = useQuery({
    ...executionFeedbackQueryOptions(tenant, viewer, executionId, resolvedResultId, {
      step: resolvedReport.source?.step ?? '',
      ...(resolvedReport.source?.item !== null && resolvedReport.source?.item !== undefined
        ? { item: resolvedReport.source.item }
        : {}),
      finding: selection.finding ?? '',
      ...(selection.feedbackCursor ? { cursor: selection.feedbackCursor } : {}),
    }),
    enabled:
      stateQuery.isSuccess &&
      detailsQuery.isSuccess &&
      selectedFindingExists &&
      Boolean(resolvedReport.source?.step) &&
      Boolean(selection.finding),
  });

  const groupSlotNames = Object.keys(stateQuery.data?.group?.sources ?? {});
  const activeGroupSlot =
    tab === 'group' ? (selection.slot ?? groupSlotNames[0] ?? '') : '';
  const groupOffset = selection.groupOffset ?? 0;

  const groupMembersQuery = useQuery({
    ...executionGroupMembersQueryOptions(tenant, viewer, executionId, {
      slot: activeGroupSlot,
      offset: groupOffset,
      limit: 50,
    }),
    enabled: stateQuery.isSuccess && tab === 'group' && activeGroupSlot !== '',
  });

  const activeDriftReq = selection.requirement ?? '';
  const driftQuery = useQuery({
    ...executionDriftQueryOptions(tenant, viewer, executionId, {
      requirement: activeDriftReq,
      ...(pinnedResultId ? { result_id: pinnedResultId } : {}),
    }),
    enabled: stateQuery.isSuccess && tab === 'drift' && activeDriftReq !== '',
  });

  const reviewQuery = useQuery({
    ...executionReviewQueryOptions(tenant, viewer, executionId),
    enabled: stateQuery.isSuccess && tab === 'review',
  });

  const verifierSpec: VerifierSpec | null = verifierCardQuery.data
    ? narrowVerifierSpec(verifierCardQuery.data.card)
    : null;

  const laidGraph = useMemo(() => {
    if (!verifierSpec) return null;
    const graph = buildVerifierGraph(verifierSpec);
    if (graph.inputs.length === 0 && graph.steps.length === 0 && graph.requirements.length === 0) {
      return null;
    }
    return { graph, laid: layoutDefinition(graph) };
  }, [verifierSpec]);

  function isSameScope(
    client: QueryClient,
    execId: string,
    resId: string | null,
    t: string,
    v: string,
  ): boolean {
    const cur = scopeRef.current;
    return (
      cur.mounted &&
      cur.client === client &&
      cur.executionId === execId &&
      cur.resultId === resId &&
      cur.tenant === t &&
      cur.viewer === v
    );
  }

  async function runSingleReadback(
    action: ExecutionAction,
    initiatingClient: QueryClient,
    initiatingTenant: string,
    initiatingViewer: string,
    initiatingExec: string,
    initiatingPin: string | null,
  ) {
    if (!isSameScope(initiatingClient, initiatingExec, initiatingPin, initiatingTenant, initiatingViewer)) {
      return;
    }
    setRecovery({ state: 'reading', action });
    const stateOpts = executionStateQueryOptions(
      initiatingTenant,
      initiatingViewer,
      initiatingExec,
      initiatingPin,
    );
    await initiatingClient.cancelQueries({ queryKey: stateOpts.queryKey, exact: true });
    try {
      const fresh = await initiatingClient.fetchQuery({
        ...stateOpts,
        staleTime: 0,
        retry: false,
      });
      if (!isSameScope(initiatingClient, initiatingExec, initiatingPin, initiatingTenant, initiatingViewer)) {
        return;
      }
      setRecovery(evaluateReadback(action, fresh));
    } catch {
      if (!isSameScope(initiatingClient, initiatingExec, initiatingPin, initiatingTenant, initiatingViewer)) {
        return;
      }
      setRecovery({
        state: 'unknown',
        action,
        detail:
          'Authoritative status readback failed. Outcome remains unknown; use Check status once connectivity recovers.',
      });
    }
  }

  async function dispatchAction(action: ExecutionAction, submit: () => Promise<void>) {
    if (isActionPending) return;
    const initiatingClient = queryClient;
    const initiatingTenant = tenant;
    const initiatingViewer = viewer;
    const initiatingExec = executionId;
    const initiatingPin = pinnedResultId;

    setRecovery({ state: 'submitting', action });
    setMutProblem(null);

    const stateOpts = executionStateQueryOptions(
      initiatingTenant,
      initiatingViewer,
      initiatingExec,
      initiatingPin,
    );
    await initiatingClient.cancelQueries({ queryKey: stateOpts.queryKey, exact: true });

    try {
      await submit();
      if (!isSameScope(initiatingClient, initiatingExec, initiatingPin, initiatingTenant, initiatingViewer)) {
        return;
      }
      if (action.kind === 'approval') {
        setApprovalReason('');
      }
      const refreshed = await initiatingClient.fetchQuery({
        ...stateOpts,
        staleTime: 0,
        retry: false,
      });
      if (!isSameScope(initiatingClient, initiatingExec, initiatingPin, initiatingTenant, initiatingViewer)) {
        return;
      }
      setRecovery({
        state: 'confirmed',
        action,
        detail:
          action.kind === 'cancel'
            ? `Execution status: ${refreshed.status}.`
            : `Approval ${action.decision}.`,
      });
    } catch (cause) {
      if (!isSameScope(initiatingClient, initiatingExec, initiatingPin, initiatingTenant, initiatingViewer)) {
        return;
      }
      if (cause instanceof SpaHttpError && cause.status >= 400 && cause.status < 500) {
        setMutProblem(cause.problem);
        setRecovery({ state: 'idle' });
        void initiatingClient.invalidateQueries({ queryKey: stateOpts.queryKey, exact: true });
      } else {
        await runSingleReadback(
          action,
          initiatingClient,
          initiatingTenant,
          initiatingViewer,
          initiatingExec,
          initiatingPin,
        );
      }
    }
  }

  function handleCancel() {
    const action: ExecutionAction = { kind: 'cancel', executionId };
    void dispatchAction(action, async () => {
      await postCancelExecution(tenant, executionId);
    });
  }

  function handleApproval(approvalId: string, decision: ApprovalDecision) {
    const action: ExecutionAction = { kind: 'approval', executionId, approvalId, decision };
    const trimmedReason = approvalReason.trim();
    void dispatchAction(action, async () => {
      await postDecideApproval(tenant, executionId, approvalId, {
        decision,
        ...(trimmedReason ? { reason: trimmedReason } : {}),
      });
    });
  }

  function handleCheckStatus() {
    if (recovery.state !== 'unknown') return;
    void runSingleReadback(recovery.action, queryClient, tenant, viewer, executionId, pinnedResultId);
  }

  async function handleDownload(producer: Producer, name: string, path?: string) {
    const busyKey = `${producerKey(producer)}:${name}:${path ?? ''}`;
    if (downloadBusyKey !== null) return;
    setDownloadBusyKey(busyKey);
    setDownloadProblem(null);
    const selector: PublicationSelector = {
      attempt: producer.attempt,
      ...(producer.item_index !== null && producer.item_index !== undefined
        ? { item_index: producer.item_index }
        : {}),
      ...(producer.iteration_index !== null && producer.iteration_index !== undefined
        ? { iteration_index: producer.iteration_index }
        : {}),
      ...(path ? { path } : {}),
    };
    try {
      const init = await postExecutionPublicationDownload(tenant, executionId, producer.step_id, name, selector);
      const getUrl = init.plan.get_url;
      window.open(getUrl, '_blank', 'noopener,noreferrer');
    } catch (cause) {
      setDownloadProblem(shownProblem(cause));
    } finally {
      setDownloadBusyKey(null);
    }
  }

  /* ── Selection ─────────────────────────────────────────────────────── */

  const exec = stateQuery.data;
  const details = detailsQuery.data;
  const verdict = exec?.result?.outcome.verdict;
  const evidence: Evidence = details?.outcome.evidence ?? {};
  const rows = requirementRows(exec?.result?.outcome.requirements, details?.outcome.requirements, verifierSpec);
  const failedAt = rows.flatMap((row, index) => (row.outcome === 'failed' ? [index] : []));
  const steps = stepRows(details?.outcome.steps, verifierSpec);
  const slots = [...new Set([...Object.keys(verifierSpec?.inputs ?? {}), ...Object.keys(evidence)])];
  const graphOpen = tab === 'overview' && search.view === 'graph';
  const filesOpen = tab === 'publications' || tab === 'inputs';

  /**
   * An explicit selection always wins. With none, Pipeline opens on its first
   * step, and a judged execution on its first failed requirement, else its first.
   */
  function resolveSelected(): Selected | null {
    if (selection.finding) return { kind: 'finding', id: selection.finding };
    if (selection.slot && tab !== 'group') return { kind: 'input', slot: selection.slot };
    if (selection.invocation) return { kind: 'step', id: selection.invocation.step_id };
    if (selection.requirement) {
      const linked = Number(search.reqAt);
      if (rows[linked]?.id === selection.requirement) return { kind: 'requirement', index: linked };
      const index = requirementIndex(rows, selection.requirement);
      return index >= 0 ? { kind: 'requirement', index } : null;
    }
    if (tab === 'invocations' && steps[0]) return { kind: 'step', id: steps[0].id };
    return exec?.result && rows.length > 0 ? { kind: 'requirement', index: failedAt[0] ?? 0 } : null;
  }
  const selected = resolveSelected();
  const selectedRow = selected?.kind === 'requirement' ? rows[selected.index] : undefined;
  /** A fanout step judges one requirement ID many times, so the ID alone would not reach them all. */
  const repeats = (id: string | undefined) => rows.filter((row) => row.id === id).length > 1;
  const repeatedAt =
    tab === 'overview' && selected?.kind === 'requirement' && repeats(selectedRow?.id) ? selected.index : undefined;

  function select(next: Selected) {
    const patch: Partial<ExecutionRouteSearch> = {
      ...NO_SELECTION,
      tab: tab === 'invocations' ? tab : undefined,
      view: graphOpen ? 'graph' : undefined,
    };
    if (next.kind === 'requirement') {
      const id = rows[next.index]?.id;
      patch.requirement = id;
      if (repeats(id)) patch.reqAt = String(next.index);
    } else if (next.kind === 'step') {
      patch.invStep = next.id;
      patch.invAttempt = String(Math.max(1, steps.find((step) => step.id === next.id)?.recorded?.attempts ?? 1));
    } else if (next.kind === 'input') {
      patch.slot = next.slot;
      if (filesOpen) patch.tab = tab;
    } else {
      patch.finding = next.id;
    }
    updateExecSearch(patch);
  }

  function nextFailed() {
    const current = selected?.kind === 'requirement' ? selected.index : -1;
    const index = failedAt.find((each) => each > current) ?? failedAt[0];
    if (index === undefined || (index === current && (tab === 'overview' || tab === 'invocations'))) return;
    select({ kind: 'requirement', index });
  }

  useEffect(() => {
    function onKeyDown(event: KeyboardEvent) {
      if (event.defaultPrevented || event.repeat || event.key.toLowerCase() !== 'n') return;
      if (event.ctrlKey || event.metaKey || event.altKey) return;
      const { target } = event;
      if (target instanceof HTMLElement && (target.isContentEditable || target.closest('input, textarea, select'))) return;
      if (document.querySelector('[role="dialog"]')) return;
      nextFailed();
    }
    window.addEventListener('keydown', onKeyDown);
    return () => window.removeEventListener('keydown', onKeyDown);
  });

  if (stateQuery.isError) {
    return (
      <>
        <PageHeader title="Execution unavailable" eyebrow={`execution · ${executionId}`} />
        <div className="p-6">
          <ProblemNotice problem={shownProblem(stateQuery.error)} />
        </div>
      </>
    );
  }

  if (!exec) {
    return (
      <div className="grid min-h-[240px] place-items-center p-6">
        <p role="status" aria-busy="true" className={PENDING}>
          Loading execution…
        </p>
      </div>
    );
  }

  /* ── Derived presentation ──────────────────────────────────────────── */

  const terminal = TERMINAL_STATUSES.has(exec.status);
  const pendingApprovals = (exec.approvals ?? []).filter((each) => each.status === 'pending');
  const waitingSlots = terminal
    ? []
    : [...new Set([...(exec.waiting ?? []), ...(exec.input_waits ?? []).flatMap((each) => each.slots)])];
  const cardMetadata = verifierCardQuery.data?.card.metadata;
  const verifierName = exec.result?.verifier.name ?? cardMetadata?.name;
  const verifierVersion = exec.result?.verifier.version ?? cardMetadata?.version;
  const subject = exec.result?.subject;
  const runId = exec.result?.run_id;
  const traceId = Object.values(evidence).flatMap((each) => (each.kind === 'trace' ? [each.trace_id] : []))[0];
  const tracePath = (id: string) => `${base}/observe/traces/${encodeURIComponent(id)}`;
  const reader = { tenant, viewer, executionId };
  const reviewState = details?.review?.state;
  const reportOpen = reportRequested || Boolean(selection.finding);
  const publicationsPage = publicationsQuery.data;
  const neverPublished = ranDirectly(exec, publicationsQuery.error);
  const outputsCounted =
    neverPublished || (publicationsPage !== undefined && !publicationsPage.next_cursor && !selection.pubCursor);

  const facts: readonly { readonly label: string; readonly value: ReactNode }[] = [
    ...(subject ? [{ label: 'Subject', value: `${subject.name} v${subject.version}` }] : []),
    { label: 'Status', value: fmtCode(exec.status) },
    ...(typeof listedRow?.duration_ms === 'number'
      ? [{ label: 'Duration', value: fmtDuration(Math.round(listedRow.duration_ms)) }]
      : []),
    ...(listedRow?.ended_at
      ? [{ label: 'Settled', value: <span className={MONO}>{fmtTimestamp(listedRow.ended_at, timeZone)}</span> }]
      : []),
    ...(runId
      ? [
          {
            label: 'Run',
            value: (
              <Link
                to={`${base}/verify` as never}
                search={{ run: [runId] } as never}
                title={runId}
                className={cn(LINK, MONO, 'font-normal')}
              >
                {fmtShortId(runId)}
              </Link>
            ),
          },
        ]
      : []),
  ];

  const tabs: readonly { readonly id: ExecutionDetailTab; readonly label: string; readonly count?: string }[] = [
    { id: 'overview', label: 'Requirements', ...(rows.length > 0 ? { count: String(rows.length) } : {}) },
    { id: 'invocations', label: 'Pipeline' },
    {
      id: 'publications',
      label: 'Artifacts & outputs',
      // Published outputs are read only when this tab opens; until then the count is a floor.
      count: `${slots.length + 1 + (publicationsPage?.items.length ?? 0)}${outputsCounted ? '' : '+'}`,
    },
    ...(groupSlotNames.length > 0 || tab === 'group' ? [{ id: 'group' as const, label: 'Group members' }] : []),
    ...(rows.some(isDrift) || tab === 'drift' ? [{ id: 'drift' as const, label: 'Drift history' }] : []),
    ...(exec.pull_request || tab === 'review' ? [{ id: 'review' as const, label: 'Pull request' }] : []),
  ];
  const activeTab = graphOpen ? 'graph' : tab === 'inputs' ? 'publications' : tab;

  /** What a shared or copied link pins: the exact result, and the judgment on screen. */
  const pinned: ExecutionSelection = {
    ...selection,
    ...(exec.result_id ? { resultId: exec.result_id } : {}),
    ...(tab === 'overview' && selectedRow ? { requirement: selectedRow.id } : {}),
  };

  const shareReason =
    repeatedAt === undefined
      ? undefined
      : 'Several judgments share this requirement ID, and a short link cannot name one of them yet. Copy link keeps the exact judgment.';

  function judgmentUrl(): string {
    const link: ExecutionRouteSearch = {
      ...search,
      ...(pinned.resultId ? { result_id: pinned.resultId } : {}),
      ...(pinned.requirement ? { requirement: pinned.requirement } : {}),
      ...(repeatedAt === undefined ? {} : { reqAt: String(repeatedAt) }),
    };
    const query = new URLSearchParams();
    for (const [name, value] of Object.entries(link)) if (value !== undefined) query.set(name, String(value));
    const suffix = query.size > 0 ? `?${query}` : '';
    return `${window.location.origin}${base}/verify/executions/${encodeURIComponent(executionId)}${suffix}`;
  }

  /* ── Lists ─────────────────────────────────────────────────────────── */

  const requirementList = (
    <section aria-label="Requirements">
      <Strip title="Requirements">
        {failedAt.length > 0 && (
          <button type="button" onClick={nextFailed} aria-keyshortcuts="n" title="Next failed (N)" className={STRIP_ACTION}>
            Next failed
            <ArrowDown size={14} aria-hidden="true" />
          </button>
        )}
      </Strip>
      {rows.length === 0 && (
        <p className={EMPTY_ROW}>
          {verifierUid && verifierCardQuery.isPending ? 'Loading requirements…' : 'No requirements recorded'}
        </p>
      )}
      {rows.map((row, index) => {
        const active = selected?.kind === 'requirement' && selected.index === index;
        return (
          <button
            key={`${index}:${row.id}`}
            type="button"
            data-requirement-id={row.id}
            data-selected={active ? 'true' : 'false'}
            aria-current={active ? 'true' : undefined}
            onClick={() => select({ kind: 'requirement', index })}
            className={cn(ROW, active && ROW_SELECTED)}
          >
            <span className="min-w-0 flex-1 truncate">{requirementLabel(row)}</span>
            <Outcome value={row.outcome ?? 'pending'} />
          </button>
        );
      })}
    </section>
  );

  const stepTimeline = (
    <StepTimeline
      steps={steps}
      loading={(needsDetails && detailsQuery.isPending) || (verifierUid !== null && verifierCardQuery.isPending)}
      selectedId={selected?.kind === 'step' ? selected.id : undefined}
      onSelect={(id) => select({ kind: 'step', id })}
    />
  );

  const detailsProblem = needsDetails && detailsQuery.isError && (
    <div className="border-b border-[var(--border-soft)] p-3">
      <ProblemNotice title="Step and evidence details unavailable" problem={shownProblem(detailsQuery.error)} />
    </div>
  );

  const inputList = (
    <section aria-label="Inputs">
      <Strip title="Inputs">
        <span className="tabular-nums">{slots.length}</span>
      </Strip>
      {slots.length === 0 && <p className={EMPTY_ROW}>No inputs recorded</p>}
      {slots.map((slot) => {
        const active = selected?.kind === 'input' && selected.slot === slot;
        const Icon = inputIcon(evidence[slot]);
        return (
          <button
            key={slot}
            type="button"
            data-input-slot={slot}
            aria-current={active ? 'true' : undefined}
            onClick={() => select({ kind: 'input', slot })}
            className={cn(ROW, active && ROW_SELECTED)}
          >
            <Icon size={16} aria-hidden="true" className="shrink-0 text-[var(--muted)]" />
            <span className="min-w-0 flex-1 truncate">{inputLabel(slot, evidence[slot])}</span>
            <ChevronRight size={16} aria-hidden="true" className="shrink-0 text-[var(--muted)]" />
          </button>
        );
      })}
    </section>
  );

  const reportList = reviewState && reviewState !== 'no_retained_envelope' && (
    <section aria-label="Code review report">
      <Strip title="Code review report">
        {!selection.finding && (
          <button
            type="button"
            aria-expanded={reportOpen}
            onClick={() => setReportRequested(!reportRequested)}
            className={STRIP_ACTION}
          >
            {reportOpen ? 'Hide report' : 'Inspect report'}
          </button>
        )}
      </Strip>
      {reportOpen &&
        (resolvedReport.state !== 'selected' ? (
          <div className="p-3">
            <Notice
              tone="info"
              title={`Review report: ${resolvedReport.state}`}
              detail={resolvedReport.detail ?? 'No server-selected code review report is available for this execution.'}
            />
          </div>
        ) : (
          <div data-report-source-step={resolvedReport.source?.step ?? ''}>
            <p className={cn('m-0 border-b border-[var(--border-soft)] py-2.5 text-[13px] text-[var(--muted)]', PAD_X)}>
              Selected source:{' '}
              <code className="font-mono">
                {`${resolvedReport.source?.step}${typeof resolvedReport.source?.item === 'number' ? `[${resolvedReport.source.item}]` : ''}`}
              </code>
              {resolvedReport.report ? ` · ${resolvedReport.report.summary}` : ''}
            </p>
            {resolvedReport.findingIds.map((id) => {
              const active = selection.finding === id;
              return (
                <button
                  key={id}
                  type="button"
                  data-finding-button={id}
                  aria-current={active ? 'true' : undefined}
                  onClick={() => select({ kind: 'finding', id })}
                  className={cn(ROW, active && ROW_SELECTED)}
                >
                  <span className="truncate">
                    {resolvedReport.report?.findings.find((each) => each.id === id)?.title ?? id}
                  </span>
                </button>
              );
            })}
          </div>
        ))}
    </section>
  );

  /* ── Reading pane ──────────────────────────────────────────────────── */

  const graph = (
    <VerifierGraph
      unavailable={verifierCardQuery.isError}
      loading={verifierUid !== null && verifierCardQuery.isPending}
      laidGraph={laidGraph}
      rows={rows}
      steps={steps}
      selected={selected}
      onSelect={select}
    />
  );

  const resultReport = (
    <ResultReport exec={exec} rows={rows} onSelect={(index) => select({ kind: 'requirement', index })} />
  );

  /** Every item of the selected item's kind, for stepping through them. */
  function siblings(): readonly Selected[] {
    switch (selected?.kind) {
      case 'requirement':
        return rows.map((_, index) => ({ kind: 'requirement', index }));
      case 'step':
        return steps.map(({ id }) => ({ kind: 'step', id }));
      case 'input':
        return slots.map((slot) => ({ kind: 'input', slot }));
      case 'finding':
        return resolvedReport.findingIds.map((id) => ({ kind: 'finding', id }));
      default:
        return [];
    }
  }
  const around = siblings();
  const position = around.findIndex((each) => selected !== null && sameSelection(each, selected));

  const stepper = selected && around.length > 1 && position >= 0 && (
    <span className="ml-auto flex shrink-0 gap-1.5">
      {([-1, 1] as const).map((by) => {
        const next = around[(position + by + around.length) % around.length];
        const Icon = by < 0 ? ChevronUp : ChevronDown;
        const label = `${by < 0 ? 'Previous' : 'Next'} ${selected.kind}`;
        return (
          <Button
            key={by}
            type="button"
            size="xs"
            aria-label={label}
            title={label}
            onClick={() => next && select(next)}
            className="w-7 px-0"
          >
            <Icon size={16} aria-hidden="true" />
          </Button>
        );
      })}
    </span>
  );

  function readingPane(): ReactNode {
    if (selected?.kind === 'finding') {
      return (
        <FindingDetail
          id={selected.id}
          known={selectedFindingExists}
          details={detailsQuery}
          finding={resolvedReport.report?.findings.find((each) => each.id === selected.id)}
          feedback={feedbackQuery}
          onNextPage={(feedbackCursor) => updateExecSearch({ feedbackCursor })}
          stepper={stepper}
        />
      );
    }
    if (selected?.kind === 'input') {
      return (
        <InputDetail
          key={selected.slot}
          reader={reader}
          slot={selected.slot}
          declared={evidence[selected.slot]}
          tracePath={tracePath}
          stepper={stepper}
        />
      );
    }
    if (selected?.kind === 'step') {
      return (
        <StepDetail
          id={selected.id}
          step={steps.find((each) => each.id === selected.id)}
          loading={needsDetails && detailsQuery.isPending}
          rows={rows}
          onSelectRequirement={(index) => select({ kind: 'requirement', index })}
          onHistory={tab === 'invocations' ? undefined : () => updateExecSearch({ tab: 'invocations', view: undefined })}
          stepper={stepper}
        />
      );
    }
    if (selectedRow) {
      return (
        <RequirementDetail
          key={selected?.index}
          reader={reader}
          row={selectedRow}
          evidence={evidence}
          onDrift={
            isDrift(selectedRow)
              ? () => updateExecSearch({ tab: 'drift', view: undefined, requirement: selectedRow.id })
              : undefined
          }
          stepper={stepper}
        />
      );
    }
    return (
      <>
        {selection.requirement && !verifierCardQuery.isLoading && (
          <Notice
            tone="warn"
            title="Requirement not found"
            detail={`"${selection.requirement}" is not a requirement of this execution.`}
            className="mb-4"
          />
        )}
        {/* Live work opens on its pipeline; a settled execution opens on what it concluded. */}
        {terminal || graphOpen ? resultReport : graph}
      </>
    );
  }

  const invocationHistory = (
    <section aria-label="Invocation history" className="-mx-[26px] max-[1350px]:-mx-5 max-[899px]:-mx-[15px]">
      <Strip title="Invocation history" className="border-t" />
      {ranDirectly(exec, invocationsQuery.error) ? (
        <p className={EMPTY_ROW}>Ran directly, so no separate attempts were recorded</p>
      ) : invocationsQuery.isError ? (
        <div className="p-4">
          <ProblemNotice problem={shownProblem(invocationsQuery.error)} />
        </div>
      ) : invocationsQuery.isPending ? (
        <p className={EMPTY_ROW}>Loading invocations…</p>
      ) : invocationsQuery.data.items.length === 0 ? (
        <EmptyState title="No invocations" />
      ) : (
        <>
          <Table className="text-[13px]">
            <thead>
              <tr className="border-b border-[var(--border)]">
                {['Step', 'Item / Iter', 'Attempt', 'State', 'Detail'].map((label) => (
                  <TableHeaderCell key={label}>{label}</TableHeaderCell>
                ))}
              </tr>
            </thead>
            <tbody>
              {invocationsQuery.data.items.map((inv, idx) => {
                const invCoord = producerKey(inv.producer);
                const active = producersEqual(selection.invocation, inv.producer);
                const outcome =
                  inv.state === 'action' ? inv.status : inv.state === 'requirement' ? inv.outcome : undefined;
                return (
                  <tr
                    key={`${invCoord}-${idx}`}
                    data-invocation-step={inv.producer.step_id}
                    data-invocation-coord={invCoord}
                    data-selected={active ? 'true' : 'false'}
                    onClick={() =>
                      updateExecSearch({
                        ...NO_SELECTION,
                        invStep: inv.producer.step_id,
                        invAttempt: String(inv.producer.attempt),
                        invItem: indexParam(inv.producer.item_index),
                        invIter: indexParam(inv.producer.iteration_index),
                      })
                    }
                    className={cn(
                      'cursor-pointer border-b border-[var(--border-soft)]',
                      active
                        ? 'bg-[var(--declare-soft)] [&>:first-child]:shadow-[inset_3px_0_0_var(--declare)]'
                        : 'hover:bg-[var(--surface-hover)]',
                    )}
                  >
                    <td className="px-3">
                      <button type="button" className={cn(LINK, MONO, 'font-normal')}>
                        {inv.producer.step_id}
                      </button>
                    </td>
                    <td className="px-3 font-mono text-[var(--muted)]">
                      {inv.producer.item_index ?? '—'} / {inv.producer.iteration_index ?? '—'}
                    </td>
                    <td className="px-3 font-mono">{inv.producer.attempt}</td>
                    <td className="px-3 text-[var(--muted)]">{fmtCode(inv.state)}</td>
                    <td className="px-3">
                      {outcome ? (
                        <Outcome value={outcome} />
                      ) : (
                        <span className="text-[var(--muted)]">{inv.reason ?? 'Started'}</span>
                      )}
                    </td>
                  </tr>
                );
              })}
            </tbody>
          </Table>
          <Pager
            canGoBack={invHistory.length > 0 || Boolean(selection.invCursor)}
            canGoOn={Boolean(invocationsQuery.data.next_cursor)}
            onBack={() => {
              const prev = invHistory[invHistory.length - 1];
              setInvHistory((h) => h.slice(0, -1));
              updateExecSearch({ invCursor: prev });
            }}
            onNext={() => {
              if (!invocationsQuery.data.next_cursor) return;
              setInvHistory((h) => [...h, selection.invCursor]);
              updateExecSearch({ invCursor: invocationsQuery.data.next_cursor ?? undefined });
            }}
          />
        </>
      )}
    </section>
  );

  /* ── Artifacts & outputs ───────────────────────────────────────────── */

  const showingResult = !selection.publication && selected?.kind !== 'input';
  const resultLabel = exec.result ? 'Verification result' : 'Execution record';

  const outputList = (
    <section aria-label="Outputs">
      <Strip title="Outputs" />
      {/* Always listed, so the pane this tab opens on has a selected row even before a result exists. */}
      <button
        type="button"
        aria-current={showingResult ? 'true' : undefined}
        onClick={() => updateExecSearch(NO_SELECTION)}
        className={cn(ROW, showingResult && ROW_SELECTED)}
      >
        <FileCheck size={16} aria-hidden="true" className="shrink-0 text-[var(--muted)]" />
        <span className="min-w-0 flex-1 truncate">{resultLabel}</span>
        <ChevronRight size={16} aria-hidden="true" className="shrink-0 text-[var(--muted)]" />
      </button>
      {tab !== 'publications' ? (
        <div className="p-3">
          <Button type="button" size="xs" onClick={() => updateExecSearch({ tab: 'publications' })}>
            Load published outputs
          </Button>
        </div>
      ) : neverPublished || publicationsQuery.data?.items.length === 0 ? (
        <p className={EMPTY_ROW}>No published outputs</p>
      ) : publicationsQuery.isError ? (
        <div className="p-3">
          <ProblemNotice problem={shownProblem(publicationsQuery.error)} />
        </div>
      ) : publicationsQuery.isPending ? (
        <p className={EMPTY_ROW}>Loading publications…</p>
      ) : (
        <>
          {publicationsQuery.data.items.map((pub, idx) => {
            const active =
              selection.publication !== undefined &&
              selection.publication.name === pub.name &&
              producersEqual(selection.publication.producer, pub.producer);
            return (
              <div
                key={`${producerKey(pub.producer)}-${pub.name}-${idx}`}
                data-publication-coord={`${producerKey(pub.producer)}:${pub.name}`}
                data-selected={active ? 'true' : 'false'}
                className={cn(ROW, 'h-auto min-h-11 cursor-default py-1.5', active && ROW_SELECTED)}
              >
                <button
                  type="button"
                  onClick={() =>
                    updateExecSearch({
                      ...NO_SELECTION,
                      pubStep: pub.producer.step_id,
                      pubName: pub.name,
                      pubItem: indexParam(pub.producer.item_index),
                      pubIter: indexParam(pub.producer.iteration_index),
                      pubAttempt: String(pub.producer.attempt),
                    })
                  }
                  className={cn('min-w-0 flex-1 cursor-pointer rounded-sm text-left', FOCUS)}
                >
                  <span className="block truncate">
                    {pub.producer.step_id}/{pub.name}
                  </span>
                  <span className="block truncate text-[12px] font-normal text-[var(--muted)]">
                    item {pub.producer.item_index ?? '—'} · iter {pub.producer.iteration_index ?? '—'} · attempt{' '}
                    {pub.producer.attempt} · {pub.kind}
                  </span>
                </button>
                {pub.kind === 'file' && (
                  <Button
                    type="button"
                    size="xs"
                    disabled={downloadBusyKey !== null}
                    onClick={() => void handleDownload(pub.producer, pub.name)}
                  >
                    Download
                  </Button>
                )}
              </div>
            );
          })}
          {(pubHistory.length > 0 || selection.pubCursor || publicationsQuery.data.next_cursor) && (
            <Pager
              canGoBack={pubHistory.length > 0 || Boolean(selection.pubCursor)}
              canGoOn={Boolean(publicationsQuery.data.next_cursor)}
              onBack={() => {
                const prev = pubHistory[pubHistory.length - 1];
                setPubHistory((h) => h.slice(0, -1));
                updateExecSearch({ pubCursor: prev });
              }}
              onNext={() => {
                if (!publicationsQuery.data.next_cursor) return;
                setPubHistory((h) => [...h, selection.pubCursor]);
                updateExecSearch({ pubCursor: publicationsQuery.data.next_cursor ?? undefined });
              }}
            />
          )}
        </>
      )}
      {/* A slot stays reachable by name when neither the definition nor the details name it. */}
      <form
        onSubmit={(event) => {
          event.preventDefault();
          const slot = String(new FormData(event.currentTarget).get('slot') ?? '').trim();
          if (slot) select({ kind: 'input', slot });
        }}
        className="flex items-center gap-2 p-3"
      >
        <Input name="slot" aria-label="Input slot name" placeholder="Open an input slot by name" className="max-w-[260px]" />
        <Button type="submit">Open</Button>
      </form>
    </section>
  );

  const publicationPreview = selection.publication && (
    <>
      <ReaderTitle title={selection.publication.name} />
      <Byline>
        {[selection.publication.producer.step_id, `attempt ${selection.publication.producer.attempt}`]}
      </Byline>
      <div className="mt-4 border-t border-[var(--border)] pt-4">
        {publicationQuery.isError ? (
          <ProblemNotice problem={shownProblem(publicationQuery.error)} />
        ) : publicationQuery.isPending ? (
          <p className={PENDING}>Loading publication…</p>
        ) : publicationQuery.data.kind === 'json' ? (
          <div data-publication-kind="json">
            <CodeBlock code={JSON.stringify(publicationQuery.data.value, null, 2)} language="json" copyable />
          </div>
        ) : publicationQuery.data.kind === 'directory' ? (
          <div data-publication-kind="directory">
            <h3 className={HEADING}>
              Directory manifest <Count>{publicationQuery.data.manifest.files.length} files</Count>
            </h3>
            <ul className="m-0 mt-2 list-none p-0">
              {publicationQuery.data.manifest.files.map((entry) => (
                <li
                  key={entry.path}
                  data-directory-entry={entry.path}
                  className="flex items-center justify-between gap-2 border-b border-[var(--border-soft)] py-2 font-mono text-[13px]"
                >
                  <span className="min-w-0 [overflow-wrap:anywhere]">
                    {entry.path} <span className="text-[var(--muted)]">({entry.size_bytes} B)</span>
                  </span>
                  <Button
                    type="button"
                    size="xs"
                    className="font-sans"
                    disabled={downloadBusyKey !== null}
                    onClick={() => {
                      updateExecSearch({ pubPath: entry.path });
                      void handleDownload(publicationQuery.data.producer, publicationQuery.data.name, entry.path);
                    }}
                  >
                    Download
                  </Button>
                </li>
              ))}
            </ul>
          </div>
        ) : pubTextQuery.isError ? (
          <ProblemNotice problem={shownProblem(pubTextQuery.error)} />
        ) : pubTextQuery.isPending ? (
          <p className={PENDING}>Loading text preview…</p>
        ) : (
          <div data-publication-kind="file" className="grid gap-2">
            <div className="flex items-center justify-between gap-2 text-[13px] text-[var(--muted)]">
              <span className="min-w-0 font-mono [overflow-wrap:anywhere]">
                {pubTextQuery.data.path} ({pubTextQuery.data.size_bytes} B)
              </span>
              <Button
                type="button"
                size="xs"
                disabled={downloadBusyKey !== null}
                onClick={() => void handleDownload(publicationQuery.data.producer, publicationQuery.data.name)}
              >
                Download file
              </Button>
            </div>
            <CodeBlock code={pubTextQuery.data.text} language={languageOfPath(pubTextQuery.data.path)} copyable />
          </div>
        )}
      </div>
    </>
  );

  /* ── Page ──────────────────────────────────────────────────────────── */

  const relatedLink = cn(
    'flex min-h-8 items-center gap-[7px] rounded-md px-1.5 text-[13px] tracking-[-0.018em] text-[var(--muted)] no-underline hover:bg-[var(--declare-soft)] hover:text-[var(--declare)]',
    FOCUS,
  );

  return (
    <div className="flex min-h-full flex-col min-[900px]:h-full">
      <TopBarActions>
        <span className="relative inline-flex">
          <Link2 size={16} aria-hidden="true" className="pointer-events-none absolute top-2 left-2" />
          <CopyButton
            text={judgmentUrl}
            label="Copy link"
            className={cn(
              CONTROL,
              'border-transparent bg-transparent pr-2 pl-[30px] text-[13px] max-[521px]:w-8 max-[521px]:pr-0 max-[521px]:text-[0px]',
            )}
          />
        </span>
        {/* The bar has no room for the reason, so it becomes the tooltip and stays in the accessible description. */}
        <span title={shareReason} className="inline-flex [&>span]:sr-only">
          <ShareDialog
            tenantKey={tenant}
            disabledReason={shareReason}
            buildTarget={() => ({ route_kind: 'execution', ...selectionToShortLinkState(pinned) })}
          />
        </span>
      </TopBarActions>
      <SidebarExtra>
        <nav aria-label="Related">
          <h2 className="m-0 mx-[9px] mt-2 mb-1.5 text-[13px] font-semibold text-[var(--muted)]">Related</h2>
          <Link to={`${base}/verify` as never} className={relatedLink}>
            <ListChecks size={16} aria-hidden="true" className="shrink-0" />
            Executions
          </Link>
          {traceId && (
            <Link to={tracePath(traceId) as never} className={relatedLink}>
              <Activity size={16} aria-hidden="true" className="shrink-0" />
              Trace
            </Link>
          )}
        </nav>
      </SidebarExtra>

      <header className="shrink-0 px-6 pt-[19px] pb-3.5 max-[899px]:px-3.5 max-[899px]:pt-3 max-[899px]:pb-1.5">
        {/* The title names the Verifier, so the exact execution is still announced by its ID. */}
        <p className="sr-only">{`execution · ${executionId}`}</p>
        <div className="flex flex-wrap items-center gap-x-4 gap-y-2 max-[899px]:gap-x-2.5">
          <h1 className="m-0 min-w-0 text-[23px] font-semibold tracking-[-0.035em] text-[var(--text)] [overflow-wrap:anywhere] max-[899px]:text-[19px]">
            {verifierName ?? fmtShortId(exec.execution_id)}
            {verifierName && verifierVersion && (
              <span className="ml-1.5 text-[16px] font-normal tracking-[-0.015em] text-[var(--muted)]">
                v{String(verifierVersion)}
              </span>
            )}
          </h1>
          <Outcome
            value={verdict ?? exec.status}
            label={verdict ? undefined : lifecycleStatusDisplay(exec)}
            className="text-[14px] font-semibold"
          />
          {exec.result && rows.length > 0 && (
            <span className="border-[var(--border)] text-[14px] max-[899px]:text-[13px] min-[900px]:border-l min-[900px]:pl-[15px]">
              {verdictSummary(rows)}
            </span>
          )}
          {(traceId || !terminal) && (
            <span className="ml-auto flex items-center gap-2">
              {!terminal && (
                <Button type="button" variant="danger" size="sm" disabled={isActionPending} onClick={handleCancel}>
                  {recovery.state === 'submitting' && recovery.action.kind === 'cancel'
                    ? 'Submitting…'
                    : 'Cancel execution'}
                </Button>
              )}
              {traceId && (
                <Link to={tracePath(traceId) as never} className={CONTROL}>
                  <Activity size={16} aria-hidden="true" />
                  Open trace
                  <ArrowUpRight size={14} aria-hidden="true" />
                </Link>
              )}
            </span>
          )}
        </div>
        <dl className="m-0 mt-2.5 flex flex-wrap items-baseline gap-x-[25px] gap-y-1 text-[13px] max-[1350px]:gap-x-[18px] max-[899px]:gap-x-[13px]">
          {facts.map(({ label, value }) => (
            <div key={label} className="flex min-w-0 items-baseline gap-1.5">
              <dt className="text-[var(--muted)]">{label}</dt>
              <dd className="m-0 min-w-0 font-medium text-[var(--text)] [overflow-wrap:anywhere]">{value}</dd>
            </div>
          ))}
        </dl>
      </header>

      <div className="grid shrink-0 gap-3 px-6 pt-1 pb-3 empty:hidden max-[899px]:px-3.5">
        {invalidSelection && <Notice tone="warn" title="Unavailable selection" detail={invalidSelection} />}
        {recovery.state === 'confirmed' && <Notice tone="ok" title={recovery.detail} />}
        {recovery.state === 'superseded' && <Notice tone="warn" title="Action superseded" detail={recovery.detail} />}
        {recovery.state === 'reading' && (
          <Notice
            tone="info"
            title="Checking authoritative execution status…"
            detail="Reading exact execution state once without replaying the action."
          />
        )}
        {recovery.state === 'unknown' && (
          <div data-recovery-state="unknown">
            <Notice tone="warn" title="Outcome unknown" detail={recovery.detail}>
              <Button type="button" size="xs" onClick={handleCheckStatus}>
                Check status
              </Button>
            </Notice>
          </div>
        )}
        {mutProblem && <ProblemNotice problem={mutProblem} />}
        {downloadProblem && <ProblemNotice problem={downloadProblem} />}
        {waitingSlots.length > 0 && (
          <Notice tone="info" title="Waiting for evidence" detail={`Not received yet: ${waitingSlots.join(', ')}`} />
        )}
        {pendingApprovals.map((approval) => (
          <Notice
            key={approval.approval_id}
            tone="warn"
            title={approval.message}
            detail={`Step ${approval.step_id} is waiting for approval.`}
          >
            <div className="flex flex-wrap items-center gap-2 pt-1">
              <Input
                aria-label="Approval reason"
                placeholder="Optional reason…"
                value={approvalReason}
                onChange={(event) => setApprovalReason(event.currentTarget.value)}
                className="max-w-[360px]"
              />
              <Button
                type="button"
                variant="primary"
                disabled={isActionPending}
                onClick={() => handleApproval(approval.approval_id, 'approved')}
              >
                Approve
              </Button>
              <Button
                type="button"
                variant="danger"
                disabled={isActionPending}
                onClick={() => handleApproval(approval.approval_id, 'rejected')}
              >
                Reject
              </Button>
            </div>
          </Notice>
        ))}
      </div>

      <nav
        aria-label="Execution sections"
        onClick={dropPointerFocus}
        className={cn(TAB_STRIP, 'shrink-0 overflow-y-hidden px-6 max-[899px]:gap-[15px] max-[899px]:px-3.5')}
      >
        {tabs.map(({ id, label, count }) => (
          <button
            key={id}
            type="button"
            aria-current={activeTab === id ? 'true' : undefined}
            // Each tab opens on its own first item; only a chosen requirement carries over.
            onClick={() => updateExecSearch({ ...NO_ITEM, tab: id, view: undefined })}
            className={cn(TAB, TAB_SIZE, activeTab === id && TAB_ACTIVE)}
          >
            {label}
            {count !== undefined && <span className="text-[13px] font-normal text-[var(--muted)]">{count}</span>}
          </button>
        ))}
        <button
          type="button"
          aria-current={graphOpen ? 'true' : undefined}
          onClick={() => updateExecSearch({ ...NO_ITEM, tab: undefined, view: 'graph' })}
          className={cn(TAB, TAB_SIZE, 'ml-auto', graphOpen && TAB_ACTIVE)}
        >
          <Network size={16} aria-hidden="true" />
          Graph
        </button>
      </nav>

      {tab === 'overview' && !graphOpen && (
        <Split
          first={requirementList}
          rest={
            <>
              {steps.length > 0 && stepTimeline}
              {detailsProblem}
              {inputList}
              {reportList}
            </>
          }
        >
          {readingPane()}
        </Split>
      )}

      {graphOpen && (
        <Split first={<div className="p-5 max-[899px]:p-3.5">{graph}</div>}>
          {readingPane()}
        </Split>
      )}

      {tab === 'invocations' && (
        <Split
          first={
            <>
              {inputList}
              {stepTimeline}
              {detailsProblem}
            </>
          }
          rest={requirementList}
        >
          <div className="pb-5">{readingPane()}</div>
          {invocationHistory}
        </Split>
      )}

      {filesOpen && (
        <Split
          first={
            <>
              {inputList}
              {detailsProblem}
              {outputList}
            </>
          }
        >
          {publicationPreview || (selected?.kind === 'input' ? readingPane() : resultReport)}
        </Split>
      )}

      {tab === 'group' && (
        <div className={PLAIN_BODY}>
          <h2 className={cn(HEADING, 'mb-3')}>Pinned group members</h2>
          <div className="mb-3 flex flex-wrap gap-2">
            {groupSlotNames.map((slot) => (
              <Button
                key={slot}
                type="button"
                size="xs"
                aria-pressed={activeGroupSlot === slot}
                className={cn(activeGroupSlot === slot && PICKED)}
                onClick={() => updateExecSearch({ slot, groupOffset: undefined })}
              >
                {slot}
              </Button>
            ))}
          </div>
          {activeGroupSlot && groupMembersQuery.isError && (
            <ProblemNotice problem={shownProblem(groupMembersQuery.error)} />
          )}
          {activeGroupSlot && groupMembersQuery.isPending && <p className={PENDING}>Loading group members…</p>}
          {activeGroupSlot && groupMembersQuery.data && (
            <>
              {groupMembersQuery.data.problem && <ProblemNotice problem={groupMembersQuery.data.problem} />}
              <ul className="m-0 list-none border-t border-[var(--border)] p-0 text-[13px]">
                {groupMembersQuery.data.items.map((m) => (
                  <li
                    key={`${m.ordinal}:${m.execution_id}`}
                    data-member-ordinal={m.ordinal}
                    data-member-execution={m.execution_id}
                    data-member-result={m.result_id ?? ''}
                    className="flex min-h-11 flex-wrap items-center justify-between gap-x-3 gap-y-1 border-b border-[var(--border-soft)] py-1.5"
                  >
                    <span className="inline-flex min-w-0 items-center gap-2 font-mono [overflow-wrap:anywhere]">
                      <span className="text-[var(--muted)]">#{m.ordinal}</span>
                      {m.result_id !== null ? (
                        <Link
                          to={
                            `${base}/verify/executions/${encodeURIComponent(m.execution_id)}?result_id=${encodeURIComponent(m.result_id)}` as never
                          }
                          className={cn(LINK, MONO, 'font-normal')}
                        >
                          {m.execution_id}
                        </Link>
                      ) : (
                        <span data-recorded-absence="true" className="text-[var(--muted)]">
                          {m.execution_id}
                        </span>
                      )}
                    </span>
                    {m.result_id === null ? (
                      <span className="text-[var(--muted)]">No result recorded at cutoff</span>
                    ) : m.verdict || m.status ? (
                      <Outcome value={m.verdict ?? m.status ?? ''} />
                    ) : (
                      <span className="text-[var(--muted)]">Evidence unavailable</span>
                    )}
                  </li>
                ))}
              </ul>
              <Pager
                canGoBack={groupOffset > 0}
                canGoOn={groupOffset + 50 < groupMembersQuery.data.total}
                onBack={() =>
                  updateExecSearch({ groupOffset: groupOffset <= 50 ? undefined : String(groupOffset - 50) })
                }
                onNext={() => updateExecSearch({ groupOffset: String(groupOffset + 50) })}
              >
                {groupMembersQuery.data.items.length === 0
                  ? `0 of ${groupMembersQuery.data.total}`
                  : `${groupOffset + 1}–${groupOffset + groupMembersQuery.data.items.length} of ${groupMembersQuery.data.total}`}
              </Pager>
            </>
          )}
        </div>
      )}

      {tab === 'drift' && (
        <div className={PLAIN_BODY}>
          <h2 className={cn(HEADING, 'mb-3')}>Drift history</h2>
          <div className="mb-3 flex flex-wrap gap-2">
            {[...new Set(rows.map((row) => row.id))].map((id) => (
              <Button
                key={id}
                type="button"
                size="xs"
                aria-pressed={activeDriftReq === id}
                title={id}
                className={cn(activeDriftReq === id && PICKED)}
                onClick={() => updateExecSearch({ requirement: id, reqAt: undefined })}
              >
                {readable(id)}
              </Button>
            ))}
          </div>
          {!activeDriftReq ? (
            <p className={PENDING}>Choose a requirement to read its drift history.</p>
          ) : driftQuery.isError ? (
            <ProblemNotice problem={shownProblem(driftQuery.error)} />
          ) : driftQuery.isPending ? (
            <p className={PENDING}>Loading drift history…</p>
          ) : driftQuery.data.history.length === 0 ? (
            <EmptyState title="No drift history" />
          ) : (
            <ul className="m-0 list-none border-t border-[var(--border)] p-0 font-mono text-[13px]">
              {driftQuery.data.history.map((pt) => (
                <li
                  key={pt.execution_id}
                  className="flex flex-wrap justify-between gap-2 border-b border-[var(--border-soft)] py-2.5"
                >
                  <span>
                    {fmtShortId(pt.execution_id)}{' '}
                    <span className="text-[var(--muted)]">· {fmtTimestamp(pt.ended_at, timeZone)}</span>
                  </span>
                  <span className="min-w-0 [overflow-wrap:anywhere]">{JSON.stringify(pt.scores)}</span>
                </li>
              ))}
            </ul>
          )}
        </div>
      )}

      {tab === 'review' && (
        <div className={PLAIN_BODY}>
          <h2 className={cn(HEADING, 'mb-3')}>Pull request review association</h2>
          {reviewQuery.isError ? (
            <ProblemNotice problem={shownProblem(reviewQuery.error)} />
          ) : reviewQuery.isPending ? (
            <p className={PENDING}>Loading review association…</p>
          ) : (
            <KeyValueList
              items={[
                { label: 'Repository', value: reviewQuery.data.repository },
                { label: 'Generation', value: reviewQuery.data.generation, mono: true },
                { label: 'PR Number', value: reviewQuery.data.pr_number ?? '—', mono: true },
                { label: 'Head SHA', value: reviewQuery.data.head_sha ?? '—', mono: true },
              ]}
            />
          )}
        </div>
      )}
    </div>
  );
}

/* ── Shared presentation ───────────────────────────────────────────────── */

const PAD_X = 'px-[19px] max-[1350px]:px-[15px]';
const ROW = cn(
  'flex h-11 w-full cursor-pointer items-center gap-2.5 border-b border-[var(--border-soft)] text-left text-[14px] text-[var(--text)] hover:bg-[var(--surface-hover)]',
  PAD_X,
  FOCUS,
  'focus-visible:-outline-offset-2',
);
const ROW_SELECTED =
  'bg-[var(--declare-soft)] font-semibold text-[var(--declare)] shadow-[inset_3px_0_0_var(--declare)] hover:bg-[var(--declare-soft)]';
const EMPTY_ROW = cn('m-0 flex h-11 items-center border-b border-[var(--border-soft)] text-[13px] text-[var(--muted)]', PAD_X);
const STRIP_ACTION = cn(LINK, 'inline-flex items-center gap-1.5 text-[13px]');
const TAB_SIZE = 'h-[43px] max-[899px]:text-[13px]';
const PLAIN_BODY = 'min-h-0 flex-1 overflow-auto px-6 py-5 max-[899px]:px-3.5';
const PICKED = 'border-[var(--declare)] bg-[var(--declare-soft)] text-[var(--declare)]';
const HEADING = 'm-0 text-[14px] font-semibold tracking-[-0.01em] text-[var(--text)]';
const PROSE = 'm-0 max-w-[64ch] text-[14px] leading-[1.6] whitespace-pre-wrap text-[var(--text)] [overflow-wrap:anywhere]';
const PENDING = 'm-0 text-[13px] text-[var(--muted)]';

/** Every parameter that selects one item other than a requirement in the reading pane. */
const NO_ITEM: Partial<ExecutionRouteSearch> = {
  invStep: undefined,
  invItem: undefined,
  invIter: undefined,
  invAttempt: undefined,
  slot: undefined,
  finding: undefined,
  feedbackCursor: undefined,
  pubStep: undefined,
  pubName: undefined,
  pubItem: undefined,
  pubIter: undefined,
  pubAttempt: undefined,
  pubPath: undefined,
};

/** Every parameter that selects one item in the reading pane. */
const NO_SELECTION: Partial<ExecutionRouteSearch> = { ...NO_ITEM, requirement: undefined, reqAt: undefined };

type Selected =
  | { readonly kind: 'requirement'; readonly index: number }
  | { readonly kind: 'step'; readonly id: string }
  | { readonly kind: 'input'; readonly slot: string }
  | { readonly kind: 'finding'; readonly id: string };

function sameSelection(a: Selected, b: Selected): boolean {
  if (a.kind === 'requirement') return b.kind === 'requirement' && a.index === b.index;
  if (a.kind === 'input') return b.kind === 'input' && a.slot === b.slot;
  return a.kind === b.kind && 'id' in b && a.id === b.id;
}

type Evidence = Readonly<Record<string, InputDeclaration>>;

/** One requirement as recorded, or as declared while nothing has judged it. */
interface RequirementRow {
  readonly id: string;
  readonly statement: string;
  readonly step?: string | null;
  readonly outcome?: RequirementOutcome;
  readonly recorded?: RequirementResult;
  readonly details?: RequirementDetails;
  readonly check?: Check;
}

/** One step in plan order. `recorded` is absent until details arrive or while the step is unfinished. */
interface StepRow {
  readonly id: string;
  readonly declared?: Step;
  readonly recorded?: StepResult;
}

/** What identifies the execution an on-demand read belongs to. */
interface ReaderScope {
  readonly tenant: string;
  readonly viewer: string;
  readonly executionId: string;
}

/** Recorded judgments in their recorded order; the definition fills in only when none exist. */
function requirementRows(
  recorded: readonly RequirementResult[] | undefined,
  details: readonly RequirementDetails[] | undefined,
  spec: VerifierSpec | null,
): readonly RequirementRow[] {
  const declared = [
    ...(spec?.steps ?? []).flatMap((step) => (step.requirements ?? []).map((each) => ({ ...each, step: step.id }))),
    ...(spec?.requirements ?? []).map((each) => ({ ...each, step: null })),
  ];
  if (!recorded) return declared.map(({ id, statement, step, check }) => ({ id, statement, step, check }));
  return recorded.map((each) => {
    const detail = details?.find(
      (other) =>
        other.id === each.id &&
        (other.item_index ?? null) === (each.item_index ?? null) &&
        (other.iteration_index ?? null) === (each.iteration_index ?? null),
    );
    return {
      id: each.id,
      statement: each.statement,
      step: each.step,
      outcome: each.outcome,
      recorded: each,
      details: detail,
      check: detail?.check ?? declared.find((other) => other.id === each.id)?.check,
    };
  });
}

/** Where a requirement ID points when it was judged more than once: its first failure, else its first judgment. */
function requirementIndex(rows: readonly RequirementRow[], id: string): number {
  const failed = rows.findIndex((row) => row.id === id && row.outcome === 'failed');
  return failed >= 0 ? failed : rows.findIndex((row) => row.id === id);
}

function stepRows(recorded: readonly StepResult[] | undefined, spec: VerifierSpec | null): readonly StepRow[] {
  const declared = spec?.steps ?? [];
  if (!recorded) return declared.map((step) => ({ id: step.id, declared: step }));
  return recorded.map((step) => ({ id: step.id, recorded: step, declared: declared.find((each) => each.id === step.id) }));
}

const isDrift = (row: RequirementRow) => row.check?.kind === 'drift' || Boolean(row.recorded?.detail);

/**
 * Whether a progress read failed only because `exec` ran directly. A direct
 * execution settles without a queued state, so the server answers its
 * invocation and publication lists with not found: nothing is missing.
 */
const ranDirectly = (exec: VerificationExecutionState | undefined, error: unknown): boolean =>
  exec?.status === 'completed' &&
  Boolean(exec.result) &&
  error instanceof SpaHttpError &&
  error.problem.code === 'WYRD_VERIFICATION_404_EXECUTION_NOT_FOUND';

const indexParam = (index: number | null | undefined) =>
  index === null || index === undefined ? undefined : String(index);

/** A stable identifier as a label → "Refund window". The exact ID is always shown beside it. */
const readable = (id: string) => fmtCode(id.replaceAll('-', '_'));

function requirementLabel(row: RequirementRow): string {
  const { item_index: item, iteration_index: iteration } = row.recorded ?? {};
  return [
    readable(row.id),
    ...(typeof item === 'number' ? [`item ${item}`] : []),
    ...(typeof iteration === 'number' ? [`iteration ${iteration}`] : []),
  ].join(' · ');
}

/** The verdict in one line → "1 of 2 requirements failed". */
function verdictSummary(rows: readonly RequirementRow[]): string {
  const count = (outcome: RequirementOutcome) => rows.filter((row) => row.outcome === outcome).length;
  const noun = rows.length === 1 ? 'requirement' : 'requirements';
  if (count('failed') > 0) return `${count('failed')} of ${rows.length} ${noun} failed`;
  if (count('inconclusive') > 0) return `${count('inconclusive')} of ${rows.length} ${noun} inconclusive`;
  if (count('passed') === 0) return 'No requirement applied';
  return count('not_applicable') > 0 ? 'All applicable requirements passed' : 'All requirements passed';
}

const OUTCOMES: Readonly<Record<string, { readonly Icon: LucideIcon; readonly ink: string }>> = {
  passed: { Icon: CircleCheck, ink: 'text-[var(--ok-text)]' },
  succeeded: { Icon: CircleCheck, ink: 'text-[var(--ok-text)]' },
  failed: { Icon: CircleX, ink: 'text-[var(--danger-text)]' },
  errored: { Icon: CircleX, ink: 'text-[var(--danger-text)]' },
  timed_out: { Icon: Clock, ink: 'text-[var(--danger-text)]' },
  inconclusive: { Icon: CircleSlash, ink: 'text-[var(--warn-text)]' },
  waiting: { Icon: Clock, ink: 'text-[var(--warn-text)]' },
};
const NO_OUTCOME = { Icon: CircleDashed, ink: 'text-[var(--muted)]' };

/** An outcome or status as a glyph and a word, so color never carries it alone. */
function Outcome({
  value,
  label,
  className,
}: {
  readonly value: string;
  readonly label?: string;
  readonly className?: string;
}) {
  const { Icon, ink } = OUTCOMES[value] ?? NO_OUTCOME;
  return (
    <span className={cn('inline-flex shrink-0 items-center gap-1.5 text-[13px] font-medium whitespace-nowrap', ink, className)}>
      <Icon size={16} aria-hidden="true" className="shrink-0" />
      {label ?? fmtCode(value)}
    </span>
  );
}

function Strip({
  title,
  className,
  children,
}: {
  readonly title: string;
  readonly className?: string;
  readonly children?: ReactNode;
}) {
  return (
    <div
      className={cn(
        'flex h-[39px] items-center justify-between gap-2.5 border-b border-[var(--border)] bg-[var(--surface-2)] text-[13px] text-[var(--muted)]',
        PAD_X,
        className,
      )}
    >
      <h2 className="m-0 text-[13px] font-semibold text-[var(--text)]">{title}</h2>
      {children}
    </div>
  );
}

function Count({ children }: { readonly children: ReactNode }) {
  return <span className="ml-1 text-[13px] font-normal text-[var(--muted)]">{children}</span>;
}

/**
 * List beside reading pane, each scrolling on its own. Stacked below 900px, the
 * reading pane comes directly after `first`, ahead of the supporting lists.
 */
function Split({
  first,
  rest,
  children,
}: {
  readonly first: ReactNode;
  readonly rest?: ReactNode;
  readonly children: ReactNode;
}) {
  return (
    <div className="flex min-w-0 flex-col min-[900px]:grid min-[900px]:min-h-[420px] min-[900px]:flex-1 min-[900px]:grid-cols-[minmax(0,44%)_minmax(0,1fr)] min-[900px]:grid-rows-[minmax(0,1fr)]">
      {/* A fitted graph must not resize when its own height adds a scrollbar, so its pane keeps the gutter. */}
      <div className="contents min-[900px]:block min-[900px]:overflow-auto min-[900px]:border-r min-[900px]:border-[var(--border)] has-[[data-fit-graph]]:[scrollbar-gutter:stable]">
        <div className="order-1 min-w-0">{first}</div>
        {rest && <div className="order-3 min-w-0 max-[899px]:border-t max-[899px]:border-[var(--border)]">{rest}</div>}
      </div>
      <article
        aria-label="Reading pane"
        className="order-2 min-w-0 px-[26px] pt-5 pb-6 max-[1350px]:px-5 max-[899px]:border-t max-[899px]:border-[var(--border)] max-[899px]:p-[15px] min-[900px]:overflow-auto has-[[data-fit-graph]]:[scrollbar-gutter:stable]"
      >
        {children}
      </article>
    </div>
  );
}

function ReaderTitle({
  title,
  outcome,
  stepper,
}: {
  readonly title: string;
  readonly outcome?: ReactNode;
  readonly stepper?: ReactNode;
}) {
  return (
    <div className="flex items-center gap-3.5 max-[899px]:gap-1.5">
      <h2 className="m-0 min-w-0 text-[20px] font-semibold tracking-[-0.03em] text-[var(--text)] [overflow-wrap:anywhere] max-[899px]:text-[17px]">
        {title}
      </h2>
      {outcome}
      {stepper}
    </div>
  );
}

/** Muted identity line: the stable ID in mono, then where the item came from. */
function Byline({ children: [id, ...rest] }: { readonly children: readonly string[] }) {
  return (
    <p className="m-0 mt-1.5 text-[13px] text-[var(--muted)] [overflow-wrap:anywhere]">
      <code className="font-mono">{id}</code>
      {rest.map((each) => (
        <span key={each}>
          <span aria-hidden="true" className="mx-2.5">
            ·
          </span>
          {each}
        </span>
      ))}
    </p>
  );
}

function Block({
  title,
  count,
  rule,
  children,
}: {
  readonly title: string;
  readonly count?: string;
  readonly rule?: boolean;
  readonly children: ReactNode;
}) {
  return (
    <section className={cn('mt-[18px]', rule && 'border-t border-[var(--border)] pt-4')}>
      <h3 className={cn(HEADING, 'mb-1.5')}>
        {title}
        {count && <Count> {count}</Count>}
      </h3>
      {children}
    </section>
  );
}

function Pager({
  canGoBack,
  canGoOn,
  onBack,
  onNext,
  children,
}: {
  readonly canGoBack: boolean;
  readonly canGoOn: boolean;
  readonly onBack: () => void;
  readonly onNext: () => void;
  readonly children?: ReactNode;
}) {
  return (
    <div className="flex items-center justify-end gap-2 px-3 py-2">
      {children && <span className="mr-auto text-[13px] text-[var(--muted)] tabular-nums">{children}</span>}
      <Button type="button" size="xs" disabled={!canGoBack} onClick={onBack}>
        Previous
      </Button>
      <Button type="button" size="xs" disabled={!canGoOn} onClick={onNext}>
        Next
      </Button>
    </div>
  );
}

/* ── Evidence ──────────────────────────────────────────────────────────── */

function Mark({ children }: { readonly children: ReactNode }) {
  return <mark className="bg-[var(--observe-soft)] px-px text-[var(--text)]">{children}</mark>;
}

/** `text` with the first occurrence of each cited quote highlighted. */
function Marked({ text, quotes }: { readonly text: string; readonly quotes: readonly string[] }) {
  const parts: ReactNode[] = [];
  let at = 0;
  for (const { start, end } of quoteRanges(text, quotes)) {
    parts.push(text.slice(at, start), <Mark key={start}>{text.slice(start, end)}</Mark>);
    at = end;
  }
  return (
    <>
      {parts}
      {text.slice(at)}
    </>
  );
}

/** Text reads as prose; anything else stays exact JSON. */
function Value({ value, quotes = [] }: { readonly value: JsonValue; readonly quotes?: readonly string[] }) {
  if (typeof value === 'string') {
    return (
      <p className={cn(PROSE, 'max-h-[420px] overflow-auto')}>
        <Marked text={value} quotes={quotes} />
      </p>
    );
  }
  return <CodeBlock code={JSON.stringify(value, null, 2)} language="json" quotes={quotes} copyable />;
}

/** One accepted input, read only once it is opened. The server authorizes every read. */
function InputValue({
  reader,
  slot,
  quotes,
}: {
  readonly reader: ReaderScope;
  readonly slot: string;
  readonly quotes?: readonly string[];
}) {
  const query = useQuery(executionInputSlotQueryOptions(reader.tenant, reader.viewer, reader.executionId, slot));
  if (query.isError) return <ProblemNotice problem={shownProblem(query.error)} />;
  if (query.isPending) return <p className={PENDING}>Loading {slot}…</p>;
  return <Value value={query.data.value} quotes={quotes} />;
}

function locatorText(locator: Citation['locator']): string {
  if (!locator) return 'Whole source';
  if ('page' in locator) return `p. ${locator.page}`;
  if ('slide' in locator) return `slide ${locator.slide}`;
  if ('lines' in locator) {
    const { start, end } = locator.lines;
    return start === end ? `line ${start}` : `lines ${start}–${end}`;
  }
  if ('json_pointer' in locator) return locator.json_pointer || 'Whole document';
  const { page, x, y, width, height } = locator.region;
  return `p. ${page} · region ${x}, ${y}, ${width} × ${height}`;
}

/** The passage a citation points into, when details already carry that source inline as text. */
function citedText({ slot, locator }: Citation, evidence: Evidence): string | undefined {
  const source = evidence[slot];
  if (source?.kind !== 'json') return undefined;
  let value: JsonValue | undefined = source.value;
  if (locator && 'json_pointer' in locator) {
    for (const token of locator.json_pointer.split('/').slice(1)) {
      const key = token.replaceAll('~1', '/').replaceAll('~0', '~');
      value =
        typeof value === 'object' && value !== null ? (value as Readonly<Record<string, JsonValue>>)[key] : undefined;
    }
  }
  if (typeof value !== 'string') return undefined;
  return locator && 'lines' in locator
    ? value.split('\n').slice(locator.lines.start - 1, locator.lines.end).join('\n')
    : value;
}

function inputLabel(slot: string, declared: InputDeclaration | undefined): string {
  if (declared?.kind === 'file' && declared.filename) return declared.filename;
  if (declared?.kind === 'artifact') return declared.path ?? declared.artifact.name;
  return readable(slot);
}

function inputIcon(declared: InputDeclaration | undefined): LucideIcon {
  if (declared?.kind === 'trace') return Activity;
  return declared?.kind === 'file' || declared?.kind === 'artifact' ? FileText : MessageSquare;
}

function CitationItem({
  reader,
  citation,
  evidence,
}: {
  readonly reader: ReaderScope;
  readonly citation: Citation;
  readonly evidence: Evidence;
}) {
  const [open, setOpen] = useState(false);
  const { slot, locator, quote } = citation;
  const Icon = inputIcon(evidence[slot]);
  const Chevron = open ? ChevronUp : ChevronDown;
  return (
    <li className="border-[var(--border-soft)] py-[13px] [&+&]:border-t">
      <button
        type="button"
        aria-expanded={open}
        onClick={() => setOpen(!open)}
        className={cn(
          'flex w-full cursor-pointer items-center gap-[7px] rounded-sm text-left text-[13px] font-medium text-[var(--declare)] hover:underline',
          FOCUS,
        )}
      >
        <Icon size={15} aria-hidden="true" className="shrink-0" />
        <span className="truncate">{inputLabel(slot, evidence[slot])}</span>
        <span className="ml-1 min-w-0 flex-1 truncate font-normal text-[var(--muted)]">{locatorText(locator)}</span>
        <Chevron size={15} aria-hidden="true" className="shrink-0" />
      </button>
      {quote && (
        <p className={cn(PROSE, 'mt-1.5 pl-[22px]')}>
          <Mark>{quote}</Mark>
        </p>
      )}
      {open && (
        <div className="mt-2 ml-[22px]">
          <p className="m-0 mb-2 font-mono text-[12px] text-[var(--muted)] [overflow-wrap:anywhere]">
            {slot} · {locatorText(locator)}
          </p>
          <InputValue reader={reader} slot={slot} quotes={quote ? [quote] : []} />
        </div>
      )}
    </li>
  );
}

/* ── Reading pane details ──────────────────────────────────────────────── */

function provenanceText(provenance: CallProvenance | null | undefined): readonly string[] {
  switch (provenance?.kind) {
    case 'agent':
      return [
        provenance.agent ? `${provenance.agent.name} v${provenance.agent.version}` : 'Inline Agent',
        ...(provenance.route.kind === 'wyrd_gateway' ? [`via ${provenance.route.deployment}`] : []),
      ];
    case 'code':
      return [`${fmtCode(String(provenance.runtime))} code`];
    case 'extract':
      return [`Extractor ${provenance.version}`];
    case 'drift':
      return ['Drift check'];
    default:
      return [];
  }
}

/** The model an inline Agent check names. A referenced Agent keeps its model on its own Card. */
function checkModel(check: Check | undefined): readonly string[] {
  if (check?.kind !== 'agent') return [];
  const { agent } = check;
  if (typeof agent !== 'object' || !('prompt' in agent)) return [];
  const { prompt } = agent;
  return typeof prompt === 'object' && 'model' in prompt ? [prompt.model] : [];
}

const WHY: Readonly<Record<RequirementOutcome, string>> = {
  failed: 'Why it failed',
  passed: 'Why it passed',
  inconclusive: 'Why it was inconclusive',
  not_applicable: 'Why it did not apply',
};

function ToolCalls({ calls }: { readonly calls: readonly ToolCallRecord[] | undefined }) {
  if (!calls?.length) return null;
  return (
    <Block title="Tool calls" count={String(calls.length)} rule>
      <ul className="m-0 list-none p-0 text-[13px]">
        {calls.map((call, index) => (
          <li key={index} className="flex flex-wrap items-baseline gap-x-2 py-1">
            <code className="font-mono">{typeof call.tool === 'string' ? call.tool : call.tool.tool}</code>
            {call.error && <span className="text-[var(--danger-text)]">{call.error}</span>}
          </li>
        ))}
      </ul>
    </Block>
  );
}

function RequirementDetail({
  reader,
  row,
  evidence,
  onDrift,
  stepper,
}: {
  readonly reader: ReaderScope;
  readonly row: RequirementRow;
  readonly evidence: Evidence;
  readonly onDrift?: () => void;
  readonly stepper: ReactNode;
}) {
  const { recorded, details, outcome } = row;
  const citations = recorded?.citations ?? [];
  const rejected = recorded?.rejected_citations ?? [];
  const actual = recorded?.actual;

  // Citations into one passage share its excerpt, each highlighting its own words.
  const excerpts = new Map<string, { readonly slot: string; readonly text: string; readonly quotes: string[] }>();
  for (const citation of citations) {
    const text = citedText(citation, evidence);
    if (text === undefined) continue;
    const key = `${citation.slot}\n${text}`;
    const excerpt = excerpts.get(key) ?? { slot: citation.slot, text, quotes: [] };
    if (citation.quote) excerpt.quotes.push(citation.quote);
    excerpts.set(key, excerpt);
  }
  const passages = [...excerpts.values()];
  const showActual = actual !== undefined && !passages.some(({ text }) => text === actual);

  return (
    <div data-selected-requirement={row.id}>
      <ReaderTitle title={requirementLabel(row)} outcome={<Outcome value={outcome ?? 'pending'} />} stepper={stepper} />
      <Byline>
        {[row.id, ...(row.step ? [row.step] : []), ...provenanceText(details?.provenance), ...checkModel(row.check)]}
      </Byline>
      {recorded && outcome && (
        <Block title={WHY[outcome]} rule>
          <p className={PROSE}>{recorded.reason || 'No reason was recorded.'}</p>
        </Block>
      )}
      <Block title="Requirement" rule={!recorded}>
        <p className={PROSE}>{row.statement || 'No statement was declared.'}</p>
      </Block>
      {!recorded && <p className={cn(PENDING, 'mt-3')}>No judgment recorded.</p>}
      {(passages.length > 0 || showActual) && (
        <div className="mt-[18px] grid gap-2.5 border-l-[3px] border-[var(--series-3)] bg-[var(--surface-2)] px-4 py-3">
          {passages.map(({ slot, text, quotes }) => (
            <div key={`${slot}:${text}`} className="min-w-0">
              <h4 className="m-0 mb-0.5 flex items-center gap-[7px] text-[13px] font-medium text-[var(--text)]">
                <MessageSquare size={15} aria-hidden="true" />
                {readable(slot)}
              </h4>
              <Value value={text} quotes={quotes} />
            </div>
          ))}
          {showActual && (
            <div className="min-w-0">
              <h4 className="m-0 mb-0.5 text-[13px] font-medium text-[var(--text)]">Judged value</h4>
              <Value value={actual} />
            </div>
          )}
        </div>
      )}
      {citations.length > 0 && (
        <Block title="Evidence" count={`${citations.length} ${citations.length === 1 ? 'citation' : 'citations'}`} rule>
          <ul className="m-0 list-none p-0">
            {citations.map((citation, index) => (
              <CitationItem key={index} reader={reader} citation={citation} evidence={evidence} />
            ))}
          </ul>
        </Block>
      )}
      {rejected.length > 0 && (
        <Block title="Rejected citations" count={String(rejected.length)} rule>
          <ul className="m-0 list-none p-0 text-[13px]">
            {rejected.map(({ citation, reason }, index) => (
              <li key={index} className="py-1">
                <code className="font-mono">{citation.slot}</code>{' '}
                <span className="text-[var(--muted)]">
                  {locatorText(citation.locator)} · {reason}
                </span>
              </li>
            ))}
          </ul>
        </Block>
      )}
      {recorded?.data && Object.keys(recorded.data).length > 0 && (
        <Block title="Returned data" rule>
          <Value value={recorded.data} />
        </Block>
      )}
      <ToolCalls calls={details?.tool_calls} />
      {onDrift && (
        <Button type="button" onClick={onDrift} className="mt-5">
          Inspect drift history
        </Button>
      )}
    </div>
  );
}

function StepDetail({
  id,
  step,
  loading,
  rows,
  onSelectRequirement,
  onHistory,
  stepper,
}: {
  readonly id: string;
  readonly step: StepRow | undefined;
  readonly loading: boolean;
  readonly rows: readonly RequirementRow[];
  readonly onSelectRequirement: (index: number) => void;
  readonly onHistory?: () => void;
  readonly stepper: ReactNode;
}) {
  const { recorded, declared } = step ?? {};
  const needs = extractDependsOn(declared?.depends_on);
  const judged = rows.flatMap((row, index) => (row.step === id ? [{ row, index }] : []));
  const facts = [
    ...(recorded
      ? [
          { label: 'Duration', value: fmtDuration(recorded.duration_ms) },
          { label: 'Attempts', value: recorded.attempts },
        ]
      : []),
    ...(needs.steps.length > 0
      ? [{ label: 'Runs after', value: `${needs.anySucceeded ? 'any of ' : ''}${needs.steps.join(', ')}` }]
      : []),
  ];
  return (
    <div data-selected-step={id}>
      <ReaderTitle title={id} outcome={recorded && <Outcome value={recorded.status} />} stepper={stepper} />
      <Byline>{[declared ? actionLabel(declared).kind : 'step', ...provenanceText(recorded?.provenance)]}</Byline>
      <div className="mt-4 border-t border-[var(--border)] pt-4">
        {facts.length > 0 && <KeyValueList items={facts} />}
        {!recorded && (
          <p className={cn(PENDING, facts.length > 0 && 'mt-3')}>
            {loading ? 'Loading step details…' : 'No finished record of this step is available.'}
          </p>
        )}
      </div>
      {recorded?.reason && (
        <Block title={recorded.status === 'skipped' ? 'Why it was skipped' : 'Why it failed'}>
          <p className={PROSE}>{recorded.reason}</p>
        </Block>
      )}
      {recorded && (
        <Block title="Output" rule>
          {recorded.output === undefined ? (
            <p className={PENDING}>No output was captured.</p>
          ) : (
            <Value value={recorded.output} />
          )}
        </Block>
      )}
      <ToolCalls calls={recorded?.tool_calls} />
      {judged.length > 0 && (
        <Block title="Requirements judged here" rule>
          <RequirementLinks items={judged} onSelect={onSelectRequirement} />
        </Block>
      )}
      {onHistory && (
        <Button type="button" onClick={onHistory} className="mt-5">
          Invocation history
        </Button>
      )}
    </div>
  );
}

function RequirementLinks({
  items,
  onSelect,
}: {
  readonly items: readonly { readonly row: RequirementRow; readonly index: number }[];
  readonly onSelect: (index: number) => void;
}) {
  return (
    <ul className="m-0 list-none p-0">
      {items.map(({ row, index }) => (
        <li key={index} className="border-b border-[var(--border-soft)] py-2.5 last:border-b-0">
          <span className="flex items-center justify-between gap-3">
            <button type="button" onClick={() => onSelect(index)} className={cn(LINK, 'min-w-0 truncate')}>
              {requirementLabel(row)}
            </button>
            <Outcome value={row.outcome ?? 'pending'} />
          </span>
          <p className={cn(PROSE, 'mt-1 text-[13px] text-[var(--muted)]')}>{row.recorded?.reason || row.statement}</p>
        </li>
      ))}
    </ul>
  );
}

function InputDetail({
  reader,
  slot,
  declared,
  tracePath,
  stepper,
}: {
  readonly reader: ReaderScope;
  readonly slot: string;
  readonly declared: InputDeclaration | undefined;
  readonly tracePath: (traceId: string) => string;
  readonly stepper: ReactNode;
}) {
  return (
    <div data-selected-input={slot}>
      <ReaderTitle title={inputLabel(slot, declared)} stepper={stepper} />
      <Byline>
        {[
          slot,
          ...(declared ? [declared.kind] : []),
          ...(declared?.kind === 'file' ? [String(declared.format), fmtBytes(declared.size_bytes)] : []),
          ...(declared?.kind === 'artifact' ? [`${declared.artifact.name} v${declared.artifact.version}`] : []),
        ]}
      </Byline>
      {declared?.kind === 'trace' && (
        <Link to={tracePath(declared.trace_id) as never} className={cn(CONTROL, 'mt-4')}>
          <Activity size={16} aria-hidden="true" />
          Open trace
          <ArrowUpRight size={14} aria-hidden="true" />
        </Link>
      )}
      <Block title="Accepted input" rule>
        <InputValue reader={reader} slot={slot} />
      </Block>
    </div>
  );
}

/** What a settled execution concluded, with every identity it was recorded under. */
function ResultReport({
  exec,
  rows,
  onSelect,
}: {
  readonly exec: VerificationExecutionState;
  readonly rows: readonly RequirementRow[];
  readonly onSelect: (index: number) => void;
}) {
  const judged = exec.result && rows.length > 0;
  return (
    <div>
      <ReaderTitle title={judged ? verdictSummary(rows) : fmtCode(exec.status)} />
      {exec.error && <Notice tone="danger" title={exec.error.message} code={exec.error.code} className="mt-4" />}
      {judged && (
        <Block title="Requirements" rule>
          <RequirementLinks items={rows.map((row, index) => ({ row, index }))} onSelect={onSelect} />
        </Block>
      )}
      <Block title="Record" rule>
        <KeyValueList
          items={[
            { label: 'Execution ID', value: exec.execution_id, mono: true },
            { label: 'Result ID', value: exec.result_id ?? '—', mono: true },
            { label: 'Verifier UID', value: exec.verifier_card_uid ?? '—', mono: true },
            { label: 'Owner UID', value: exec.owner_card_uid ?? '—', mono: true },
            { label: 'Group ID', value: exec.group_id ?? '—', mono: true },
          ]}
        />
      </Block>
    </div>
  );
}

function FindingDetail({
  id,
  known,
  details,
  finding,
  feedback,
  onNextPage,
  stepper,
}: {
  readonly id: string;
  readonly known: boolean;
  readonly details: Pick<UseQueryResult<unknown, Error>, 'isPending' | 'error'>;
  readonly finding: Finding | undefined;
  readonly feedback: UseQueryResult<FindingFeedbackPage, Error>;
  readonly onNextPage: (cursor: string) => void;
  readonly stepper: ReactNode;
}) {
  if (details.error) return <ProblemNotice problem={shownProblem(details.error)} />;
  if (details.isPending) return <p className={PENDING}>Loading pinned report details…</p>;
  if (!known) {
    return (
      <Notice
        tone="warn"
        title="Finding not found in selected report"
        detail={`Finding "${id}" does not belong to the server-selected report.`}
      />
    );
  }
  const nextCursor = feedback.data?.next_cursor;
  return (
    <div data-selected-finding={id}>
      <ReaderTitle title={finding?.title ?? id} stepper={stepper} />
      <Byline>{[id, ...(finding ? [String(finding.severity)] : [])]}</Byline>
      {finding?.explanation && (
        <Block title="Explanation" rule>
          <p className={PROSE}>{finding.explanation}</p>
        </Block>
      )}
      <Block title="Feedback" rule>
        {feedback.isError ? (
          <ProblemNotice problem={shownProblem(feedback.error)} />
        ) : feedback.isPending ? (
          <p className={PENDING}>Loading finding feedback…</p>
        ) : (
          <div data-feedback-panel="ready" className="grid gap-2">
            <KeyValueList
              items={[
                { label: 'Your assessment', value: feedback.data.mine?.assessment ?? 'none' },
                { label: 'Other assessments', value: feedback.data.others.length },
              ]}
            />
            {nextCursor && (
              <div>
                <Button type="button" size="xs" onClick={() => onNextPage(nextCursor)}>
                  Next feedback page
                </Button>
              </div>
            )}
          </div>
        )}
      </Block>
    </div>
  );
}

/* ── Pipeline ──────────────────────────────────────────────────────────── */

const STEP_GRID = 'grid grid-cols-[42%_minmax(0,1fr)_56px] gap-3 max-[1350px]:gap-2';

/**
 * Recorded step durations on one shared scale. The record holds how long each
 * step took, never when it started, so every bar starts at zero.
 */
function StepTimeline({
  steps,
  loading,
  selectedId,
  onSelect,
}: {
  readonly steps: readonly StepRow[];
  readonly loading: boolean;
  readonly selectedId: string | undefined;
  readonly onSelect: (id: string) => void;
}) {
  const recorded = steps.flatMap((step) => (step.recorded ? [step.recorded] : []));
  const longest = Math.max(0, ...recorded.map((step) => step.duration_ms));
  const count = (status: StepStatus) => recorded.filter((step) => step.status === status).length;
  return (
    <section aria-label="Steps">
      <Strip title="Steps">
        {loading ? (
          <span>Loading…</span>
        ) : recorded.length === 0 ? (
          <span>{steps.length > 0 ? `${steps.length} declared` : '0'}</span>
        ) : (
          <span className="inline-flex items-center gap-3">
            {count('failed') > 0 && <Outcome value="failed" label={`${count('failed')} failed`} />}
            {count('skipped') > 0 && <span>{count('skipped')} skipped</span>}
            {count('succeeded') > 0 && (
              <span className="inline-flex items-center gap-1.5 font-medium text-[var(--ok-text)]">
                <Tick size={14} aria-hidden="true" />
                {count('succeeded')} succeeded
              </span>
            )}
          </span>
        )}
      </Strip>
      {steps.length === 0 && !loading && <p className={EMPTY_ROW}>No steps recorded</p>}
      {longest > 0 && (
        <div
          className={cn(
            STEP_GRID,
            'h-7 items-center border-b border-[var(--border-soft)] text-[12px] text-[var(--muted)] tabular-nums',
            PAD_X,
          )}
        >
          <span>Duration</span>
          <span className="flex justify-between">
            <span>0</span>
            <span>{fmtDuration(Math.round(longest / 2))}</span>
            <span>{fmtDuration(longest)}</span>
          </span>
        </div>
      )}
      {steps.map(({ id, recorded: step }) => {
        const active = selectedId === id;
        const { Icon, ink } = OUTCOMES[step?.status ?? ''] ?? NO_OUTCOME;
        return (
          <button
            key={id}
            type="button"
            data-step-id={id}
            aria-current={active ? 'true' : undefined}
            onClick={() => onSelect(id)}
            className={cn(ROW, STEP_GRID, active && ROW_SELECTED)}
          >
            <span className="flex min-w-0 items-center gap-1.5">
              <Icon size={15} aria-hidden="true" className={cn('shrink-0', ink)} />
              <span className="truncate">{id}</span>
              <span className="sr-only">{step ? fmtCode(step.status) : 'No finished record'}</span>
            </span>
            <span
              aria-hidden="true"
              className={cn(
                'relative h-full',
                longest > 0 &&
                  'border-x border-[var(--border)] after:absolute after:inset-y-0 after:left-1/2 after:w-px after:bg-[var(--border)]',
              )}
            >
              {step && step.duration_ms > 0 && (
                <span
                  className={cn(
                    'absolute top-[calc(50%-4px)] left-0 z-[1] h-2 min-w-0.5 rounded-[2px]',
                    step.status === 'failed' ? 'bg-[var(--failure)]' : 'bg-[var(--series-3)]',
                  )}
                  style={{ width: `${(step.duration_ms / longest) * 100}%` }}
                />
              )}
            </span>
            <span className="text-right text-[13px] font-normal text-[var(--text)] tabular-nums">
              {step ? fmtDuration(step.duration_ms) : '—'}
            </span>
          </button>
        );
      })}
    </section>
  );
}

/** Keeps borders and arrowheads inside the drawing. */
const GRAPH_INSET = 4;
/** The smallest legible scale; a wider graph scrolls sideways instead of shrinking further. */
const GRAPH_MIN_ZOOM = 0.55;
/** Pane width left free beside a shrunk graph, so its last node clears the divider. */
const GRAPH_GUTTER = 24;

/**
 * The declared Verifier graph with whatever has been recorded so far drawn on
 * its nodes. It shrinks to fit its pane, so no node is cut at the divider.
 */
function VerifierGraph({
  unavailable,
  loading,
  laidGraph,
  rows,
  steps,
  selected,
  onSelect,
}: {
  readonly unavailable: boolean;
  readonly loading: boolean;
  readonly laidGraph: { readonly graph: DefinitionGraph; readonly laid: LaidDefinition } | null;
  readonly rows: readonly RequirementRow[];
  readonly steps: readonly StepRow[];
  readonly selected: Selected | null;
  readonly onSelect: (next: Selected) => void;
}) {
  const arrow = useId();
  const [room, setRoom] = useState<number>();
  const measure = useCallback((pane: HTMLDivElement | null) => {
    if (!pane) return undefined;
    const observer = new ResizeObserver(() => setRoom(pane.clientWidth));
    observer.observe(pane);
    return () => observer.disconnect();
  }, []);
  if (unavailable) {
    return (
      <Notice
        tone="info"
        title="Verifier definition unavailable — showing recorded execution evidence"
        detail="The Verifier Card may have been removed or is not readable under your current grant."
      />
    );
  }
  if (loading) return <p className={PENDING}>Loading exact Verifier definition…</p>;
  if (!laidGraph) return <p className={PENDING}>No multi-step graph declared on this Verifier.</p>;

  const { graph, laid } = laidGraph;
  const width = laid.width + GRAPH_INSET * 2;
  const height = laid.height + GRAPH_INSET * 2;
  const zoom = room === undefined ? 1 : Math.max(GRAPH_MIN_ZOOM, Math.min(1, (room - GRAPH_GUTTER) / width));
  const selectedRequirement = selected?.kind === 'requirement' ? rows[selected.index]?.id : undefined;
  const outcomeOf = (id: string) => rows[requirementIndex(rows, id)]?.outcome;
  const selectRequirement = (id: string) => {
    const index = requirementIndex(rows, id);
    if (index >= 0) onSelect({ kind: 'requirement', index });
  };

  return (
    <div ref={measure} data-fit-graph="" className="wyrd-graph-canvas overflow-x-auto">
      <div className="relative mx-auto" style={{ width, height, zoom }}>
        <svg
          role="img"
          aria-label="Authored Verifier definition graph"
          width={width}
          height={height}
          className="pointer-events-none absolute inset-0"
        >
          <defs>
            <marker
              id={arrow}
              viewBox="0 0 8 8"
              refX="8"
              refY="4"
              markerWidth="8"
              markerHeight="8"
              markerUnits="userSpaceOnUse"
              orient="auto"
            >
              <path d="M0 0 L8 4 L0 8 Z" className="fill-[var(--muted)]" />
            </marker>
          </defs>
          {laid.frames.map((frame) => (
            <g key={frame.text}>
              <rect
                x={frame.x + GRAPH_INSET}
                y={frame.y + GRAPH_INSET}
                width={frame.width}
                height={frame.height}
                rx="8"
                className="fill-none stroke-[var(--border)]"
              />
              <text
                x={frame.x + GRAPH_INSET + 12}
                y={frame.y + GRAPH_INSET + FRAME_HEAD / 2 + 4}
                className="fill-[var(--muted)] font-sans text-[12px] font-medium"
              >
                {frame.text}
              </text>
            </g>
          ))}
          {laid.edges.map((edge) => (
            <g key={edge.id} data-edge-id={edge.id} data-edge-label={edge.label ?? ''}>
              <polyline
                points={edge.points.map(([x, y]) => `${x + GRAPH_INSET},${y + GRAPH_INSET}`).join(' ')}
                markerEnd={`url(#${arrow})`}
                fill="none"
                strokeWidth="1"
                className="stroke-[var(--muted)]"
              />
              {edge.label && edge.labelAt && (
                <text
                  x={edge.labelAt.x + GRAPH_INSET}
                  y={edge.labelAt.y + GRAPH_INSET}
                  className="fill-[var(--muted)] font-sans text-[12px]"
                >
                  {edge.label}
                </text>
              )}
            </g>
          ))}
        </svg>
        {laid.nodes.map((node) => {
          const id = node.key.slice(node.key.indexOf(':') + 1);
          const step = node.type === 'step' ? graph.steps.find((each) => each.key === node.key) : undefined;
          const active =
            (node.type === 'req' && selectedRequirement === id) ||
            (node.type === 'step' && selected?.kind === 'step' && selected.id === id) ||
            (node.type === 'input' && selected?.kind === 'input' && selected.slot === id);
          const outcome =
            node.type === 'req'
              ? outcomeOf(id)
              : node.type === 'step'
                ? steps.find((each) => each.id === id)?.recorded?.status
                : undefined;
          return (
            <div
              key={node.key}
              data-graph-node={node.key}
              style={{
                left: node.x + GRAPH_INSET,
                top: node.y + GRAPH_INSET,
                width: node.width,
                height: node.height,
                paddingBottom: step?.requirements.length ? REQ_PAD : undefined,
              }}
              className={cn(
                'absolute flex flex-col overflow-hidden rounded-md border text-left text-[var(--text)]',
                active
                  ? 'border-[var(--declare)] bg-[var(--declare-soft)] shadow-[0_0_0_1px_var(--declare)]'
                  : 'border-[var(--border)] bg-[var(--surface-2)]',
              )}
            >
              <button
                type="button"
                title={id}
                aria-current={active ? 'true' : undefined}
                onClick={() => {
                  if (node.type === 'req') selectRequirement(id);
                  else onSelect(node.type === 'step' ? { kind: 'step', id } : { kind: 'input', slot: id });
                }}
                className={cn(
                  'flex min-h-0 w-full flex-1 cursor-pointer flex-col justify-center px-2.5 text-left',
                  !active && 'hover:bg-[var(--surface-hover)]',
                  FOCUS,
                  'focus-visible:-outline-offset-2',
                )}
              >
                <span className="flex w-full items-center justify-between gap-2">
                  <span className="truncate font-mono text-[13px] font-medium">{id}</span>
                  {outcome && <Outcome value={outcome} className="text-[12px]" />}
                </span>
                <span className="w-full truncate text-[12px] text-[var(--muted)]">
                  {step ? [step.kind, ...step.chips].join(' · ') : node.type === 'req' ? 'requirement' : 'input'}
                </span>
              </button>
              {step?.requirements.map((each) => {
                const judged = outcomeOf(each.id);
                const current = selectedRequirement === each.id;
                return (
                  <button
                    key={each.id}
                    type="button"
                    data-step-requirement={each.id}
                    title={each.id}
                    aria-current={current ? 'true' : undefined}
                    onClick={() => selectRequirement(each.id)}
                    className={cn(
                      'flex h-7 w-full shrink-0 cursor-pointer items-center justify-between gap-2 border-t border-[var(--border)] px-2.5 text-left font-mono text-[12px] hover:bg-[var(--surface-hover)]',
                      FOCUS,
                      'focus-visible:-outline-offset-2',
                      current &&
                        'bg-[var(--declare-soft)] font-semibold text-[var(--declare)] shadow-[inset_3px_0_0_var(--declare)] hover:bg-[var(--declare-soft)]',
                    )}
                  >
                    <span className="truncate">{each.id}</span>
                    {judged && <Outcome value={judged} className="font-sans text-[12px]" />}
                  </button>
                );
              })}
            </div>
          );
        })}
      </div>
    </div>
  );
}
