/**
 * The selected span's record, and how one span reads wherever it is drawn: its
 * operation symbol, status word, time and service swatch.
 *
 * The record is one read of the selected span. Correlated logs are read only
 * while their tab is open.
 */
import { useState, type CSSProperties, type ReactNode } from 'react';
import { Link } from '@tanstack/react-router';
import { useQuery } from '@tanstack/react-query';
import {
  ArrowUpRight,
  Bot,
  Box,
  CheckCircle2,
  CircleDashed,
  CircleX,
  Database,
  GitBranch,
  MessageSquare,
  PanelBottom,
  PanelRight,
  Server,
  Terminal,
  type LucideIcon,
} from 'lucide-react';
import { ReadState, readProblem } from '@spa/components/FacetRail';
import type { Dock } from '@spa/components/dock';
import { CodeBlock } from '@spa/components/ui/CodeBlock';
import { JsonFields } from '@spa/components/ui/JsonFields';
import { Badge, Button, EmptyState, LINK, ProblemNotice, Tabs, cn } from '@spa/components/ui/core';
import type { JsonValue, TraceSpanDetailResponse, TraceSpanSummary } from '@spa/generated/contracts';
import { fmtNumber, parseInstant } from '@spa/lib/format';
import type { TraceSearch, TraceSelection } from '@spa/lib/investigation';
import {
  observeLogDetailQueryOptions,
  observeLogsSearchQueryOptions,
  traceSpanDetailQueryOptions,
} from '@spa/lib/queries';
import { fmtTimestamp, unixNanoRange, type TimeZoneMode, type UtcRange } from '@spa/lib/time';

/* ── One span ──────────────────────────────────────────────────────────── */

/** The recorded fields that decide how a span reads, whether it comes from a trace or a list of spans. */
type SpanLook = Pick<TraceSpanSummary, 'kind' | 'status_code' | 'gen_ai_operation_name' | 'db_system'>;

export const spanKind = (span: Pick<SpanLook, 'kind'>) =>
  ['Unspecified', 'Internal', 'Server', 'Client', 'Producer', 'Consumer'][span.kind] ?? 'Unspecified';

export const isError = (span: Pick<SpanLook, 'status_code'>) => span.status_code === 2;

export const spanStatus = (span: Pick<SpanLook, 'status_code'>) => (isError(span) ? 'Error' : span.status_code === 1 ? 'OK' : 'Unset');

export const serviceLabel = (name: string | null | undefined) => name || 'Unknown service';

const GEN_AI: Readonly<Record<string, readonly [LucideIcon, string] | undefined>> = {
  chat: [MessageSquare, 'Inference'],
  execute_tool: [Terminal, 'Tool'],
  invoke_agent: [Bot, 'Agent'],
};

/** What a span does, from its recorded status, operation and kind only; its name proves nothing. */
export function spanSymbol(span: SpanLook): readonly [LucideIcon, string] {
  if (isError(span)) return [CircleX, 'Error'];
  const operation = GEN_AI[span.gen_ai_operation_name ?? ''];
  if (operation) return operation;
  if (span.db_system) return [Database, 'Database'];
  const Icon = { 2: Server, 3: ArrowUpRight, 4: GitBranch }[span.kind] ?? Box;
  return [Icon, spanKind(span)];
}

/** A span's length → "420 µs" / "13 ms" / "4.21 s". */
export function fmtSpanTime(ms: number): string {
  if (ms > 0 && ms < 1) return `${Math.max(1, Math.round(ms * 1000))} µs`;
  if (Math.round(ms) < 1000) return `${Math.round(ms)} ms`;
  return ms < 100_000 ? `${(ms / 1000).toFixed(2)} s` : `${fmtNumber(Math.round(ms / 1000))} s`;
}

const CLOCK = {
  hour: '2-digit',
  minute: '2-digit',
  second: '2-digit',
  fractionalSecondDigits: 3,
  hourCycle: 'h23',
} as const;
const CLOCKS: Readonly<Record<TimeZoneMode, Intl.DateTimeFormat>> = {
  utc: new Intl.DateTimeFormat('en-US', { ...CLOCK, timeZone: 'UTC' }),
  local: new Intl.DateTimeFormat('en-US', CLOCK),
};

/** Recorded epoch nanoseconds as a clock time → "14:59:46.147". */
export const clockTime = (nanos: string, mode: TimeZoneMode) =>
  CLOCKS[mode].format(new Date(Number(BigInt(nanos) / 1_000_000n)));

export function Swatch({ color }: { readonly color: string }) {
  return <span aria-hidden="true" className="h-2 w-2 shrink-0 rounded-[2px]" style={{ backgroundColor: color }} />;
}

const STATUS = {
  Error: { Icon: CircleX, ink: 'text-[var(--danger-text)]' },
  OK: { Icon: CheckCircle2, ink: 'text-[var(--ok-text)]' },
  Unset: { Icon: CircleDashed, ink: 'text-[var(--muted)]' },
} as const;

/** A span's status as its symbol and word. */
export function SpanStatusMark({ span }: { readonly span: Pick<SpanLook, 'status_code'> }) {
  const status = spanStatus(span);
  const { Icon, ink } = STATUS[status];
  return (
    <span className={cn('inline-flex items-center gap-1.5 align-middle', ink)}>
      <Icon size={14} aria-hidden="true" className="shrink-0" />
      {status}
    </span>
  );
}

const SERVICE_COLORS = [
  'var(--service-0)',
  'var(--service-1)',
  'var(--service-2)',
  'var(--service-3)',
  'var(--series-4)',
  'var(--series-5)',
] as const;

export type ColorOf = (service: string | null | undefined) => string;

/** Colors by position, so services added to the end never recolor the ones before them. */
export function serviceColors(services: readonly string[]): ColorOf {
  const colors = new Map(services.map((name, index) => [name, SERVICE_COLORS[index % SERVICE_COLORS.length]]));
  return (service) => colors.get(service ?? '') ?? 'var(--muted)';
}

/* ── Recorded payloads ─────────────────────────────────────────────────── */

type JsonRecord = { readonly [key: string]: JsonValue };

function asRecord(value: JsonValue | undefined): JsonRecord | undefined {
  return typeof value === 'object' && value !== null && !Array.isArray(value) ? (value as JsonRecord) : undefined;
}

/** The objects of a recorded array; events and links are always objects. */
const asRecords = (value: JsonValue | undefined): JsonRecord[] =>
  Array.isArray(value) ? value.map((each) => asRecord(each)).filter((each) => each !== undefined) : [];

const asText = (value: JsonValue | undefined) => (typeof value === 'string' && value !== '' ? value : undefined);

/** Instrumentations record structured messages as JSON text; any other text stays text. */
function decoded(value: JsonValue): JsonValue {
  if (typeof value !== 'string' || !/^\s*[[{]/.test(value)) return value;
  try {
    return JSON.parse(value);
  } catch {
    return value;
  }
}

export interface Message {
  readonly role?: string;
  readonly parts: readonly JsonValue[];
}

/** Recorded messages in order. A shape this does not know is kept whole as its own part, never dropped. */
export function readMessages(recorded: JsonValue | undefined): Message[] {
  if (recorded === undefined || recorded === null || recorded === '') return [];
  const value = decoded(recorded);
  return (Array.isArray(value) ? value : [value]).map((each) => {
    const message = asRecord(each);
    const role = asText(message?.role);
    if (!message || !role) return { parts: [each] };
    const { role: _role, finish_reason: _finish, parts, content, ...rest } = message;
    return {
      role,
      parts: [
        ...(Array.isArray(parts) ? parts : parts === undefined || parts === null ? [] : [parts]),
        ...(Array.isArray(content) ? content : content === undefined || content === null ? [] : [content]),
        ...(Object.keys(rest).length > 0 ? [rest] : []),
      ],
    };
  });
}

function Part({ part }: { readonly part: JsonValue }) {
  const record = asRecord(part);
  const text =
    typeof part === 'string' ? part : record?.type === 'text' ? (asText(record.content) ?? asText(record.text)) : undefined;
  if (text !== undefined) {
    return <p className="m-0 mt-1 text-[14px] leading-[1.55] whitespace-pre-wrap [overflow-wrap:anywhere]">{text}</p>;
  }
  return <CodeBlock code={JSON.stringify(part, null, 2)} language="json" copyable className="mt-1.5" />;
}

function Messages({ messages }: { readonly messages: readonly Message[] }) {
  return messages.map(({ role, parts }, index) => (
    <div key={index} className="mt-2.5 first:mt-0">
      {role && <div className="text-[13px] text-[var(--muted)]">{role.charAt(0).toUpperCase() + role.slice(1)}</div>}
      {parts.map((part, at) => (
        <Part key={at} part={part} />
      ))}
    </div>
  ));
}

/** What the inspector shows of a record, read from its untyped JSON once. */
function readDetail(detail: TraceSpanDetailResponse) {
  const attributes = asRecord(detail.attributes) ?? {};
  const events = asRecords(detail.events);
  const exceptions = events.filter((event) => event.name === 'exception').map((event) => asRecord(event.attributes) ?? {});
  const input = readMessages(attributes['gen_ai.input.messages']);
  const output = readMessages(attributes['gen_ai.output.messages']);
  return {
    attributes,
    events,
    exceptions,
    links: asRecords(detail.links),
    system: readMessages(attributes['gen_ai.system_instructions']),
    // Some instrumentations record one generic payload instead of role-labelled messages.
    input: input.length > 0 ? input : readMessages(attributes['input.value']),
    output: output.length > 0 ? output : readMessages(attributes['output.value']),
    metrics: (
      [
        ['Model', attributes['gen_ai.response.model'] ?? attributes['gen_ai.request.model']],
        ['Input tokens', attributes['gen_ai.usage.input_tokens']],
        ['Output tokens', attributes['gen_ai.usage.output_tokens']],
      ] as const
    ).filter(([, value]) => value !== undefined && value !== null),
  };
}

type Detail = ReturnType<typeof readDetail>;

/* ── Inspector ─────────────────────────────────────────────────────────── */

type InspectorTab = 'overview' | 'attributes' | 'events' | 'links' | 'exception' | 'logs' | 'raw';

const H3 = 'm-0 mb-2 text-[14px] font-semibold text-[var(--text)]';
const NOTE = 'm-0 text-[13px] text-[var(--muted)]';
const DIVIDED = '[&>*]:py-4 [&>*+*]:border-t [&>*+*]:border-[var(--border)]';

/** Reading sections stacked beside the plot, or side by side under it. */
function Reading({ below, children }: { readonly below: boolean; readonly children: ReactNode }) {
  return (
    <div
      className={
        below
          ? 'flex items-start gap-[23px] pt-1.5 [&>*]:min-w-0 [&>*]:flex-1 [&>*]:py-2.5 [&>*+*]:border-l [&>*+*]:border-[var(--border)] [&>*+*]:pl-[22px]'
          : DIVIDED
      }
    >
      {children}
    </div>
  );
}

function Callout({ title, message }: { readonly title: string; readonly message?: string }) {
  return (
    <section className="mb-3.5 border-l-[3px] border-[var(--danger)] bg-[var(--danger-soft)] px-[13px] py-2.5">
      <h3 className="m-0 text-[14px] font-semibold text-[var(--danger-text)]">{title}</h3>
      {message && <p className="m-0 mt-1 text-[14px] leading-[1.55] [overflow-wrap:anywhere]">{message}</p>}
    </section>
  );
}

/** Why the span failed: its recorded exception, or the status message of an error without one. */
function Failure({ summary, detail }: { readonly summary: TraceSpanSummary; readonly detail: Detail }) {
  const [exception] = detail.exceptions;
  if (exception) {
    return <Callout title={asText(exception['exception.type']) ?? 'Exception'} message={asText(exception['exception.message'])} />;
  }
  if (!isError(summary) || !summary.status_message) return null;
  return <Callout title={asText(detail.attributes['error.type']) ?? 'Error'} message={summary.status_message} />;
}

function Overview({
  summary,
  detail,
  below,
  timeZone,
}: {
  readonly summary: TraceSpanSummary;
  readonly detail: Detail;
  readonly below: boolean;
  readonly timeZone: TimeZoneMode;
}) {
  const { system, input, output } = detail;
  if (system.length + input.length + output.length > 0) {
    return (
      <>
        <div className="mt-3.5 empty:hidden">
          <Failure summary={summary} detail={detail} />
        </div>
        <Reading below={below}>
          {system.length + input.length > 0 && (
            <section>
              <h3 className={H3}>Input</h3>
              {system.length > 0 && (
                <details className="mb-2.5">
                  <summary className="cursor-pointer text-[13px] text-[var(--muted)]">System instructions</summary>
                  <Messages messages={system} />
                </details>
              )}
              <Messages messages={input} />
            </section>
          )}
          {output.length > 0 && (
            <section>
              <h3 className={H3}>Output</h3>
              <Messages messages={output} />
            </section>
          )}
        </Reading>
      </>
    );
  }
  return (
    <Reading below={below}>
      <div>
        <Failure summary={summary} detail={detail} />
        <h3 className={H3}>Timing · {timeZone === 'utc' ? 'UTC' : 'Local'}</h3>
        <JsonFields
          value={{
            Start: clockTime(summary.start_time_unix_nano, timeZone),
            End: clockTime(summary.end_time_unix_nano, timeZone),
          }}
          empty=""
        />
      </div>
      <div>
        <h3 className={H3}>Attributes</h3>
        <JsonFields value={detail.attributes} empty="No recorded attributes." />
      </div>
    </Reading>
  );
}

function Metrics({ metrics, below }: { readonly metrics: Detail['metrics']; readonly below: boolean }) {
  if (metrics.length === 0) return null;
  return (
    <dl
      className={cn(
        'm-0 flex flex-wrap border-b border-[var(--border)]',
        below ? 'gap-x-8 gap-y-1 py-2' : 'justify-between gap-[9px] py-3.5',
      )}
    >
      {metrics.map(([label, value]) => (
        <div key={label} className={cn(below && 'flex items-baseline gap-[7px]')}>
          <dt className="text-[12px] text-[var(--muted)]">{label}</dt>
          <dd className={cn('m-0 text-[13px] font-medium tabular-nums [overflow-wrap:anywhere]', !below && 'mt-[3px]')}>
            {typeof value === 'number' ? fmtNumber(value) : String(value)}
          </dd>
        </div>
      ))}
    </dl>
  );
}

function Events({ events, timeZone }: { readonly events: Detail['events']; readonly timeZone: TimeZoneMode }) {
  if (events.length === 0) return <p className={cn(NOTE, 'py-4')}>No recorded events.</p>;
  return (
    <div className={DIVIDED}>
      {events.map((event, index) => {
        const at = parseInstant(event.time_unix_nano);
        return (
          <section key={index}>
            <h3 className="m-0 mb-2 flex flex-wrap items-baseline justify-between gap-x-3 text-[14px] font-semibold">
              <span className="[overflow-wrap:anywhere]">{asText(event.name) ?? 'Event'}</span>
              {Number.isFinite(at) && (
                <time className="font-mono text-[12px] font-normal text-[var(--muted)]">{CLOCKS[timeZone].format(new Date(at))}</time>
              )}
            </h3>
            <JsonFields value={event.attributes} empty="No recorded attributes." />
          </section>
        );
      })}
    </div>
  );
}

/** Recorded links to other spans, which are not parent edges. */
function Links({ base, links }: { readonly base: string; readonly links: Detail['links'] }) {
  return (
    <div className={DIVIDED}>
      {links.map((link, index) => {
        const { attributes, trace_id: traceId, span_id: spanId } = link;
        const trace = asText(traceId);
        const span = asText(spanId);
        return (
          <section key={index} className="grid gap-2">
            {trace && /^[0-9a-f]{32}$/.test(trace) && (
              <Link
                to={`${base}/observe/traces/${encodeURIComponent(trace)}` as never}
                search={(span ? { span } : {}) as never}
                className={cn(LINK, 'inline-flex items-center gap-1.5 text-[13px]')}
              >
                Open linked span
                <ArrowUpRight size={14} aria-hidden="true" />
              </Link>
            )}
            <JsonFields value={{ trace_id: trace ?? '—', span_id: span ?? '—', ...asRecord(attributes) }} empty="" />
          </section>
        );
      })}
    </div>
  );
}

function Exceptions({ exceptions }: { readonly exceptions: Detail['exceptions'] }) {
  return (
    <div className="grid gap-4 py-4">
      {exceptions.map((exception, index) => {
        const stack = asText(exception['exception.stacktrace']);
        return (
          <div key={index}>
            <Callout title={asText(exception['exception.type']) ?? 'Exception'} message={asText(exception['exception.message'])} />
            {stack ? <CodeBlock code={stack} label="Stack trace" copyable /> : <p className={NOTE}>No recorded stack trace.</p>}
          </div>
        );
      })}
    </div>
  );
}

export function SpanInspector({
  tenant,
  viewer,
  base,
  timeZone,
  selection,
  listed,
  traceRange,
  colorOf,
  layout,
  share,
  onFlipDock,
  onUpdate,
}: {
  readonly tenant: string;
  readonly viewer: string;
  readonly base: string;
  readonly timeZone: TimeZoneMode;
  readonly selection: TraceSelection & { readonly span: string };
  /** The selected span among those loaded; a linked one may be on a later page. */
  readonly listed: TraceSpanSummary | undefined;
  readonly traceRange: UtcRange | null;
  readonly colorOf: ColorOf;
  readonly layout: Dock | 'stacked';
  readonly share: number;
  readonly onFlipDock: () => void;
  readonly onUpdate: (patch: Partial<TraceSearch>) => void;
}) {
  const [chosen, setChosen] = useState<InspectorTab>('overview');
  const query = useQuery(traceSpanDetailQueryOptions(tenant, viewer, selection.traceId, selection.span));
  const below = layout === 'bottom';
  const summary = query.data?.summary ?? listed;
  const detail = query.data && readDetail(query.data);
  const hasMessages = detail !== undefined && detail.system.length + detail.input.length + detail.output.length > 0;

  const tabs = (
    [
      { id: 'overview', label: hasMessages ? 'Messages' : 'Overview', shown: true },
      { id: 'attributes', label: 'Attributes', shown: true },
      { id: 'events', label: 'Events', shown: true },
      { id: 'links', label: 'Links', shown: Boolean(detail?.links.length) },
      { id: 'exception', label: 'Exception', shown: Boolean(detail?.exceptions.length) },
      { id: 'logs', label: 'Logs', shown: true },
      { id: 'raw', label: 'Raw', shown: true },
    ] satisfies { id: InspectorTab; label: string; shown: boolean }[]
  ).filter(({ shown }) => shown);
  // The URL owns whether logs are open; a tab this span does not have falls back to the first.
  const tab = selection.logScope ? 'logs' : tabs.some(({ id }) => id === chosen) ? chosen : 'overview';

  function choose(next: InspectorTab) {
    if (next === 'logs') {
      if (!selection.logScope) onUpdate({ logScope: 'span', log: undefined });
      return;
    }
    setChosen(next);
    if (selection.logScope) onUpdate({ logScope: undefined, log: undefined });
  }

  const DockIcon = below ? PanelRight : PanelBottom;
  const actions = layout !== 'stacked' && (
    <Button
      type="button"
      size="xs"
      variant="ghost"
      aria-label={below ? 'Dock right' : 'Dock below'}
      title={below ? 'Dock right' : 'Dock below'}
      onClick={onFlipDock}
      className="ml-auto w-7 shrink-0 px-0"
    >
      <DockIcon size={16} aria-hidden="true" />
    </Button>
  );

  return (
    <aside
      aria-label="Span inspector"
      style={{ '--dock': `${share}%` } as CSSProperties}
      className={cn(
        'min-w-0 overflow-x-hidden overflow-y-auto bg-[color-mix(in_srgb,var(--bg)_77%,var(--nav-surface))]',
        layout === 'stacked' ? 'border-t border-[var(--border)]' : 'shrink-0 grow-0 basis-[var(--dock)]',
        layout === 'right' && 'min-w-[355px]',
        below && 'min-h-[226px]',
      )}
    >
      {summary ? (
        <SpanHeader summary={summary} color={colorOf(summary.service_name)} below={below} actions={actions} />
      ) : (
        <div className="flex min-h-[44px] items-center px-[19px] pt-2 text-[14px] font-semibold">
          Span
          {actions}
        </div>
      )}
      <Tabs
        aria-label="Span fields"
        value={tab}
        onChange={choose}
        tabs={tabs}
        className="gap-[15px] px-[19px] [&>button]:h-[38px] [&>button]:text-[13px]"
      />
      <div className="px-[19px] pb-[18px]">
        {tab === 'logs' ? (
          <CorrelatedLogs
            tenant={tenant}
            viewer={viewer}
            base={base}
            timeZone={timeZone}
            selection={selection}
            traceRange={traceRange}
            onUpdate={onUpdate}
          />
        ) : (
          <ReadState query={query} loading="Loading span detail…">
            {(record) => {
              const read = readDetail(record);
              switch (tab) {
                case 'overview':
                  return (
                    <>
                      <Metrics metrics={read.metrics} below={below} />
                      <Overview summary={record.summary} detail={read} below={below} timeZone={timeZone} />
                    </>
                  );
                case 'attributes':
                  return (
                    <Reading below={below}>
                      <section>
                        <JsonFields value={read.attributes} empty="No recorded attributes." />
                      </section>
                      <section>
                        <h3 className={H3}>Resource</h3>
                        <JsonFields value={record.resource_attributes} empty="No recorded resource attributes." />
                      </section>
                    </Reading>
                  );
                case 'events':
                  return <Events events={read.events} timeZone={timeZone} />;
                case 'links':
                  return <Links base={base} links={read.links} />;
                case 'exception':
                  return <Exceptions exceptions={read.exceptions} />;
                case 'raw':
                  return (
                    <CodeBlock code={JSON.stringify(record, null, 2)} language="json" copyable maxHeight="max-h-none" className="mt-4" />
                  );
              }
            }}
          </ReadState>
        )}
      </div>
    </aside>
  );
}

/** Stacked lines beside the plot; one compact row under it. */
function SpanHeader({
  summary,
  color,
  below,
  actions,
}: {
  readonly summary: TraceSpanSummary;
  readonly color: string;
  readonly below: boolean;
  readonly actions: ReactNode;
}) {
  const [Icon] = spanSymbol(summary);
  const service = (
    <span className="inline-flex min-w-0 items-center gap-[7px]">
      <Swatch color={color} />
      <span className="truncate">{serviceLabel(summary.service_name)}</span>
    </span>
  );
  const name = (
    <h2
      className={cn(
        'm-0 flex min-w-0 items-center gap-1.5 font-semibold tracking-[-0.02em] text-[var(--text)]',
        below ? 'text-[16px]' : 'mt-1 mb-[7px] text-[19px]',
      )}
    >
      <Icon size={16} aria-hidden="true" className="shrink-0" />
      <span className="[overflow-wrap:anywhere]">{summary.name}</span>
    </h2>
  );
  const facts = (
    <span className="inline-flex flex-wrap items-center gap-x-[13px] gap-y-1">
      <span>{spanKind(summary)}</span>
      <b className="font-semibold tabular-nums">{fmtSpanTime(summary.duration_ms)}</b>
      <SpanStatusMark span={summary} />
    </span>
  );
  const id = <code className="text-[12px]">{summary.span_id}</code>;
  return below ? (
    <div className="flex flex-wrap items-center gap-x-5 gap-y-1 pt-[7px] pr-3 pb-0.5 pl-[19px] text-[13px] text-[var(--muted)]">
      {name}
      {service}
      {facts}
      {id}
      {actions}
    </div>
  ) : (
    <div className="px-[19px] pt-3 pb-2.5 text-[13px] text-[var(--muted)]">
      <div className="-mr-2 flex items-center gap-2">
        {service}
        {actions}
      </div>
      {name}
      <div className="mb-[5px]">{facts}</div>
      {id}
    </div>
  );
}

/** Logs recorded inside the exact bounds of the selected span or the whole trace. Nothing is read until those are known. */
function CorrelatedLogs({
  tenant,
  viewer,
  base,
  timeZone,
  selection,
  traceRange,
  onUpdate,
}: {
  readonly tenant: string;
  readonly viewer: string;
  readonly base: string;
  readonly timeZone: TimeZoneMode;
  readonly selection: TraceSelection;
  readonly traceRange: UtcRange | null;
  readonly onUpdate: (patch: Partial<TraceSearch>) => void;
}) {
  const { traceId, span, log } = selection;
  const bySpan = selection.logScope === 'span' && span !== undefined;
  const spanDetail = useQuery({
    ...traceSpanDetailQueryOptions(tenant, viewer, traceId, span ?? ''),
    enabled: bySpan,
  });
  const summary = spanDetail.data?.summary;
  const range = bySpan
    ? summary
      ? unixNanoRange(summary.start_time_unix_nano, summary.end_time_unix_nano)
      : null
    : traceRange;
  const logs = useQuery({
    ...observeLogsSearchQueryOptions(tenant, viewer, {
      from: range?.from ?? '',
      to: range?.to ?? '',
      filters: { trace_id: traceId, ...(bySpan ? { span_id: span } : {}) },
      limit: 50,
    }),
    enabled: range !== null,
  });
  const detail = useQuery({
    ...observeLogDetailQueryOptions(tenant, viewer, log ?? { row_id: '', timestamp: '' }),
    enabled: log !== undefined,
  });
  const record = log && (
    <div className="border-b border-[var(--border-soft)] bg-[var(--bg)] px-3 py-3">
      <ReadState query={detail} loading="Loading full record…">
        {(full) => (
          <div className="grid gap-3">
            <JsonFields value={full.attributes} empty="No attributes recorded." />
            <h3 className="m-0 text-[13px] font-semibold">Resource</h3>
            <JsonFields value={full.resource_attributes} empty="No resource attributes recorded." />
          </div>
        )}
      </ReadState>
    </div>
  );

  return (
    <div className="grid gap-3 pt-3.5">
      <div className="flex flex-wrap items-center gap-1.5">
        {span !== undefined &&
          (
            [
              ['span', 'Selected span'],
              ['trace', 'Whole trace'],
            ] as const
          ).map(([scope, label]) => (
            <Button
              key={scope}
              type="button"
              size="xs"
              variant="ghost"
              aria-current={bySpan === (scope === 'span') ? 'true' : undefined}
              onClick={() => onUpdate({ logScope: scope, log: undefined })}
              className="aria-[current]:bg-[var(--declare-soft)] aria-[current]:text-[var(--declare)]"
            >
              {label}
            </Button>
          ))}
        {range && (
          <Link
            to={`${base}/observe` as never}
            search={{ tab: 'logs', ...range, traceId, ...(bySpan && { spanId: span }) } as never}
            className={cn(LINK, 'ml-auto inline-flex items-center gap-1 text-[13px]')}
          >
            Open in Logs
            <ArrowUpRight size={14} aria-hidden="true" />
          </Link>
        )}
      </div>
      {bySpan && spanDetail.error ? (
        <ProblemNotice problem={readProblem(spanDetail.error)} />
      ) : (
        <ReadState query={logs} loading="Loading correlated logs…">
          {(page) => (
            <>
              {page.items.length === 0 && <EmptyState title="No correlated logs" className="py-6" />}
              {page.next_cursor && <p className={NOTE}>Showing the first {page.items.length} logs.</p>}
              {page.items.length > 0 && (
                <ul className="m-0 list-none border-t border-[var(--border-soft)] p-0">
                  {page.items.map((row) => {
                    const open = log?.row_id === row.row_id;
                    return (
                      <li key={row.row_id}>
                        <button
                          type="button"
                          aria-pressed={open}
                          onClick={() => onUpdate({ log: open ? undefined : { row_id: row.row_id, timestamp: row.timestamp } })}
                          className={cn(
                            'block w-full cursor-pointer border-0 border-b border-[var(--border-soft)] bg-transparent px-2 py-2 text-left text-[13px] text-[var(--text)] hover:bg-[var(--surface-2)] focus-visible:outline-2 focus-visible:-outline-offset-2 focus-visible:outline-[var(--declare)]',
                            open && 'bg-[var(--declare-soft)] shadow-[inset_3px_0_0_var(--declare)] hover:bg-[var(--declare-soft)]',
                          )}
                        >
                          <span className="flex items-center justify-between gap-2">
                            <Badge tone={row.severity_text === 'ERROR' ? 'danger' : row.severity_text === 'WARN' ? 'warn' : 'neutral'}>
                              {row.severity_text ?? 'UNSET'}
                            </Badge>
                            <span className="font-mono text-[11px] text-[var(--muted)]">{fmtTimestamp(row.timestamp, timeZone)}</span>
                          </span>
                          <span className="mt-1 block font-mono text-[12px] [overflow-wrap:anywhere]">{row.body ?? '—'}</span>
                        </button>
                        {open && record}
                      </li>
                    );
                  })}
                </ul>
              )}
              {/* A linked record may be past the first page. */}
              {log && !page.items.some((row) => row.row_id === log.row_id) && record}
            </>
          )}
        </ReadState>
      )}
    </div>
  );
}
