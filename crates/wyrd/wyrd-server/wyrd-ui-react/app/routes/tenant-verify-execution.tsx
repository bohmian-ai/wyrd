/**
 * One exact verification execution: breadcrumb, refresh and copy link, then
 * the shared inspector. The URL holds the selected node, invocation attempt,
 * output and details, so reload, a copied link and Back restore the same
 * selection; refresh rereads recorded state and keeps the graph where it is.
 */
import { useRef, useState } from 'react';
import { useLoaderData, useNavigate, useRevalidator } from 'react-router';
import type { LoaderFunctionArgs } from 'react-router';
import type { ActionIntent, ActionState } from 'wyrd-ai-ui/contract';
import { loadPanel, validateIntent, type ExecutionInput, type Problem, type VerificationExecutionProps } from 'wyrd-ai-ui/loaders';
import { nodeExecutor } from 'wyrd-ai-ui/node';
import { readExecution, writeExecution } from '$lib/verify-host';
import { ActionButton, EmptyState } from '~/components/verify/parts';
import { VerificationExecution } from '~/components/verify/VerificationExecution';
import { requireTenantSession } from '~/server/session';

export async function loader({ params, request }: LoaderFunctionArgs) {
  const tenantKey = params.tenantKey ?? 'dev';
  const executionId = params.executionId ?? '';
  const { session, url } = await requireTenantSession(tenantKey, request);
  const loaded = await loadPanel('VerificationExecution', readExecution(executionId, url.searchParams), {
    executor: nodeExecutor(session.client(), (path) => session.api('GET', path)),
    signal: request.signal,
  });
  return {
    tenantKey,
    executionId,
    problem: 'code' in loaded ? (loaded as Problem) : undefined,
    execution: 'code' in loaded ? undefined : (loaded as VerificationExecutionProps),
  };
}

export const meta = ({ params }: { params: { executionId?: string } }) => [{ title: `${params.executionId ?? ''} · Verify · Wyrd` }];

/** Host actions with no page in this app yet; the control reports it instead of navigating nowhere. */
const UNROUTED: Record<string, string> = {
  'card.open': 'Card pages are not available in this UI yet.',
  'pull_request.open': 'Pull request reviews are not available in this UI yet.',
};

export default function TenantVerifyExecution() {
  const data = useLoaderData<typeof loader>();
  const routerNavigate = useNavigate();
  const revalidator = useRevalidator();
  const base = `/t/${encodeURIComponent(data.tenantKey)}`;
  const here = `${base}/verify/executions/${encodeURIComponent(data.executionId)}`;
  const [actions, setActions] = useState<Record<string, ActionState>>({});
  const set = (name: string, state?: ActionState) =>
    setActions((all) => {
      const { [name]: _, ...rest } = all;
      return state ? { ...rest, [name]: state } : rest;
    });
  /** The newest loader data, read after a reread by handlers that began before it. */
  const latest = useRef(data);
  latest.current = data;
  const pending = useRef(new Set<string>());
  const navigations = useRef(0);

  /** Run one host action once: a second intent while it is pending is dropped. */
  async function once(name: string, run: () => Promise<ActionState>) {
    if (pending.current.has(name)) return;
    pending.current.add(name);
    set(name, { state: 'pending' });
    try {
      set(name, await run());
    } finally {
      pending.current.delete(name);
    }
  }

  /** Reread recorded state, then let React commit it so `latest` holds what was read. */
  async function reread() {
    await revalidator.revalidate();
    // ponytail: one macrotask for the commit; move the reported state into an effect if a decision ever reads stale data.
    await new Promise((resolve) => setTimeout(resolve));
  }

  /** Navigate as one pending action. Only the newest navigation clears the pending state. */
  async function navigate(name: string, href: string, scroll = false) {
    const mine = ++navigations.current;
    set(name, { state: 'pending' });
    await routerNavigate(href, { preventScrollReset: !scroll });
    if (mine === navigations.current) set(name);
  }

  /** Reread recorded state in place: same URL, same component, same viewport. */
  async function refresh() {
    set('refresh', { state: 'pending' });
    await revalidator.revalidate().catch(() => undefined);
    set('refresh');
  }

  async function copy() {
    try {
      await navigator.clipboard.writeText(window.location.href);
      set('copy', { state: 'success', message: 'Link copied' });
    } catch {
      set('copy', { state: 'error', problem: { code: 'WYRD_UI_CLIPBOARD_UNAVAILABLE', title: 'The browser refused clipboard access; copy the address instead.' } });
    }
  }

  const refusal = (response: Response | undefined, problem: Problem): ActionState => ({ state: response?.status === 401 || response?.status === 403 ? 'denied' : 'error', problem });
  const json = { 'content-type': 'application/json' };

  /** Cancel once: the control stays pending until the server answers, then recorded status is read back. */
  const cancel = () =>
    once('execution.cancel', async () => {
      const response = await fetch(`${here}/cancel`, { method: 'POST', headers: json }).catch(() => undefined);
      const body = (await response?.json().catch(() => null)) as { status?: unknown; code?: unknown } | null;
      await reread().catch(() => undefined);
      if (response?.ok && typeof body?.status === 'string') return { state: 'success', message: `Recorded status: ${body.status.replace('_', ' ')}` };
      if (body && typeof body.code === 'string') return refusal(response, body as unknown as Problem);
      return { state: 'error', problem: { code: 'WYRD_SPEC_500_INTERNAL', title: 'The cancel request did not reach the server.' } };
    });

  /**
   * Decide one exact occurrence once. The answer belongs to that occurrence
   * alone. After a lost or unavailable answer the status is read again and that
   * occurrence's recorded state decides what is reported; nothing is resent
   * until the reader asks.
   */
  function decide(input: { execution_id: string; approval_id: string; decision: string; reason?: string }) {
    const name = 'approval.decide';
    if (pending.current.has(name)) return;
    if (input.execution_id !== data.executionId) return set(name, { state: 'error', problem: { code: 'WYRD_SPEC_400_VALIDATION', title: 'The decision names another execution than this page shows.' } });
    return once(name, async () => {
      const response = await fetch(`${here}/approvals/${encodeURIComponent(input.approval_id)}`, {
        method: 'POST',
        headers: json,
        body: JSON.stringify({ decision: input.decision, ...(input.reason ? { reason: input.reason } : {}) }),
      }).catch(() => undefined);
      const body = (await response?.json().catch(() => null)) as { status?: unknown; actor_id?: unknown; decided_at?: unknown; code?: unknown } | null;
      // A failed reread leaves the last status shown; the occurrence below then reads as unknown, never as pending.
      const read = await reread().then(
        () => true,
        () => false,
      );
      const result = latest.current.execution?.result;
      const shown = read && result?.state === 'populated' ? result.data.status.approvals?.find((each) => each.approval_id === input.approval_id) : undefined;
      if (response?.ok && typeof body?.status === 'string')
        return { state: 'success', message: `Accepted by the server: ${body.status} ${input.approval_id} (decided by ${body.actor_id} at ${body.decided_at}). The same execution continues; no new work was started.` };
      if (response?.status === 409 && shown?.status === 'expired') return { state: 'error', problem: { code: body?.code as string, title: `Refreshed: ${input.approval_id} has expired. Nothing was applied.` } };
      if (response?.status === 409 && shown?.actor_id)
        return { state: 'error', problem: { code: body?.code as string, title: `Refreshed: ${shown.actor_id} already ${shown.status} ${input.approval_id}. Your ${input.decision === 'approved' ? 'approval' : 'rejection'} was not applied.` } };
      if (response && response.status < 500 && body && typeof body.code === 'string') return refusal(response, body as unknown as Problem);
      const code = typeof body?.code === 'string' ? body.code : 'WYRD_SPEC_500_INTERNAL';
      if (!shown) return { state: 'error', problem: { code, title: `Whether ${input.approval_id} was decided is unknown: its status could not be read. Refresh before deciding again.` } };
      if (shown.status === 'pending') return { state: 'error', problem: { code, title: `No decision is recorded for ${input.approval_id}; submit it again to retry.` } };
      return { state: 'success', message: `Refreshed: the answer was lost; the server records ${shown.status} ${input.approval_id}${shown.actor_id ? ` by ${shown.actor_id} at ${shown.decided_at}` : ''}.` };
    });
  }

  /**
   * Save the reader's own assessment of one finding once, then read the
   * feedback again: a stale revision's refusal is shown beside the form,
   * which keeps what the reader typed, over the newer assessment it read back.
   */
  function feedback(input: { execution_id: string }) {
    const name = 'finding.feedback';
    if (pending.current.has(name)) return;
    if (input.execution_id !== data.executionId) return set(name, { state: 'error', problem: { code: 'WYRD_SPEC_400_VALIDATION', title: 'The feedback names another execution than this page shows.' } });
    return once(name, async () => {
      const { execution_id: _, ...body } = input;
      const response = await fetch(`${here}/feedback`, { method: 'PUT', headers: json, body: JSON.stringify(body) }).catch(() => undefined);
      const answer = (await response?.json().catch(() => null)) as { revision?: unknown; code?: unknown; title?: unknown } | null;
      await reread().catch(() => undefined);
      if (response?.ok && typeof answer?.revision === 'number') return { state: 'success', message: `Feedback saved (revision ${answer.revision}). It is not sent to GitHub.` };
      if (response?.status === 409 && typeof answer?.code === 'string')
        return { state: 'error', problem: { ...(answer as unknown as Problem), title: 'Your feedback on this finding changed since you read it. The newer assessment is shown above; nothing was overwritten. Submit again to replace it.' } };
      if (answer && typeof answer.code === 'string') return refusal(response, answer as unknown as Problem);
      return { state: 'error', problem: { code: 'WYRD_SPEC_500_INTERNAL', title: 'The feedback did not reach the server. Nothing is recorded; submit it again.' } };
    });
  }

  function onaction(intent: ActionIntent) {
    const valid = validateIntent('VerificationExecution', intent);
    if ('code' in valid) return set(intent.name, { state: 'error', problem: valid });
    const shown = data.execution?.input;
    const input = valid.input as Record<string, unknown>;
    switch (valid.name) {
      case 'execution.select':
        return void navigate(valid.name, `${here}${writeExecution(input as Omit<ExecutionInput, 'executionId'>)}`);
      case 'execution.page':
        return void navigate(valid.name, `${here}${writeExecution({ ...shown, ...input })}`);
      case 'execution.open':
        return void navigate(valid.name, `${base}/verify/executions/${encodeURIComponent(input.execution_id as string)}`, true);
      case 'card.open':
      case 'pull_request.open':
        return set(valid.name, { state: 'unavailable', reason: UNROUTED[valid.name] as string });
      case 'record.open':
        return void navigate(valid.name, `${base}/observe?${new URLSearchParams({ trace: input.trace_id as string, ...(input.span_id ? { span: input.span_id as string } : {}) })}`, true);
      case 'execution.cancel':
        return void cancel();
      case 'approval.decide':
        return void decide(input as Parameters<typeof decide>[0]);
      case 'finding.feedback':
        return void feedback(input as Parameters<typeof feedback>[0]);
      case 'publication.download': {
        const producer = input.producer as NonNullable<ExecutionInput['producer']>;
        const query = new URLSearchParams({ step: input.step_id as string, name: input.name as string, attempt: String(producer.attempt) });
        if (producer.item_index != null) query.set('item', String(producer.item_index));
        if (producer.iteration_index != null) query.set('iteration', String(producer.iteration_index));
        if (typeof input.path === 'string') query.set('path', input.path);
        // An attachment response leaves this page in place.
        return void window.open(`${here}/download?${query}`, '_self');
      }
    }
  }

  return (
    <div className="wyrd-verify">
      <header className="bar">
        <span>Verify</span>
        <span>/</span>
        <span>Executions</span>
        <span>/</span>
        <span className="here">{data.executionId}</span>
        <span className="tools">
          <ActionButton variant="link" label="Refresh" state={actions.refresh} onClick={refresh} />
          <ActionButton variant="link" lead="⧉" label="Copy link" state={actions.copy} onClick={copy} />
        </span>
      </header>
      <div className="content">
        {data.problem ? <EmptyState state="error" problem={data.problem} /> : data.execution ? <VerificationExecution {...data.execution} actions={actions} onaction={onaction} /> : null}
      </div>
    </div>
  );
}
