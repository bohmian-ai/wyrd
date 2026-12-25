/**
 * Settings › Integrations › Notifications (`/t/$tenantKey/settings/integrations/notifications`),
 * matching `design/new_style/notifications`. The workspace destinations that
 * bindings notify, with the selected one's settings or its editor beside the
 * list. Opening the page reads one page of destinations and, in one more read,
 * the latest outcome of each; connections are read only when an editor needs
 * them. Selecting a destination reads what uses it. Delivery history and test sends are separate views. A test names the exact target it sends to,
 * saves nothing, and is sent only when its confirmation is pressed. Testing and
 * creating need no read grant, so a refused list still offers both by ID.
 */
import { useState, type FormEvent, type ReactNode } from 'react';
import { Link, useNavigate, useSearch } from '@tanstack/react-router';
import { useInfiniteQuery, useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import { ArrowLeft, Bell, History, Play, Plus } from 'lucide-react';
import { CardLink } from '@spa/components/CardLink';
import { ReadFailed, Refused } from '@spa/components/settings/controls';
import { Button, EmptyState, Field, Input, LINK, Modal, Notice, SelectMenu, Tabs, Textarea, cn } from '@spa/components/ui/core';
import { DeliveryHistory, TestHistory, type HistorySearch } from '@spa/features/notifications/DeliveryHistory';
import {
  CARD,
  Facts,
  HEAD,
  HEADING,
  INSPECTOR,
  ListRow,
  OutcomeCells,
  OutcomeHeads,
  PROVIDERS,
  ProviderIcon,
  Template,
  messageOf,
  routingOf,
  spare,
  split,
  type Fact,
} from '@spa/features/notifications/shared';
import type { DestinationId, DestinationTestRequest, DestinationTestResult, DestinationView, NotifyChannel, PagerDutySeverity } from '@spa/generated/contracts';
import { deleteDestination, patchDestination, postDestination, postDestinationTest } from '@spa/lib/http';
import { problemGuidance, shownProblem, type ShownProblem } from '@spa/lib/problems';
import { currentData } from '@spa/lib/query';
import { DELIVERY_DAYS, destinationQueryOptions, destinationReferencesQueryOptions, destinationsQueryOptions, latestDeliveriesQueryOptions, operatorConnectionsQueryOptions, queryKeys } from '@spa/lib/queries';
import { useTenantSession } from './TenantLayout';

type View = 'history' | 'tests';
type Search = HistorySearch & { readonly after?: string; readonly view?: View };
const VIEWS = [
  { id: 'destinations', label: 'Destinations' },
  { id: 'history', label: 'Delivery history' },
  { id: 'tests', label: 'Test sends' },
] as const;
/** The channel being edited, with both providers' routing under one name. */
type Draft = {
  readonly kind: NotifyChannel['kind'];
  readonly connection: string;
  readonly routing: string;
  readonly severity: PagerDutySeverity;
  readonly dedup: string;
  readonly message: string;
};
/** The exact target a test confirmation names, and how the server is told of it. */
type Target =
  | { readonly channel: NotifyChannel; readonly request: DestinationTestRequest }
  /** A saved destination whose settings the viewer may not read. */
  | { readonly channel?: undefined; readonly request: Extract<DestinationTestRequest, { target: 'saved' }> };

const PROVIDER_OPTIONS = [
  { value: 'slack', label: 'Slack' },
  { value: 'pager_duty', label: 'PagerDuty' },
] as const;
const SEVERITIES = [
  { value: 'critical', label: 'Critical' },
  { value: 'error', label: 'Error' },
  { value: 'warning', label: 'Warning' },
  { value: 'info', label: 'Info' },
] as const;
const DEFAULT_MESSAGE = '{{verifier_ref}} failed on {{subject_ref}}.';
function draftOf(channel?: NotifyChannel): Draft {
  if (!channel) return { kind: 'slack', connection: '', routing: '', severity: 'error', dedup: '', message: DEFAULT_MESSAGE };
  return {
    kind: channel.kind,
    connection: channel.connection,
    routing: routingOf(channel),
    severity: channel.kind === 'pager_duty' ? channel.severity : 'error',
    dedup: (channel.kind === 'pager_duty' && channel.dedup_key) || '',
    message: messageOf(channel),
  };
}

function channelOf({ kind, connection, routing, severity, dedup, message }: Draft): NotifyChannel {
  if (kind === 'slack') return { kind, connection, channel_id: routing.trim(), text: message };
  return { kind, connection, route: routing.trim(), severity, summary: message, ...(dedup.trim() && { dedup_key: dedup.trim() }) };
}

/** Whether an editor still holds exactly what is stored. */
function isUnchanged(stored: NotifyChannel, edited: NotifyChannel): boolean {
  const [left, right] = [draftOf(stored), draftOf(edited)];
  return (Object.keys(left) as (keyof Draft)[]).every((key) => left[key] === right[key]);
}

const savedTarget = ({ destination_id, revision, channel }: DestinationView): Target => ({
  channel,
  request: { target: 'saved', destination_id, revision },
});

/** Reread every cached destination page and detail. */
function useDestinationsChanged(): () => void {
  const { tenant, principal_id: viewer } = useTenantSession();
  const queryClient = useQueryClient();
  return () => void queryClient.invalidateQueries({ queryKey: queryKeys.destinationsPrefix(tenant, viewer) });
}

/** Whether the request may have reached the provider although no result came back. */
const isUnanswered = ({ status = 0 }: ShownProblem) => status < 400 || (status >= 500 && status !== 503);

/** `kind` is unknown until a result names it when the viewer cannot read the destination. */
function TestOutcome({ kind, result }: { kind?: string; result?: DestinationTestResult }) {
  if (result?.outcome === 'accepted') {
    return (
      <Notice
        tone="ok"
        title={
          kind === 'slack' ? 'Slack confirmed that the test message was posted.' : 'PagerDuty accepted the test event. Paging is managed in PagerDuty.'
        }
      />
    );
  }
  if (result?.outcome === 'failed') {
    return <Notice tone="danger" title="Delivery failed." detail="Check the connection and channel access before testing again." code={result.reason ?? undefined} />;
  }
  return (
    <Notice
      tone="warn"
      title="Delivery is unknown."
      detail={`No answer arrived, so the test may have been delivered. Wyrd will not send it again. Check ${kind === 'slack' ? 'Slack' : kind === 'pager_duty' ? 'PagerDuty' : 'its provider'} before testing again.`}
      code={result?.reason ?? undefined}
    />
  );
}

function TestDialog({ target: { channel, request }, onClose }: { target: Target; onClose: () => void }) {
  const { tenant, principal_id: viewer } = useTenantSession();
  const queryClient = useQueryClient();
  const test = useMutation({
    mutationFn: () => postDestinationTest(tenant, request),
    // An unanswered send may have been recorded too.
    onSettled: () => void queryClient.invalidateQueries({ queryKey: queryKeys.testSendsPrefix(tenant, viewer) }),
  });
  const problem = test.error && shownProblem(test.error);
  const isSettled = test.isSuccess || test.isError;
  return (
    <Modal open onOpenChange={(open) => !open && !test.isPending && onClose()} title={channel ? `Test ${PROVIDERS[channel.kind].label} delivery` : 'Test saved destination'} className="w-[420px]">
      <div className="grid gap-4 text-[13px]">
        <p className="m-0 text-[var(--muted)] [overflow-wrap:anywhere]">
          {channel ? `${PROVIDERS[channel.kind].routing} · ${routingOf(channel)} · ${channel.connection}` : `Destination ID · ${request.destination_id}`}
        </p>
        {!isSettled && (
          <>
            <p className="m-0">
              {!channel
                ? 'This sends a real test through the saved settings. Slack posts a message marked [Wyrd test]. PagerDuty may create an incident and page the on-call team.'
                : channel.kind === 'slack'
                ? 'This posts a real message marked [Wyrd test] to the selected Slack channel.'
                : 'This sends a real test event. PagerDuty may create an incident and page the on-call team.'}
            </p>
            <p className="m-0">No verification runs or settings changes.</p>
          </>
        )}
        {problem && !isUnanswered(problem) && <Refused problem={problem}>{`${problemGuidance(problem)} Nothing was sent.`}</Refused>}
        {(test.data || (problem && isUnanswered(problem))) && <TestOutcome kind={channel?.kind ?? test.data?.provider} result={test.data} />}
        <div className="flex justify-between gap-2">
          <Button type="button" disabled={test.isPending} onClick={onClose}>
            {isSettled ? 'Close' : 'Cancel'}
          </Button>
          {!isSettled && (
            <Button type="button" variant="primary" disabled={test.isPending} onClick={() => test.mutate()}>
              {test.isPending ? 'Sending…' : 'Send test notification'}
            </Button>
          )}
        </div>
      </div>
    </Modal>
  );
}

/** Names a menu that has no native input for a `Field` label to point at. */
function Choice({ label, children }: { label: string; children: ReactNode }) {
  return (
    <div className="grid justify-items-start gap-1.5">
      <span className="text-[13px] font-medium text-[var(--text)]">{label}</span>
      {children}
    </div>
  );
}

/** The active connections of one provider; typed by name where they cannot all be listed. */
function ConnectionField({ kind, value, onChange }: { kind: NotifyChannel['kind']; value: string; onChange: (name: string) => void }) {
  const { tenant, principal_id: viewer } = useTenantSession();
  const read = useQuery(operatorConnectionsQueryOptions(tenant, viewer, null));
  if (read.isPending) {
    return (
      <Choice label="Connection">
        <span className="text-[13px] text-[var(--muted)]">Reading…</span>
      </Choice>
    );
  }
  const page = currentData(read);
  if (!page || page.next) {
    return (
      <Field label="Connection" hint={page ? 'Enter the exact name of the connection.' : 'Connections could not be listed. Enter the exact name of one you may use.'}>
        <Input required autoComplete="off" value={value} onChange={(event) => onChange(event.target.value)} />
      </Field>
    );
  }
  const options = page.connections
    .filter((each) => each.provider === kind && (each.status === 'active' || each.name === value))
    .map(({ name, status }) => ({ value: name, label: status === 'active' ? name : `${name} (disabled)` }));
  if (!options.length) {
    return <Notice tone="warn" title={`No active ${PROVIDERS[kind].label} connection`} detail="A workspace administrator must connect one first." />;
  }
  return (
    <Choice label="Connection">
      <SelectMenu ariaLabel="Connection" options={options} value={value} placeholder="Choose a connection" onChange={onChange} />
    </Choice>
  );
}

function DestinationEditor({
  stored,
  unread,
  onTest,
  onSaved,
  onClose,
}: {
  /** The destination as it was when editing began; absent for a new one. */
  stored?: DestinationView;
  /** A saved destination the viewer may not read: its edit can be tested, not saved. */
  unread?: DestinationId;
  onTest: (target: Target) => void;
  onSaved: (view: DestinationView) => void;
  onClose: () => void;
}) {
  const { tenant } = useTenantSession();
  const changed = useDestinationsChanged();
  const [name, setName] = useState('');
  const [draft, setDraft] = useState(() => draftOf(stored?.channel));
  const set = (change: Partial<Draft>) => setDraft((held) => ({ ...held, ...change }));
  const channel = channelOf(draft);
  const { routing, message } = PROVIDERS[draft.kind];
  const save = useMutation({
    mutationFn: () =>
      stored ? patchDestination(tenant, stored.destination_id, { revision: stored.revision, channel }) : postDestination(tenant, { name, channel }),
    onSuccess: (view) => {
      changed();
      onSaved(view);
    },
  });

  function submit(event: FormEvent) {
    event.preventDefault();
    if (!save.isPending && !unread) save.mutate();
  }
  function test() {
    if (stored && isUnchanged(stored.channel, channel)) return onTest(savedTarget(stored));
    const destination_id = stored?.destination_id ?? unread;
    onTest({ channel, request: { target: 'draft', channel, ...(destination_id && { destination_id }) } });
  }

  return (
    <form onSubmit={submit} className="grid gap-3.5 p-[18px]">
      <div>
        <h2 className="m-0 text-[15px] font-semibold tracking-[-0.025em] [overflow-wrap:anywhere]">{stored ? `Edit ${stored.name}` : unread ? 'Test edited settings' : 'New destination'}</h2>
        <p className="m-0 mt-2 text-[13px] text-[var(--muted)] [overflow-wrap:anywhere]">
          {unread ? `You cannot read ${unread}, so enter every setting to test. Nothing is saved.` : 'Use an existing workspace connection.'}
        </p>
      </div>
      {save.error && <Refused problem={shownProblem(save.error)} />}
      <Choice label="Provider">
        <SelectMenu ariaLabel="Provider" options={PROVIDER_OPTIONS} value={draft.kind} onChange={(kind) => kind !== draft.kind && set({ kind, connection: '', routing: '' })} />
      </Choice>
      {!stored && !unread && (
        <Field label="Name" hint="Bindings use this name. It cannot be changed later.">
          <Input
            required
            autoComplete="off"
            pattern="[a-z][a-z0-9_\-]{2,63}"
            title="3 to 64 lowercase letters, digits, hyphens or underscores, starting with a letter"
            placeholder="release-alerts"
            value={name}
            onChange={(event) => setName(event.target.value)}
          />
        </Field>
      )}
      <ConnectionField kind={draft.kind} value={draft.connection} onChange={(connection) => set({ connection })} />
      <Field label={routing}>
        <Input
          required
          autoComplete="off"
          placeholder={draft.kind === 'slack' ? 'C0123456789' : 'payments-primary'}
          value={draft.routing}
          onChange={(event) => set({ routing: event.target.value })}
        />
      </Field>
      {draft.kind === 'pager_duty' && (
        <>
          <Choice label="Severity">
            <SelectMenu ariaLabel="Severity" options={SEVERITIES} value={draft.severity} onChange={(severity) => set({ severity })} />
          </Choice>
          <Field label="Deduplication key">
            <Input autoComplete="off" placeholder="Dispatch ID by default" value={draft.dedup} onChange={(event) => set({ dedup: event.target.value })} />
          </Field>
        </>
      )}
      <Field label={message}>
        <Textarea required className="font-mono text-[12px]" value={draft.message} onChange={(event) => set({ message: event.target.value })} />
      </Field>
      {!unread && (
        <p className="m-0 text-[13px] text-[var(--muted)]">
          Bindings can override this text. Changes apply to new dispatches. Pending retries keep their original target and message.
        </p>
      )}
      <div className="flex flex-wrap items-center gap-2">
        <Button type="button" disabled={!draft.connection || !draft.routing.trim() || stored?.status === 'disabled'} onClick={test}>
          <Play size={14} aria-hidden="true" />
          Test
        </Button>
        <Button type="button" disabled={save.isPending} onClick={onClose}>
          Cancel
        </Button>
        {!unread && (
          <Button type="submit" variant="primary" className="ml-auto" disabled={save.isPending || !draft.connection}>
            {save.isPending ? 'Saving…' : stored ? 'Save changes' : 'Create destination'}
          </Button>
        )}
      </div>
    </form>
  );
}

/** Tests one destination by ID for a viewer who may invoke it but not list or read it. */
function TestById({ id, onTest, onEdit }: { id: string; onTest: (target: Target) => void; onEdit: (id: DestinationId) => void }) {
  const [typed, setTyped] = useState(id);
  const destination_id = typed.trim();
  return (
    <form
      onSubmit={(event) => {
        event.preventDefault();
        onTest({ request: { target: 'saved', destination_id } });
      }}
      className={cn(CARD, 'grid max-w-[520px] gap-3.5 p-[18px]')}
    >
      <h2 className="m-0 text-[15px] font-semibold tracking-[-0.025em]">Test a destination by ID</h2>
      <Field label="Destination ID" hint="Ask whoever manages the destination for its ID.">
        <Input
          required
          autoComplete="off"
          className="font-mono"
          pattern="\s*[0-9a-fA-F]{8}(-[0-9a-fA-F]{4}){3}-[0-9a-fA-F]{12}\s*"
          title="A destination ID, such as 01890a5d-ac96-774b-bcce-b302099a8057"
          value={typed}
          onChange={(event) => setTyped(event.target.value)}
        />
      </Field>
      <div className="flex flex-wrap gap-2">
        <Button type="submit" variant="primary">
          <Play size={14} aria-hidden="true" />
          Test
        </Button>
        <Button type="button" onClick={(event) => event.currentTarget.form?.reportValidity() && onEdit(destination_id)}>
          Test edited settings
        </Button>
      </div>
    </form>
  );
}

/** The Card versions whose bindings send to the destination, which keep it from being deleted. */
function UsedBy({ id }: { id: DestinationId }) {
  const { tenant, principal_id: viewer } = useTenantSession();
  const read = useInfiniteQuery(destinationReferencesQueryOptions(tenant, viewer, id));
  const references = read.data?.pages.flatMap((page) => page.items) ?? [];
  return (
    <>
      <h3 className={HEADING}>Used by</h3>
      {references.length > 0 && (
        <ul aria-label="Used by" className="m-0 mb-2 grid list-none gap-2 p-0">
          {references.map(({ card_ref: card, message_source: source }) => (
            <li key={`${card.uid}-${source}`} className="grid min-w-0 justify-items-start">
              <CardLink card={card} className="max-w-full" />
              <span className="text-[12px] text-[var(--muted)]">{source === 'binding' ? 'Message override' : 'Uses default message'}</span>
            </li>
          ))}
        </ul>
      )}
      {read.error ? (
        <ReadFailed read={read.data ? { error: read.error, refetch: read.fetchNextPage } : read} title="References unavailable" />
      ) : read.isPending ? (
        <p className="m-0 text-[var(--muted)]">Reading…</p>
      ) : !references.length ? (
        <p className="m-0 text-[var(--muted)]">No Card you may read uses it.</p>
      ) : (
        read.hasNextPage && (
          <Button type="button" size="xs" disabled={read.isFetchingNextPage} onClick={() => void read.fetchNextPage()}>
            {read.isFetchingNextPage ? 'Reading…' : 'More references'}
          </Button>
        )
      )}
    </>
  );
}

function DestinationDetail({
  view,
  onTest,
  onEdit,
  onSaid,
  onHistory,
  onRemoved,
}: {
  view: DestinationView;
  onTest: (target: Target) => void;
  onEdit: () => void;
  onSaid: (said: string) => void;
  onHistory: () => void;
  onRemoved: () => void;
}) {
  const { tenant } = useTenantSession();
  const changed = useDestinationsChanged();
  const [isRemoving, setIsRemoving] = useState(false);
  const { channel, destination_id: id, name, revision } = view;
  const { label, routing, message } = PROVIDERS[channel.kind];
  const isActive = view.status === 'active';
  const toggle = useMutation({
    mutationFn: () => patchDestination(tenant, id, { revision, status: isActive ? 'disabled' : 'active' }),
    onSuccess: ({ status }) => {
      changed();
      onSaid(status === 'active' ? `${name} enabled.` : `${name} disabled. Bindings that use it send nothing.`);
    },
  });
  const remove = useMutation({
    mutationFn: () => deleteDestination(tenant, id),
    onSuccess: () => {
      onRemoved();
      changed();
    },
  });
  const facts: readonly Fact[] = [
    ['Connection', channel.connection],
    [routing, routingOf(channel), true],
    ...(channel.kind === 'pager_duty'
      ? ([
          ['Severity', SEVERITIES.find((each) => each.value === channel.severity)?.label ?? channel.severity],
          ['Deduplication key', channel.dedup_key || 'Dispatch ID', Boolean(channel.dedup_key)],
        ] as const)
      : []),
  ];
  return (
    <div className="p-[18px] text-[13px]">
      <div className="flex flex-wrap items-center gap-2.5">
        <ProviderIcon kind={channel.kind} />
        <div className="min-w-[110px] flex-1">
          <h2 className="m-0 text-[15px] font-semibold tracking-[-0.025em] [overflow-wrap:anywhere]">{name}</h2>
          <p className="m-0 text-[12px] text-[var(--muted)]">{label}</p>
        </div>
        <Button type="button" disabled={!isActive} onClick={() => onTest(savedTarget(view))}>
          <Play size={14} aria-hidden="true" />
          Test
        </Button>
        <Button type="button" onClick={onEdit}>
          Edit
        </Button>
      </div>
      {!isActive && <Notice className="mt-4" title="Disabled" detail="Bindings that use this destination send nothing, and it cannot be tested." />}
      <h3 className={HEADING}>Delivery settings</h3>
      <Facts facts={facts} />
      <h3 className={HEADING}>{message}</h3>
      <Template text={messageOf(channel)} />
      <UsedBy key={id} id={id} />
      <div className="mt-[19px] grid gap-3 border-t border-[var(--border)] pt-[15px]">
        {toggle.error && <Refused problem={shownProblem(toggle.error)} />}
        <div className="flex flex-wrap items-center gap-2">
          <Button type="button" onClick={onHistory}>
            <History size={14} aria-hidden="true" />
            Delivery history
          </Button>
          <Button type="button" disabled={toggle.isPending} onClick={() => toggle.mutate()}>
            {isActive ? 'Disable' : 'Enable'}
          </Button>
          <Button type="button" variant="ghost" className="ml-auto text-[var(--danger-text)]" onClick={() => setIsRemoving(true)}>
            Delete
          </Button>
        </div>
        <p className="m-0 text-[12px] text-[var(--muted)]">Remove the binding reference before deleting.</p>
      </div>
      <Modal
        open={isRemoving}
        onOpenChange={(open) => {
          if (open || remove.isPending) return;
          setIsRemoving(false);
          remove.reset();
        }}
        title={`Delete ${name}?`}
      >
        <div className="grid gap-4 text-[14px]">
          {remove.error && <Refused problem={shownProblem(remove.error)} />}
          <p className="m-0">Its settings are removed. The connection and its credential stay.</p>
          <div className="flex justify-end">
            <Button type="button" variant="danger" disabled={remove.isPending} onClick={() => remove.mutate()}>
              {remove.isPending ? 'Deleting…' : 'Delete destination'}
            </Button>
          </div>
        </div>
      </Modal>
    </div>
  );
}

export default function NotificationsPage() {
  const { tenant, principal_id: viewer } = useTenantSession();
  const navigate = useNavigate();
  const search = useSearch({ strict: false }) as Search;
  const [editor, setEditor] = useState<{ readonly stored?: DestinationView; readonly unread?: DestinationId } | null>(null);
  const [target, setTarget] = useState<Target | null>(null);
  const [said, setSaid] = useState<string | null>(null);
  const base = `/t/${encodeURIComponent(tenant)}/settings/integrations/notifications`;

  const list = useQuery(destinationsQueryOptions(tenant, viewer, search.after ?? null));
  const page = currentData(list);
  const listed = page?.destinations.find((view) => view.destination_id === search.destination);
  const isListRefused = list.isError && shownProblem(list.error).status === 403;
  // A link may name a destination the list does not show or was refused; only then is that one read.
  const isListRead = list.isSuccess || isListRefused;
  const isBeyond = Boolean(search.destination) && isListRead && !listed;
  const lookup = useQuery({ ...destinationQueryOptions(tenant, viewer, search.destination ?? ''), enabled: isBeyond });
  const selected = listed ?? (isBeyond ? currentData(lookup) : undefined);

  const destinations = page?.destinations ?? [];
  const named = selected && !listed ? [...destinations, selected] : destinations;
  const latest = useQuery({
    ...latestDeliveriesQueryOptions(tenant, viewer, destinations.map((view) => view.destination_id)),
    enabled: !search.view && destinations.length > 0,
  });
  const outcomes = currentData(latest)?.deliveries;

  const show = (next: Search, replace = true) => {
    setEditor(null);
    setSaid(null);
    void navigate({ to: base, search: next as never, replace, resetScroll: false });
  };
  const select = (destination?: string) => show({ ...search, destination });
  const change = (next: HistorySearch) => show({ ...search, ...next });

  const detail = editor ? (
    <DestinationEditor
      key={editor.stored?.destination_id ?? editor.unread ?? ''}
      stored={editor.stored}
      unread={editor.unread}
      onTest={setTarget}
      onClose={() => setEditor(null)}
      onSaved={(view) => {
        select(view.destination_id);
        setSaid(`${view.name} saved.`);
      }}
    />
  ) : selected ? (
    <DestinationDetail
      key={selected.destination_id}
      view={selected}
      onTest={setTarget}
      onEdit={() => {
        setSaid(null);
        setEditor({ stored: selected });
      }}
      onSaid={setSaid}
      onHistory={() => show({ view: 'history', destination: selected.destination_id }, false)}
      onRemoved={() => {
        select();
        setSaid(`${selected.name} deleted.`);
      }}
    />
  ) : (
    isBeyond &&
    lookup.error &&
    !(isListRefused && shownProblem(lookup.error).status === 403) && (
      <div className="p-[18px]">
        <ReadFailed read={lookup} title="This destination could not be read" />
      </div>
    )
  );

  return (
    <div className="@container px-[22px] py-5">
      <header className="flex flex-wrap items-center justify-between gap-3">
        <div>
          <Link to={`/t/${encodeURIComponent(tenant)}/settings/integrations` as never} className={cn(LINK, 'mb-1 inline-flex items-center gap-1 text-[12px]')}>
            <ArrowLeft size={14} aria-hidden="true" />
            Integrations
          </Link>
          <h1 className="m-0 text-[18px] font-semibold tracking-[-0.025em]">Notifications</h1>
        </div>
        {!search.view && (page || isListRefused) && (
          <Button
            type="button"
            variant="primary"
            onClick={() => {
              select();
              setEditor({});
            }}
          >
            <Plus size={14} aria-hidden="true" />
            New destination
          </Button>
        )}
      </header>
      <Tabs
        aria-label="Notification views"
        tabs={VIEWS}
        value={search.view ?? 'destinations'}
        onChange={(id) => show(id === 'destinations' ? {} : { view: id }, false)}
        className="mb-4"
      />
      {said && <Notice tone="ok" title={said} className="mb-4" />}
      {search.view === 'history' ? (
        <DeliveryHistory search={search} destinations={named} isListRead={isListRead} onChange={change} />
      ) : search.view === 'tests' ? (
        <TestHistory search={search} destinations={named} onChange={change} />
      ) : (
        <>
          <p className="m-0 mb-4 text-[13px] text-[var(--muted)]">
            Bindings send notifications to these workspace destinations. Outcomes are from the last {DELIVERY_DAYS} days.
          </p>
          {latest.error && (
            <div className="mb-4">
              <ReadFailed read={latest} title="Latest outcomes unavailable" />
            </div>
          )}
          <div className={split(Boolean(detail))}>
            {list.error ? (
              <div className="grid min-w-0 gap-[18px]">
                <ReadFailed read={list} title="Destinations unavailable" />
                {isListRefused && (
                  <TestById
                    key={search.destination ?? ''}
                    id={search.destination ?? ''}
                    onTest={setTarget}
                    onEdit={(unread) => {
                      setSaid(null);
                      setEditor({ unread });
                    }}
                  />
                )}
              </div>
            ) : (
              <div className={cn(CARD, 'min-w-0 overflow-hidden')}>
                <table aria-label="Destinations" className="w-full table-fixed border-collapse text-[13px]">
                  <thead className={HEAD}>
                    <tr className="h-9">
                      <th scope="col" className="px-3.5 font-normal">
                        Destination
                      </th>
                      <th scope="col" className={cn(spare(Boolean(detail)), 'font-normal')}>
                        Connection
                      </th>
                      <OutcomeHeads outcome="Last outcome" />
                    </tr>
                  </thead>
                  <tbody>
                    {destinations.map((view) => {
                      const last = outcomes?.find((delivery) => delivery.target?.destination_id === view.destination_id);
                      const none = latest.isPending ? 'Reading…' : latest.error ? 'Unavailable' : 'None';
                      return (
                        <ListRow
                          key={view.destination_id}
                          kind={view.channel.kind}
                          name={view.name}
                          detail={`${PROVIDERS[view.channel.kind].label}${view.status === 'active' ? '' : ' · Disabled'}`}
                          selected={view === selected}
                          onSelect={() => select(view.destination_id)}
                        >
                          <td className={cn(spare(Boolean(detail)), 'text-[var(--muted)] [overflow-wrap:anywhere]')}>{view.channel.connection}</td>
                          <OutcomeCells delivery={last} none={none} />
                        </ListRow>
                      );
                    })}
                  </tbody>
                </table>
                {!page && <p className="m-0 p-4 text-[13px] text-[var(--muted)]">Reading…</p>}
                {page?.destinations.length === 0 && (
                  <EmptyState icon={<Bell size={18} />} title="No destinations" description="Create one so that bindings can notify Slack or PagerDuty." />
                )}
                {(search.after || page?.next) && (
                  <div className="flex gap-4 border-t border-[var(--border)] px-3.5 py-3 text-[13px]">
                    {search.after && (
                      <Link to={base} search={{ destination: search.destination } as never} resetScroll={false} className={LINK}>
                        First page
                      </Link>
                    )}
                    {page?.next && (
                      <Link to={base} search={{ ...search, after: page.next } as never} resetScroll={false} className={LINK}>
                        More destinations
                      </Link>
                    )}
                  </div>
                )}
              </div>
            )}
            {detail && (
              <aside aria-label={editor ? 'Destination editor' : 'Destination details'} className={INSPECTOR}>
                {detail}
              </aside>
            )}
          </div>
        </>
      )}
      {target && <TestDialog target={target} onClose={() => setTarget(null)} />}
    </div>
  );
}
