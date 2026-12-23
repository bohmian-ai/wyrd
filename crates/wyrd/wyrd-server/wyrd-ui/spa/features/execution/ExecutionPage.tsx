/**
 * Progressive Execution Detail (`/t/$tenantKey/verify/executions/$executionId`).
 *
 * Keeps initial reads compact, renders the authored Verifier graph from the
 * exact Verifier Card definition with recorded fallback, preserves exact
 * producer coordinates and recorded group evidence, routes publications
 * through typed inspect/text/download endpoints, and coordinates Cancel and
 * Approval mutations through one bounded recovery state machine.
 */
import { useEffect, useMemo, useRef, useState } from 'react';
import { Link, useNavigate, useParams, useSearch } from '@tanstack/react-router';
import { useQuery, useQueryClient, type QueryClient } from '@tanstack/react-query';
import { ShareDialog } from '@spa/components/ShareDialog';
import {
  Badge,
  Button,
  EmptyState,
  Input,
  KeyValueList,
  Notice,
  PageHeader,
  ProblemNotice,
  Section,
  Tabs,
  cn,
} from '@spa/components/ui/core';
import type {
  ApprovalDecision,
  CodeReviewReport,
  DependsOn,
  ExecutionDetailTab,
  ExecutionPublicationLinkSelection,
  ExecutionShortLinkState,
  Finding,
  JsonValue,
  Producer,
  PublicationSelector,
  PublicationSummary,
  ReviewInspection,
  Step,
  StepResult,
  VerificationExecutionState,
  VerifierSpec,
} from '@spa/generated/contracts';
import { fmtShortId } from '@spa/lib/format';
import {
  narrowVerifierSpec,
  postCancelExecution,
  postDecideApproval,
  postExecutionPublicationDownload,
} from '@spa/lib/http';
import { SpaHttpError, localFailureDisplay, type ShownProblem } from '@spa/lib/problems';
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
  STATE_ROOM,
  layoutDefinition,
  type DefinitionEdge,
  type DefinitionGraph,
  type DefinitionInput,
  type DefinitionRequirement,
  type DefinitionStep,
} from '@spa/lib/verifier-layout';
import { useRecordRecent, useTenantSession } from '@spa/routes/tenant/TenantLayout';

export interface ExecutionRouteSearch {
  result_id?: string;
  tab?: string;
  requirement?: string;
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
  const report = parseCodeReviewReport(output);
  return {
    state: 'selected',
    source: review.source,
    report,
    findingIds: review.findings.map((f) => f.id),
  };
}

function parseCodeReviewReport(value: JsonValue | undefined): CodeReviewReport | undefined {
  if (!value || typeof value !== 'object' || Array.isArray(value)) return undefined;
  const obj = value as Record<string, unknown>;
  if (
    obj.format === 'code_review' &&
    obj.version === 1 &&
    typeof obj.summary === 'string' &&
    Array.isArray(obj.findings)
  ) {
    return value as unknown as CodeReviewReport;
  }
  return undefined;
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
      });
    }
  }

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
  const needsDetails =
    stateQuery.isSuccess &&
    executionId !== '' &&
    (tab === 'inputs' || Boolean(selection.finding) || reportRequested);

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

  const selectedInputSlot = tab === 'inputs' ? (selection.slot ?? '') : '';
  const inputSlotQuery = useQuery({
    ...executionInputSlotQueryOptions(tenant, viewer, executionId, selectedInputSlot),
    enabled: stateQuery.isSuccess && tab === 'inputs' && selectedInputSlot !== '',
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
    return { graph, laid: layoutDefinition(graph, STATE_ROOM) };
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
      setDownloadProblem(cause instanceof SpaHttpError ? cause.problem : localFailureDisplay('network'));
    } finally {
      setDownloadBusyKey(null);
    }
  }

  if (stateQuery.isError) {
    return (
      <>
        <PageHeader title="Execution unavailable" eyebrow={`execution · ${executionId}`} />
        <div className="p-6">
          <ProblemNotice
            problem={
              stateQuery.error instanceof SpaHttpError
                ? stateQuery.error.problem
                : localFailureDisplay('network')
            }
          />
        </div>
      </>
    );
  }

  if (stateQuery.isPending || !stateQuery.data) {
    return (
      <main className="grid min-h-[240px] place-items-center p-6">
        <p role="status" aria-busy="true" className="m-0 text-[13px] text-[var(--muted)]">
          Loading execution…
        </p>
      </main>
    );
  }

  const exec = stateQuery.data;
  const canCancel = !TERMINAL_STATUSES.has(exec.status);
  const pendingApprovals = (exec.approvals ?? []).filter((a) => a.status === 'pending');
  const verdict = exec.result?.outcome.verdict;
  const requirements = exec.result?.outcome.requirements ?? [];

  // Explicit URL selection always takes precedence over automatic failure highlight.
  const effectiveRequirementId =
    selection.requirement ??
    (exec.status === 'completed' && verdict === 'failed'
      ? (requirements.find((r) => r.outcome === 'failed')?.id ?? null)
      : null);
  const activeRequirement = requirements.find((r) => r.id === effectiveRequirementId) ?? null;

  const declaredInputSlots = verifierSpec ? Object.keys(verifierSpec.inputs ?? {}) : [];
  const evidenceInputSlots = Object.keys(detailsQuery.data?.outcome.evidence ?? {});
  const allInputSlots = [...new Set([...declaredInputSlots, ...evidenceInputSlots])];

  const activeReportFindings: readonly Finding[] = resolvedReport.report?.findings ?? [];
  const activeFindingDetail =
    selection.finding && selectedFindingExists
      ? (activeReportFindings.find((f) => f.id === selection.finding) ?? null)
      : null;

  return (
    <>
      <PageHeader
        eyebrow={`execution · ${executionId}`}
        title={
          <span className="inline-flex flex-wrap items-center gap-2">
            <span>{fmtShortId(exec.execution_id)}</span>
            <Badge
              tone={
                verdict === 'passed'
                  ? 'ok'
                  : verdict === 'failed' || exec.status === 'errored'
                    ? 'danger'
                    : exec.status === 'waiting'
                      ? 'warn'
                      : 'neutral'
              }
            >
              {verdict ?? exec.status}
            </Badge>
            {verifierCardQuery.data && (
              <span className="font-mono text-[12px] font-normal text-[var(--muted)]">
                {verifierCardQuery.data.card.metadata.name}@
                {String(verifierCardQuery.data.card.metadata.version)}
              </span>
            )}
          </span>
        }
        actions={
          <div className="flex flex-wrap items-center gap-2">
            <Link
              to={`${base}/verify` as never}
              className="text-[12.5px] font-medium text-[var(--declare)] no-underline hover:underline"
            >
              Back to Verify
            </Link>
            <ShareDialog
              tenantKey={tenant}
              buildTarget={() => ({
                route_kind: 'execution',
                ...selectionToShortLinkState(selection),
              })}
            />
            {canCancel && (
              <Button
                type="button"
                variant="danger"
                size="sm"
                disabled={isActionPending}
                onClick={handleCancel}
              >
                {recovery.state === 'submitting' && recovery.action.kind === 'cancel'
                  ? 'Submitting…'
                  : 'Cancel execution'}
              </Button>
            )}
          </div>
        }
      />

      <div className="grid gap-4 p-6">
        {invalidSelection && (
          <Notice tone="warn" title="Unavailable selection" detail={invalidSelection} />
        )}

        {recovery.state === 'confirmed' && (
          <Notice tone="ok" title={recovery.detail} />
        )}
        {recovery.state === 'superseded' && (
          <Notice tone="warn" title="Action superseded" detail={recovery.detail} />
        )}
        {recovery.state === 'reading' && (
          <Notice
            tone="info"
            title="Checking authoritative execution status…"
            detail="Reading exact execution state once without replaying the action."
          />
        )}
        {recovery.state === 'unknown' && (
          <div className="grid gap-2" data-recovery-state="unknown">
            <Notice tone="warn" title="Outcome unknown" detail={recovery.detail} />
            <div>
              <Button type="button" size="xs" onClick={handleCheckStatus}>
                Check status
              </Button>
            </div>
          </div>
        )}
        {mutProblem && <ProblemNotice problem={mutProblem} />}

        {/* Pending Approvals banner */}
        {pendingApprovals.length > 0 && (
          <Section title="Pending approvals">
            <div className="grid gap-3">
              {pendingApprovals.map((app) => (
                <div
                  key={app.approval_id}
                  className="grid gap-2 rounded-[2px] border border-[var(--warn)]/40 bg-[var(--warn-soft)] p-3"
                >
                  <div className="text-[13px] font-medium">
                    Step <code className="font-mono">{app.step_id}</code> requires approval ({app.message})
                  </div>
                  <div className="flex flex-wrap items-center gap-2">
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
                      size="xs"
                      disabled={isActionPending}
                      onClick={() => handleApproval(app.approval_id, 'approved')}
                    >
                      Approve
                    </Button>
                    <Button
                      type="button"
                      variant="danger"
                      size="xs"
                      disabled={isActionPending}
                      onClick={() => handleApproval(app.approval_id, 'rejected')}
                    >
                      Reject
                    </Button>
                  </div>
                </div>
              ))}
            </div>
          </Section>
        )}

        <Tabs
          aria-label="Execution sections"
          value={tab}
          onChange={(nextTab) => updateExecSearch({ tab: nextTab })}
          tabs={[
            { id: 'overview', label: 'Overview' },
            { id: 'invocations', label: 'Invocations' },
            { id: 'publications', label: 'Publications' },
            { id: 'inputs', label: 'Inputs' },
            ...(groupSlotNames.length > 0 ? [{ id: 'group' as const, label: 'Group members' }] : []),
            { id: 'drift', label: 'Drift history' },
            { id: 'review', label: 'Pull request' },
          ]}
        />

        {tab === 'overview' && (
          <div className="grid gap-4">
            <Section title="Summary">
              <KeyValueList
                layout="grid"
                items={[
                  { label: 'Execution ID', value: exec.execution_id, mono: true },
                  { label: 'Result ID', value: exec.result_id ?? '—', mono: true },
                  { label: 'Status', value: exec.status },
                  { label: 'Verdict', value: lifecycleStatusDisplay(exec) },
                  { label: 'Verifier UID', value: exec.verifier_card_uid ?? '—', mono: true },
                  { label: 'Owner UID', value: exec.owner_card_uid ?? '—', mono: true },
                  { label: 'Group ID', value: exec.group_id ?? '—', mono: true },
                ]}
              />
            </Section>

            {/* Authored-step layered Verifier definition graph with recorded fallback */}
            <Section title="Verifier graph">
              {verifierCardQuery.isError ? (
                <Notice
                  tone="info"
                  title="Verifier definition unavailable — showing recorded execution evidence"
                  detail="The Verifier Card may have been removed or is not readable under your current grant."
                />
              ) : verifierCardQuery.isPending && verifierUid ? (
                <p className="m-0 text-[12px] text-[var(--muted)]">Loading exact Verifier definition…</p>
              ) : laidGraph ? (
                <div className="overflow-x-auto">
                  <div
                    className="relative"
                    style={{ width: laidGraph.laid.width + 24, height: laidGraph.laid.height + 24 }}
                  >
                    <svg
                      role="img"
                      aria-label="Authored Verifier definition graph"
                      width={laidGraph.laid.width + 24}
                      height={laidGraph.laid.height + 24}
                      className="pointer-events-none absolute inset-0"
                    >
                      {laidGraph.laid.edges.map((edge) => (
                        <g key={edge.id} data-edge-id={edge.id} data-edge-label={edge.label ?? ''}>
                          <polyline
                            points={edge.points.map(([x, y]) => `${x + 12},${y + 12}`).join(' ')}
                            fill="none"
                            stroke="var(--border)"
                            strokeWidth="1.5"
                          />
                          {edge.label && edge.labelAt && (
                            <text
                              x={edge.labelAt.x + 12}
                              y={edge.labelAt.y + 12}
                              textAnchor={edge.labelAt.anchor}
                              className="fill-[var(--muted)] font-mono text-[10px]"
                            >
                              {edge.label}
                            </text>
                          )}
                        </g>
                      ))}
                    </svg>
                    {laidGraph.laid.nodes.map((node) => {
                      const label = node.key.split(':').slice(1).join(':');
                      const isSelected =
                        (node.type === 'req' && effectiveRequirementId === label) ||
                        (node.type === 'step' && selection.invocation?.step_id === label);
                      const reqMatch =
                        node.type === 'req' ? requirements.find((r) => r.id === label) : undefined;
                      const stepDef =
                        node.type === 'step'
                          ? laidGraph.graph.steps.find((s) => s.key === node.key)
                          : undefined;
                      return (
                        <div
                          key={node.key}
                          data-graph-node={node.key}
                          style={{
                            position: 'absolute',
                            left: node.x + 12,
                            top: node.y + 12,
                            width: node.width,
                            height: node.height,
                          }}
                          className={cn(
                            'flex flex-col justify-center rounded-[2px] border px-2.5 py-1 text-left text-[12px]',
                            isSelected
                              ? 'border-[var(--declare)] bg-[var(--declare-soft)]'
                              : 'border-[var(--border)] bg-[var(--surface)]',
                          )}
                        >
                          <button
                            type="button"
                            onClick={() => {
                              if (node.type === 'req') {
                                updateExecSearch({ requirement: label });
                              } else if (node.type === 'step') {
                                updateExecSearch({ invStep: label, invAttempt: '1', tab: 'invocations' });
                              } else if (node.type === 'input') {
                                updateExecSearch({ slot: label, tab: 'inputs' });
                              }
                            }}
                            className="flex cursor-pointer flex-col border-0 bg-transparent p-0 text-left hover:underline"
                          >
                            <span className="flex items-center justify-between gap-2 font-mono">
                              <span className="truncate font-semibold">{label}</span>
                              {reqMatch && (
                                <Badge
                                  tone={
                                    reqMatch.outcome === 'passed'
                                      ? 'ok'
                                      : reqMatch.outcome === 'failed'
                                        ? 'danger'
                                        : 'warn'
                                  }
                                >
                                  {reqMatch.outcome}
                                </Badge>
                              )}
                            </span>
                            <span className="truncate text-[11px] text-[var(--muted)]">
                              {stepDef ? `${stepDef.kind}${stepDef.chips.length ? ` · ${stepDef.chips.join(', ')}` : ''}` : node.type}
                            </span>
                          </button>
                          {stepDef && stepDef.requirements.length > 0 && (
                            <div className="mt-1 flex flex-wrap gap-1">
                              {stepDef.requirements.map((sr) => {
                                const srMatch = requirements.find((r) => r.id === sr.id && r.step === stepDef.id);
                                return (
                                  <button
                                    key={sr.id}
                                    type="button"
                                    data-step-requirement={sr.id}
                                    onClick={() => updateExecSearch({ requirement: sr.id })}
                                    className={cn(
                                      'cursor-pointer rounded-[2px] border px-1.5 py-0.5 font-mono text-[10.5px]',
                                      effectiveRequirementId === sr.id
                                        ? 'border-[var(--declare)] bg-[var(--declare-soft)]'
                                        : 'border-[var(--border-soft)] bg-[var(--bg)]',
                                    )}
                                  >
                                    {sr.id}
                                    {srMatch ? ` · ${srMatch.outcome}` : ''}
                                  </button>
                                );
                              })}
                            </div>
                          )}
                        </div>
                      );
                    })}
                  </div>
                </div>
              ) : (
                <p className="m-0 text-[12px] text-[var(--muted)]">
                  No multi-step graph declared on this Verifier.
                </p>
              )}
            </Section>

            {/* Server-selected code review report & finding feedback */}
            <Section
              title="Code review report"
              actions={
                !needsDetails ? (
                  <Button type="button" size="xs" onClick={() => setReportRequested(true)}>
                    Inspect report
                  </Button>
                ) : undefined
              }
            >
              {!needsDetails ? (
                <p className="m-0 text-[12.5px] text-[var(--muted)]">
                  Load pinned execution details to inspect the server-selected code review report and finding
                  feedback.
                </p>
              ) : detailsQuery.isError ? (
                <ProblemNotice
                  problem={
                    detailsQuery.error instanceof SpaHttpError
                      ? detailsQuery.error.problem
                      : localFailureDisplay('network')
                  }
                />
              ) : detailsQuery.isPending ? (
                <p className="m-0 text-[12.5px] text-[var(--muted)]">Loading pinned report details…</p>
              ) : resolvedReport.state !== 'selected' ? (
                <Notice
                  tone="info"
                  title={`Review report: ${resolvedReport.state}`}
                  detail={
                    resolvedReport.detail ??
                    'No server-selected code review report is available for this execution.'
                  }
                />
              ) : (
                <div className="grid gap-3" data-report-source-step={resolvedReport.source?.step ?? ''}>
                  <div className="text-[12px] text-[var(--muted)]">
                    Selected source:{' '}
                    <code className="font-mono">
                      {resolvedReport.source?.step}
                      {resolvedReport.source?.item !== null && resolvedReport.source?.item !== undefined
                        ? `[${resolvedReport.source.item}]`
                        : ''}
                    </code>
                    {resolvedReport.report ? ` · ${resolvedReport.report.summary}` : ''}
                  </div>
                  <div className="flex flex-wrap gap-1.5">
                    {resolvedReport.findingIds.map((fid) => {
                      const f = activeReportFindings.find((item) => item.id === fid);
                      return (
                        <Button
                          key={fid}
                          type="button"
                          size="xs"
                          data-finding-button={fid}
                          variant={selection.finding === fid ? 'primary' : 'default'}
                          onClick={() => updateExecSearch({ finding: fid, feedbackCursor: undefined })}
                        >
                          {f?.title ?? fid}
                        </Button>
                      );
                    })}
                  </div>
                  {selection.finding && !selectedFindingExists && (
                    <Notice
                      tone="warn"
                      title="Finding not found in selected report"
                      detail={`Finding "${selection.finding}" does not belong to the server-selected report.`}
                    />
                  )}
                  {selection.finding && selectedFindingExists && (
                    <div
                      data-selected-finding={selection.finding}
                      className="grid gap-2 rounded-[2px] border border-[var(--border-soft)] bg-[var(--surface)] p-3 text-[12.5px]"
                    >
                      <div className="font-semibold text-[var(--text)]">
                        {activeFindingDetail?.title ?? selection.finding}
                        {activeFindingDetail ? ` (${activeFindingDetail.severity})` : ''}
                      </div>
                      {activeFindingDetail?.explanation && (
                        <p className="m-0 text-[var(--muted)]">{activeFindingDetail.explanation}</p>
                      )}
                      {feedbackQuery.isError ? (
                        <ProblemNotice
                          problem={
                            feedbackQuery.error instanceof SpaHttpError
                              ? feedbackQuery.error.problem
                              : localFailureDisplay('network')
                          }
                        />
                      ) : feedbackQuery.isPending ? (
                        <p className="m-0 text-[12px] text-[var(--muted)]">Loading finding feedback…</p>
                      ) : (
                        <div className="grid gap-1 text-[12px]" data-feedback-panel="ready">
                          <div>
                            Your assessment:{' '}
                            <span className="font-mono">
                              {feedbackQuery.data.mine?.assessment ?? 'none'}
                            </span>
                          </div>
                          <div>Other assessments: {feedbackQuery.data.others.length}</div>
                          {feedbackQuery.data.next_cursor && (
                            <div>
                              <Button
                                type="button"
                                size="xs"
                                onClick={() =>
                                  updateExecSearch({
                                    feedbackCursor: feedbackQuery.data.next_cursor ?? undefined,
                                  })
                                }
                              >
                                Next feedback page
                              </Button>
                            </div>
                          )}
                        </div>
                      )}
                    </div>
                  )}
                </div>
              )}
            </Section>

            {requirements.length > 0 && (
              <Section title="Requirements" padded={false}>
                <table className="w-full border-collapse text-left text-[12.5px]">
                  <thead>
                    <tr className="border-b border-[var(--border-soft)] text-[11px] uppercase text-[var(--muted)]">
                      <th className="px-4 py-2 font-medium">Requirement</th>
                      <th className="px-4 py-2 font-medium">Outcome</th>
                      <th className="px-4 py-2 font-medium">Statement</th>
                    </tr>
                  </thead>
                  <tbody className="divide-y divide-[var(--border-soft)]">
                    {requirements.map((req, idx) => {
                      const active = effectiveRequirementId === req.id;
                      return (
                        <tr
                          key={`${req.id}-${idx}`}
                          data-requirement-id={req.id}
                          data-selected={active ? 'true' : 'false'}
                          onClick={() => updateExecSearch({ requirement: req.id })}
                          className={cn(
                            'cursor-pointer',
                            active ? 'bg-[var(--selected)]' : 'hover:bg-[var(--surface-hover)]',
                          )}
                        >
                          <td className="px-4 py-2 font-mono">{req.id}</td>
                          <td className="px-4 py-2">
                            <Badge
                              tone={
                                req.outcome === 'passed'
                                  ? 'ok'
                                  : req.outcome === 'failed'
                                    ? 'danger'
                                    : 'warn'
                              }
                            >
                              {req.outcome}
                            </Badge>
                          </td>
                          <td className="px-4 py-2 text-[var(--muted)]">
                            {req.statement || req.reason || '—'}
                          </td>
                        </tr>
                      );
                    })}
                  </tbody>
                </table>
                {activeRequirement && (
                  <div
                    data-selected-requirement={activeRequirement.id}
                    className="flex flex-wrap items-center justify-between gap-2 border-t border-[var(--border-soft)] bg-[var(--bg)] px-4 py-3 text-[12.5px]"
                  >
                    <div>
                      <span className="font-mono font-semibold">{activeRequirement.id}</span>
                      {' · '}
                      <span className="text-[var(--muted)]">
                        {activeRequirement.reason || activeRequirement.statement || 'Selected requirement'}
                      </span>
                    </div>
                    <Button
                      type="button"
                      size="xs"
                      onClick={() =>
                        updateExecSearch({ tab: 'drift', requirement: activeRequirement.id })
                      }
                    >
                      Inspect drift history
                    </Button>
                  </div>
                )}
              </Section>
            )}
          </div>
        )}

        {tab === 'invocations' && (
          <Section title="Invocations" padded={false}>
            {invocationsQuery.isError ? (
              <div className="p-4">
                <ProblemNotice
                  problem={
                    invocationsQuery.error instanceof SpaHttpError
                      ? invocationsQuery.error.problem
                      : localFailureDisplay('network')
                  }
                />
              </div>
            ) : invocationsQuery.isPending ? (
              <p className="m-0 p-4 text-[12.5px] text-[var(--muted)]">Loading invocations…</p>
            ) : invocationsQuery.data.items.length === 0 ? (
              <EmptyState title="No invocations" />
            ) : (
              <div>
                <table className="w-full border-collapse text-left text-[12.5px]">
                  <thead>
                    <tr className="border-b border-[var(--border-soft)] text-[11px] uppercase text-[var(--muted)]">
                      <th className="px-4 py-2 font-medium">Step</th>
                      <th className="px-4 py-2 font-medium">Item / Iter</th>
                      <th className="px-4 py-2 font-medium">Attempt</th>
                      <th className="px-4 py-2 font-medium">State</th>
                      <th className="px-4 py-2 font-medium">Detail</th>
                    </tr>
                  </thead>
                  <tbody className="divide-y divide-[var(--border-soft)]">
                    {invocationsQuery.data.items.map((inv, idx) => {
                      const invCoord = producerKey(inv.producer);
                      const active = producersEqual(selection.invocation, inv.producer);
                      return (
                        <tr
                          key={`${invCoord}-${idx}`}
                          data-invocation-step={inv.producer.step_id}
                          data-invocation-coord={invCoord}
                          data-selected={active ? 'true' : 'false'}
                          onClick={() =>
                            updateExecSearch({
                              invStep: inv.producer.step_id,
                              invAttempt: String(inv.producer.attempt),
                              invItem:
                                inv.producer.item_index !== null && inv.producer.item_index !== undefined
                                  ? String(inv.producer.item_index)
                                  : undefined,
                              invIter:
                                inv.producer.iteration_index !== null &&
                                inv.producer.iteration_index !== undefined
                                  ? String(inv.producer.iteration_index)
                                  : undefined,
                            })
                          }
                          className={cn(
                            'cursor-pointer',
                            active ? 'bg-[var(--selected)]' : 'hover:bg-[var(--surface-hover)]',
                          )}
                        >
                          <td className="px-4 py-2 font-mono">{inv.producer.step_id}</td>
                          <td className="px-4 py-2 font-mono text-[11.5px] text-[var(--muted)]">
                            {inv.producer.item_index ?? '—'} / {inv.producer.iteration_index ?? '—'}
                          </td>
                          <td className="px-4 py-2 font-mono">{inv.producer.attempt}</td>
                          <td className="px-4 py-2">{inv.state}</td>
                          <td className="px-4 py-2 text-[12px] text-[var(--muted)]">
                            {inv.state === 'action'
                              ? inv.status
                              : inv.state === 'requirement'
                                ? inv.outcome
                                : (inv.reason ?? 'started')}
                          </td>
                        </tr>
                      );
                    })}
                  </tbody>
                </table>
                <div className="flex items-center justify-end gap-2 border-t border-[var(--border-soft)] px-4 py-2">
                  <Button
                    type="button"
                    size="xs"
                    disabled={invHistory.length === 0 && !selection.invCursor}
                    onClick={() => {
                      const prev = invHistory[invHistory.length - 1];
                      setInvHistory((h) => h.slice(0, -1));
                      updateExecSearch({ invCursor: prev });
                    }}
                  >
                    Previous
                  </Button>
                  <Button
                    type="button"
                    size="xs"
                    disabled={!invocationsQuery.data.next_cursor}
                    onClick={() => {
                      if (!invocationsQuery.data.next_cursor) return;
                      setInvHistory((h) => [...h, selection.invCursor]);
                      updateExecSearch({ invCursor: invocationsQuery.data.next_cursor ?? undefined });
                    }}
                  >
                    Next
                  </Button>
                </div>
              </div>
            )}
          </Section>
        )}

        {tab === 'publications' && (
          <div className="grid gap-4 lg:grid-cols-2">
            <Section title="Publications" padded={false}>
              {publicationsQuery.isError ? (
                <div className="p-4">
                  <ProblemNotice
                    problem={
                      publicationsQuery.error instanceof SpaHttpError
                        ? publicationsQuery.error.problem
                        : localFailureDisplay('network')
                    }
                  />
                </div>
              ) : publicationsQuery.isPending ? (
                <p className="m-0 p-4 text-[12.5px] text-[var(--muted)]">Loading publications…</p>
              ) : publicationsQuery.data.items.length === 0 ? (
                <EmptyState title="No publications" />
              ) : (
                <div className="divide-y divide-[var(--border-soft)]">
                  {publicationsQuery.data.items.map((pub: PublicationSummary, idx: number) => {
                    const isSelected =
                      selection.publication !== undefined &&
                      selection.publication.name === pub.name &&
                      producersEqual(selection.publication.producer, pub.producer);
                    return (
                      <div
                        key={`${producerKey(pub.producer)}-${pub.name}-${idx}`}
                        data-publication-coord={`${producerKey(pub.producer)}:${pub.name}`}
                        data-selected={isSelected ? 'true' : 'false'}
                        className={cn(
                          'flex items-center justify-between gap-2 px-4 py-2.5 text-[12.5px]',
                          isSelected ? 'bg-[var(--selected)]' : undefined,
                        )}
                      >
                        <div>
                          <button
                            type="button"
                            onClick={() =>
                              updateExecSearch({
                                pubStep: pub.producer.step_id,
                                pubName: pub.name,
                                pubItem:
                                  pub.producer.item_index !== null && pub.producer.item_index !== undefined
                                    ? String(pub.producer.item_index)
                                    : undefined,
                                pubIter:
                                  pub.producer.iteration_index !== null &&
                                  pub.producer.iteration_index !== undefined
                                    ? String(pub.producer.iteration_index)
                                    : undefined,
                                pubAttempt: String(pub.producer.attempt),
                                pubPath: undefined,
                              })
                            }
                            className="cursor-pointer border-0 bg-transparent p-0 font-mono font-medium text-[var(--declare)] hover:underline"
                          >
                            {pub.producer.step_id}/{pub.name}
                          </button>
                          <div className="text-[11.5px] text-[var(--muted)]">
                            item {pub.producer.item_index ?? '—'} · iter {pub.producer.iteration_index ?? '—'} ·
                            attempt {pub.producer.attempt} · {pub.kind}
                          </div>
                        </div>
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
                    <div className="flex items-center justify-end gap-2 p-2">
                      <Button
                        type="button"
                        size="xs"
                        disabled={pubHistory.length === 0 && !selection.pubCursor}
                        onClick={() => {
                          const prev = pubHistory[pubHistory.length - 1];
                          setPubHistory((h) => h.slice(0, -1));
                          updateExecSearch({ pubCursor: prev });
                        }}
                      >
                        Previous
                      </Button>
                      <Button
                        type="button"
                        size="xs"
                        disabled={!publicationsQuery.data.next_cursor}
                        onClick={() => {
                          if (!publicationsQuery.data.next_cursor) return;
                          setPubHistory((h) => [...h, selection.pubCursor]);
                          updateExecSearch({ pubCursor: publicationsQuery.data.next_cursor ?? undefined });
                        }}
                      >
                        Next
                      </Button>
                    </div>
                  )}
                </div>
              )}
            </Section>

            <Section
              title={
                selection.publication ? `Preview · ${selection.publication.name}` : 'Preview'
              }
            >
              {downloadProblem && (
                <div className="mb-3">
                  <ProblemNotice problem={downloadProblem} />
                </div>
              )}
              {!selection.publication ? (
                <p className="m-0 text-[12.5px] text-[var(--muted)]">
                  Select a publication to inspect its JSON value, file text preview (up to 64 KiB), or
                  directory manifest.
                </p>
              ) : publicationQuery.isError ? (
                <ProblemNotice
                  problem={
                    publicationQuery.error instanceof SpaHttpError
                      ? publicationQuery.error.problem
                      : localFailureDisplay('network')
                  }
                />
              ) : publicationQuery.isPending ? (
                <p className="m-0 text-[12.5px] text-[var(--muted)]">Loading publication…</p>
              ) : publicationQuery.data.kind === 'json' ? (
                <pre
                  data-publication-kind="json"
                  className="m-0 max-h-[420px] overflow-auto rounded-[2px] border border-[var(--border-soft)] bg-[var(--bg)] p-3 font-mono text-[12px]"
                >
                  {JSON.stringify(publicationQuery.data.value, null, 2)}
                </pre>
              ) : publicationQuery.data.kind === 'directory' ? (
                <div className="grid gap-2" data-publication-kind="directory">
                  <div className="text-[12px] text-[var(--muted)]">
                    Directory manifest ({publicationQuery.data.manifest.files.length} files)
                  </div>
                  <ul className="m-0 grid list-none gap-1.5 p-0">
                    {publicationQuery.data.manifest.files.map((entry) => (
                      <li
                        key={entry.path}
                        data-directory-entry={entry.path}
                        className="flex items-center justify-between gap-2 rounded-[2px] border border-[var(--border-soft)] px-3 py-2 font-mono text-[12px]"
                      >
                        <span>
                          {entry.path}{' '}
                          <span className="text-[var(--muted)]">({entry.size_bytes} B)</span>
                        </span>
                        <Button
                          type="button"
                          size="xs"
                          disabled={downloadBusyKey !== null}
                          onClick={() => {
                            updateExecSearch({ pubPath: entry.path });
                            void handleDownload(
                              publicationQuery.data.producer,
                              publicationQuery.data.name,
                              entry.path,
                            );
                          }}
                        >
                          Download
                        </Button>
                      </li>
                    ))}
                  </ul>
                </div>
              ) : pubTextQuery.isError ? (
                <ProblemNotice
                  problem={
                    pubTextQuery.error instanceof SpaHttpError
                      ? pubTextQuery.error.problem
                      : localFailureDisplay('network')
                  }
                />
              ) : pubTextQuery.isPending ? (
                <p className="m-0 text-[12.5px] text-[var(--muted)]">Loading text preview…</p>
              ) : (
                <div className="grid gap-2" data-publication-kind="file">
                  <div className="flex items-center justify-between text-[12px] text-[var(--muted)]">
                    <span className="font-mono">
                      {pubTextQuery.data.path} ({pubTextQuery.data.size_bytes} B)
                    </span>
                    <Button
                      type="button"
                      size="xs"
                      disabled={downloadBusyKey !== null}
                      onClick={() =>
                        void handleDownload(
                          publicationQuery.data.producer,
                          publicationQuery.data.name,
                        )
                      }
                    >
                      Download file
                    </Button>
                  </div>
                  <pre className="m-0 max-h-[420px] overflow-auto rounded-[2px] border border-[var(--border-soft)] bg-[var(--bg)] p-3 font-mono text-[12px]">
                    {pubTextQuery.data.text}
                  </pre>
                </div>
              )}
            </Section>
          </div>
        )}

        {tab === 'inputs' && (
          <Section title="Accepted input slots">
            <div className="grid gap-3">
              <div className="flex flex-wrap items-center gap-2">
                <Input
                  aria-label="Input slot name"
                  placeholder="Enter slot name to inspect…"
                  value={selectedInputSlot}
                  onChange={(event) => updateExecSearch({ slot: event.currentTarget.value })}
                  className="max-w-[260px]"
                />
                {allInputSlots.map((slot) => (
                  <Button
                    key={slot}
                    type="button"
                    size="xs"
                    variant={selectedInputSlot === slot ? 'primary' : 'default'}
                    onClick={() => updateExecSearch({ slot })}
                  >
                    {slot}
                  </Button>
                ))}
              </div>
              {selectedInputSlot &&
                (inputSlotQuery.isError ? (
                  <ProblemNotice
                    problem={
                      inputSlotQuery.error instanceof SpaHttpError
                        ? inputSlotQuery.error.problem
                        : localFailureDisplay('network')
                    }
                  />
                ) : inputSlotQuery.isPending ? (
                  <p className="m-0 text-[12.5px] text-[var(--muted)]">Loading slot…</p>
                ) : (
                  <pre className="m-0 max-h-[360px] overflow-auto rounded-[2px] border border-[var(--border-soft)] bg-[var(--bg)] p-3 font-mono text-[12px]">
                    {JSON.stringify(inputSlotQuery.data.value, null, 2)}
                  </pre>
                ))}
            </div>
          </Section>
        )}

        {tab === 'group' && (
          <Section title="Pinned group members">
            <div className="grid gap-3">
              <div className="flex flex-wrap gap-2">
                {groupSlotNames.map((slot) => (
                  <Button
                    key={slot}
                    type="button"
                    size="xs"
                    variant={activeGroupSlot === slot ? 'primary' : 'default'}
                    onClick={() => updateExecSearch({ slot, groupOffset: undefined })}
                  >
                    {slot}
                  </Button>
                ))}
              </div>
              {activeGroupSlot && groupMembersQuery.isError && (
                <ProblemNotice
                  problem={
                    groupMembersQuery.error instanceof SpaHttpError
                      ? groupMembersQuery.error.problem
                      : localFailureDisplay('network')
                  }
                />
              )}
              {activeGroupSlot && groupMembersQuery.data && (
                <>
                  {groupMembersQuery.data.problem && (
                    <ProblemNotice problem={groupMembersQuery.data.problem} />
                  )}
                  <ul className="m-0 grid list-none gap-1.5 p-0 font-mono text-[12px]">
                    {groupMembersQuery.data.items.map((m) => (
                      <li
                        key={`${m.ordinal}:${m.execution_id}`}
                        data-member-ordinal={m.ordinal}
                        data-member-execution={m.execution_id}
                        data-member-result={m.result_id ?? ''}
                        className="flex items-center justify-between gap-2"
                      >
                        <span className="inline-flex items-center gap-2">
                          <span className="text-[var(--muted)]">#{m.ordinal}</span>
                          {m.result_id !== null ? (
                            <Link
                              to={
                                `${base}/verify/executions/${encodeURIComponent(m.execution_id)}?result_id=${encodeURIComponent(m.result_id)}` as never
                              }
                              className="text-[var(--declare)] no-underline hover:underline"
                            >
                              {m.execution_id}
                            </Link>
                          ) : (
                            <span data-recorded-absence="true" className="text-[var(--muted)]">
                              {m.execution_id}
                            </span>
                          )}
                        </span>
                        <span>
                          {m.result_id === null
                            ? 'No result recorded at cutoff'
                            : (m.verdict ?? m.status ?? 'Evidence unavailable')}
                        </span>
                      </li>
                    ))}
                  </ul>
                  <div className="flex items-center justify-between text-[12px]">
                    <span className="text-[var(--muted)]">
                      {groupMembersQuery.data.items.length === 0
                        ? `0 of ${groupMembersQuery.data.total}`
                        : `${groupOffset + 1}–${groupOffset + groupMembersQuery.data.items.length} of ${groupMembersQuery.data.total}`}
                    </span>
                    <div className="flex gap-2">
                      <Button
                        type="button"
                        size="xs"
                        disabled={groupOffset === 0}
                        onClick={() =>
                          updateExecSearch({
                            groupOffset:
                              groupOffset <= 50 ? undefined : String(Math.max(0, groupOffset - 50)),
                          })
                        }
                      >
                        Previous
                      </Button>
                      <Button
                        type="button"
                        size="xs"
                        disabled={groupOffset + 50 >= groupMembersQuery.data.total}
                        onClick={() => updateExecSearch({ groupOffset: String(groupOffset + 50) })}
                      >
                        Next
                      </Button>
                    </div>
                  </div>
                </>
              )}
            </div>
          </Section>
        )}

        {tab === 'drift' && (
          <Section title="Drift history">
            <div className="grid gap-3">
              <div className="flex flex-wrap gap-2">
                {requirements.map((r, idx) => (
                  <Button
                    key={`${r.id}-${idx}`}
                    type="button"
                    size="xs"
                    variant={activeDriftReq === r.id ? 'primary' : 'default'}
                    onClick={() => updateExecSearch({ requirement: r.id })}
                  >
                    {r.id}
                  </Button>
                ))}
              </div>
              {activeDriftReq &&
                (driftQuery.isError ? (
                  <ProblemNotice
                    problem={
                      driftQuery.error instanceof SpaHttpError
                        ? driftQuery.error.problem
                        : localFailureDisplay('network')
                    }
                  />
                ) : driftQuery.isPending ? (
                  <p className="m-0 text-[12.5px] text-[var(--muted)]">Loading drift history…</p>
                ) : driftQuery.data.history.length === 0 ? (
                  <EmptyState title="No drift history" />
                ) : (
                  <ul className="m-0 grid list-none gap-1.5 p-0 font-mono text-[12px]">
                    {driftQuery.data.history.map((pt) => (
                      <li key={pt.execution_id} className="flex flex-wrap justify-between gap-2">
                        <span>
                          {fmtShortId(pt.execution_id)} · {fmtTimestamp(pt.ended_at, timeZone)}
                        </span>
                        <span>{JSON.stringify(pt.scores)}</span>
                      </li>
                    ))}
                  </ul>
                ))}
            </div>
          </Section>
        )}

        {tab === 'review' && (
          <Section title="Pull request review association">
            {reviewQuery.isError ? (
              <ProblemNotice
                problem={
                  reviewQuery.error instanceof SpaHttpError
                    ? reviewQuery.error.problem
                    : localFailureDisplay('network')
                }
              />
            ) : reviewQuery.isPending ? (
              <p className="m-0 text-[12.5px] text-[var(--muted)]">Loading review association…</p>
            ) : (
              <KeyValueList
                layout="rows"
                items={[
                  { label: 'Repository', value: reviewQuery.data.repository },
                  { label: 'Generation', value: reviewQuery.data.generation, mono: true },
                  { label: 'PR Number', value: reviewQuery.data.pr_number ?? '—', mono: true },
                  { label: 'Head SHA', value: reviewQuery.data.head_sha ?? '—', mono: true },
                ]}
              />
            )}
          </Section>
        )}
      </div>
    </>
  );
}
