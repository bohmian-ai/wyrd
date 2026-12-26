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
import { ReadState } from '@spa/components/FacetRail';
import type { Dock } from '@spa/components/dock';
import { CodeBlock } from '@spa/components/ui/CodeBlock';
import { JsonFields } from '@spa/components/ui/JsonFields';
import { Badge, Button, EmptyState, LINK, ProblemNotice, Tabs, cn } from '@spa/components/ui/core';
import type { JsonValue, TraceSpanDetailResponse, TraceSpanSummary } from '@spa/generated/contracts';
import { fmtCode, fmtNumber, hashText, parseInstant } from '@spa/lib/format';
import type { TraceSearch, TraceSelection } from '@spa/lib/investigation';
import { shownProblem } from '@spa/lib/problems';
import {
  observeLogDetailQueryOptions,
  observeLogsSearchQueryOptions,
  traceSpanDetailQueryOptions,
} from '@spa/lib/queries';
import { MILLISECOND_CLOCK, fmtTimestamp, unixNanoRange,type TimeZoneMode, type UtcRange } from '@spa/lib/time';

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

const CLOCKS: Readonly<Record<TimeZoneMode, Intl.DateTimeFormat>> = {
  utc: new Intl.DateTimeFormat('en-US', { ...MILLISECOND_CLOCK, timeZone: 'UTC' }),
  local: new Intl.DateTimeFormat('en-US', MILLISECOND_CLOCK),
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

/**
 * A service's color, from its name alone, so it is the same in every list and trace.
 * ponytail: six colors, so two services can share one; the name is always written beside it.
 */
export function serviceColor(name: string | null | undefined): string {
  return name ? SERVICE_COLORS[hashText(name) % SERVICE_COLORS.length] : 'var(--muted)';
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
  readonly finishReason?: string;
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
    const { role: _role, finish_reason: finish, parts, content, ...others } = message;
    const finishReason = asText(finish);
    const rest = finishReason || !finish ? others : { finish_reason: finish, ...others };
    return {
      role,
      ...(finishReason && { finishReason }),
      parts: [
        ...(Array.isArray(parts) ? parts : parts === undefined || parts === null ? [] : [parts]),
        ...(Array.isArray(content) ? content : content === undefined || content === null ? [] : [content]),
        ...(Object.keys(rest).length > 0 ? [rest] : []),
      ],
    };
  });
}

export interface ToolDefinition {
  readonly name: string;
  readonly description?: string;
  readonly parameters?: JsonValue;
}

/** The recorded fields a typed view does not show, or undefined when it shows them all. */
function leftover(record: JsonRecord, shown: readonly (string | undefined)[]): JsonRecord | undefined {
  const rest = Object.entries(record).filter(([key, value]) => value !== null && !shown.includes(key));
  return rest.length > 0 ? Object.fromEntries(rest) : undefined;
}

/** The tools a model was offered. A definition without a name is kept whole as its own parameters. */
export function readToolDefinitions(recorded: JsonValue | undefined): ToolDefinition[] {
  if (recorded === undefined || recorded === null || recorded === '') return [];
  const value = decoded(recorded);
  return (Array.isArray(value) ? value : [value]).map((each: JsonValue) => {
    const definition = decoded(each);
    const record = asRecord(definition);
    // Some providers nest the definition under its type.
    const tool = asRecord(record?.function) ?? record;
    const name = asText(tool?.name);
    if (!tool || !name) return { name: 'Unnamed tool', parameters: definition };
    const description = asText(tool.description);
    // A schema recorded under another key still shows, under that key.
    const parameters = tool.parameters ?? leftover(tool, ['type', 'name', 'description']);
    return { name, ...(description && { description }), ...(parameters !== undefined && { parameters }) };
  });
}

/** Tool names by call id, because a recorded response usually carries only the id. */
export function toolCallNames(messages: readonly Message[]): ReadonlyMap<string, string> {
  const names = new Map<string, string>();
  for (const part of messages.flatMap(({ parts }) => parts)) {
    const record = asRecord(part);
    const id = asText(record?.id);
    const name = asText(record?.name);
    if (record?.type === 'tool_call' && id && name) names.set(id, name);
  }
  return names;
}

/** An error the response states in its own fields; its prose proves nothing. */
const statesError = (record: JsonRecord | undefined) =>
  Boolean(record && (record.is_error === true || record.isError === true || record.error || record.status === 'error'));

type MessagePart =
  | { readonly kind: 'text' | 'reasoning'; readonly text: string; readonly rest?: JsonRecord }
  | { readonly kind: 'call'; readonly name: string; readonly id?: string; readonly payload?: JsonValue; readonly rest?: JsonRecord }
  | {
      readonly kind: 'response';
      readonly name?: string;
      readonly id?: string;
      readonly payload: JsonValue;
      readonly failed: boolean;
      readonly rest?: JsonRecord;
    }
  | { readonly kind: 'other'; readonly value: JsonValue };

/** One recorded part as the view that fits it. Fields a view does not show stay in `rest`; an unfamiliar part stays whole. */
export function readPart(part: JsonValue, toolNames: ReadonlyMap<string, string>): MessagePart {
  if (typeof part === 'string') return { kind: 'text', text: part };
  const record = asRecord(part);
  if (!record) return { kind: 'other', value: part };
  const id = asText(record.id);
  const name = asText(record.name);
  switch (record.type) {
    case 'text':
    case 'reasoning': {
      const key = asText(record.content) ? 'content' : 'text';
      const text = asText(record[key]);
      if (text) return { kind: record.type, text, rest: leftover(record, ['type', key]) };
      break;
    }
    case 'tool_call':
      if (name) {
        return {
          kind: 'call',
          name,
          id,
          payload: decoded(record.arguments ?? null) ?? undefined,
          rest: leftover(record, ['type', 'name', 'arguments', id && 'id']),
        };
      }
      break;
    case 'tool_call_response': {
      const key = ['response', 'result', 'content'].find((each) => (record[each] ?? null) !== null);
      if (key) {
        const payload = decoded(record[key]);
        return {
          kind: 'response',
          name: name ?? toolNames.get(id ?? ''),
          id,
          payload,
          failed: statesError(record) || statesError(asRecord(payload)),
          rest: leftover(record, ['type', key, id && 'id', name && 'name']),
        };
      }
      break;
    }
  }
  return { kind: 'other', value: part };
}

/* ── Conversation ──────────────────────────────────────────────────────── */

/** Code inside a flat block, whose own edge already frames it. */
const FLUSH = 'rounded-none border-0 border-t';
/** Goes last in `cn`, which drops a line height set before a text size. */
const PROSE = 'leading-[1.55] whitespace-pre-wrap [overflow-wrap:anywhere]';

/** A collapsed section. Its body renders only once opened, so a long history never highlights code nobody reads. */
function Fold({
  summary,
  summaryClass,
  className,
  children,
}: {
  readonly summary: ReactNode;
  readonly summaryClass?: string;
  readonly className?: string;
  readonly children: ReactNode;
}) {
  const [open, setOpen] = useState(false);
  return (
    <details className={className} onToggle={(event) => setOpen(event.currentTarget.open)}>
      <summary className={cn('cursor-pointer text-[13px] text-[var(--muted)]', summaryClass)}>{summary}</summary>
      {open && children}
    </details>
  );
}

function Json({ value, label, className }: { readonly value: JsonValue; readonly label?: string; readonly className?: string }) {
  return (
    <CodeBlock
      code={JSON.stringify(value, null, 2)}
      language="json"
      label={label}
      copyable
      className={cn('mt-1.5 rounded-[2px]', className)}
    />
  );
}

/** What a tool was sent or returned. Anything longer than a glance starts collapsed. */
function Payload({ value, noun }: { readonly value: JsonValue; readonly noun: 'arguments' | 'response' }) {
  const plain = typeof value === 'string' && value !== '';
  const text = plain ? value : JSON.stringify(value, null, 2);
  const lines = text.split('\n').length;
  const body = plain ? (
    <p className={cn('m-0 border-t border-[var(--border)] px-2.5 py-2 font-mono text-[13px]', PROSE)}>{text}</p>
  ) : (
    <CodeBlock code={text} language="json" copyable className={FLUSH} />
  );
  // Plain text wraps, so a single long line can fill the inspector too.
  if (lines <= 8 && !(plain && text.length > 600)) return body;
  const size = lines > 8 ? `${fmtNumber(lines)} lines` : `${fmtNumber(text.length)} characters`;
  return (
    <Fold summary={`Show full ${noun} (${size})`} summaryClass="border-t border-[var(--border)] px-2.5 py-1.5">
      {body}
    </Fold>
  );
}

function ToolBlock({ part }: { readonly part: Extract<MessagePart, { kind: 'call' | 'response' }> }) {
  const call = part.kind === 'call';
  const failed = !call && part.failed;
  return (
    <div
      className={cn(
        'mt-1.5 min-w-0 overflow-hidden rounded-[2px] border border-l-[2px] border-[var(--border)]',
        call ? 'border-l-[var(--declare)] bg-[var(--surface-2)]' : 'border-l-[var(--service-2)] bg-[var(--code-bg)]',
        failed && 'border-l-[var(--danger)]',
      )}
    >
      <div className="flex flex-wrap items-center gap-x-2 gap-y-0.5 px-2.5 py-1.5 text-[12px] text-[var(--muted)]">
        {call && <Terminal size={13} aria-hidden="true" className="shrink-0 text-[var(--declare)]" />}
        {part.name && (
          <span className="font-mono text-[13px] font-semibold text-[var(--text)] [overflow-wrap:anywhere]">{part.name}</span>
        )}
        {part.id && <span className="font-mono [overflow-wrap:anywhere]">{part.id}</span>}
        <span className="ml-auto whitespace-nowrap">
          {call ? 'Tool call' : 'Tool response'}
          {failed && <span className="text-[var(--danger-text)]"> · Error</span>}
        </span>
      </div>
      {part.payload !== undefined && <Payload value={part.payload} noun={call ? 'arguments' : 'response'} />}
      {part.rest && <Json value={part.rest} label="Other recorded fields" className={cn('mt-0', FLUSH)} />}
    </div>
  );
}

function Part({ part, toolNames }: { readonly part: JsonValue; readonly toolNames: ReadonlyMap<string, string> }) {
  const read = readPart(part, toolNames);
  switch (read.kind) {
    case 'text':
      return (
        <>
          <p className={cn('m-0 mt-1 text-[14px]', PROSE)}>{read.text}</p>
          {read.rest && <Json value={read.rest} label="Other recorded fields" />}
        </>
      );
    case 'reasoning':
      return (
        <Fold summary="Reasoning" className="mt-1">
          <div className="mt-1 border-l-2 border-[var(--border)] pl-3 text-[13px] text-[var(--muted)]">
            <p className={cn('m-0', PROSE)}>{read.text}</p>
            {read.rest && <Json value={read.rest} label="Other recorded fields" />}
          </div>
        </Fold>
      );
    case 'call':
    case 'response':
      return <ToolBlock part={read} />;
    case 'other':
      return <Json value={read.value} />;
  }
}

/** Turns in recorded order. The first `hidden` are left out; the rest keep their keys, so opened parts stay open. */
function Messages({
  messages,
  toolNames,
  hidden = 0,
}: {
  readonly messages: readonly Message[];
  readonly toolNames: ReadonlyMap<string, string>;
  readonly hidden?: number;
}) {
  return messages.map(
    ({ role, finishReason, parts }, index) =>
      index >= hidden && (
        <div key={index} className={cn('min-w-0', index > 0 && 'mt-2.5 border-t border-[var(--border-soft)] pt-2.5')}>
          {role && (
            <div className="flex flex-wrap items-baseline justify-between gap-x-3 text-[12px] font-medium text-[var(--muted)]">
              <span>{fmtCode(role)}</span>
              {finishReason && <span className="font-mono font-normal [overflow-wrap:anywhere]">{finishReason}</span>}
            </div>
          )}
          {parts.map((part, at) => (
            <Part key={at} part={part} toolNames={toolNames} />
          ))}
        </div>
      ),
  );
}

/** How much the system instructions say, as a hint of what their collapsed section holds. */
function characters(messages: readonly Message[]): number {
  let total = 0;
  for (const part of messages.flatMap(({ parts }) => parts)) {
    const read = readPart(part, new Map());
    total += ('text' in read ? read.text : JSON.stringify(part)).length;
  }
  return total;
}

function ToolDefinitions({ tools }: { readonly tools: readonly ToolDefinition[] }) {
  return (
    <Fold summary={`Tool definitions (${tools.length})`} className="mb-2.5">
      <ul className="m-0 mt-1.5 list-none border-l-2 border-[var(--border)] p-0 pl-3">
        {tools.map(({ name, description, parameters }, index) => (
          <li key={index} className={cn('min-w-0', index > 0 && 'mt-2 border-t border-[var(--border-soft)] pt-2')}>
            <div className="font-mono text-[13px] font-semibold [overflow-wrap:anywhere]">{name}</div>
            {description && <p className={cn('m-0 mt-0.5 text-[13px] text-[var(--muted)]', PROSE)}>{description}</p>}
            {parameters !== undefined && (
              <Fold summary="Schema" summaryClass="text-[12px]" className="mt-0.5">
                <Json value={parameters} />
              </Fold>
            )}
          </li>
        ))}
      </ul>
    </Fold>
  );
}

/** A longer input than this opens on its most recent turns. */
const UNFOLDED_TURNS = 4;
const RECENT_TURNS = 3;

/** A model call's recorded input, with its earlier turns one click away, and its output. */
export function Conversation({
  system,
  tools,
  input,
  output,
  below,
}: Pick<Detail, 'system' | 'tools' | 'input' | 'output'> & { readonly below: boolean }) {
  const [showAll, setShowAll] = useState(false);
  const toolNames = toolCallNames([...input, ...output]);
  const earlier = input.length > UNFOLDED_TURNS ? input.length - RECENT_TURNS : 0;
  return (
    <Reading below={below}>
      {system.length + tools.length + input.length > 0 && (
        <section>
          <h3 className={H3}>Input</h3>
          {system.length > 0 && (
            <Fold
              className="mb-2.5"
              summary={
                <>
                  System instructions <span className="text-[12px]">· {fmtNumber(characters(system))} characters</span>
                </>
              }
            >
              <div className="mt-1.5">
                <Messages messages={system} toolNames={toolNames} />
              </div>
            </Fold>
          )}
          {tools.length > 0 && <ToolDefinitions tools={tools} />}
          {earlier > 0 && (
            <Button
              type="button"
              size="xs"
              aria-expanded={showAll}
              onClick={() => setShowAll(!showAll)}
              className="mb-2.5 w-full rounded-[2px] text-[var(--muted)]"
            >
              {showAll ? 'Hide earlier turns' : `Show ${earlier} earlier turns`}
            </Button>
          )}
          <Messages messages={input} toolNames={toolNames} hidden={showAll ? 0 : earlier} />
        </section>
      )}
      {output.length > 0 && (
        <section>
          <h3 className={H3}>Output</h3>
          <Messages messages={output} toolNames={toolNames} />
        </section>
      )}
    </Reading>
  );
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
    tools: readToolDefinitions(attributes['gen_ai.tool.definitions']),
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
  const { system, tools, input, output } = detail;
  if (system.length + input.length + output.length > 0) {
    return (
      <>
        <div className="mt-3.5 empty:hidden">
          <Failure summary={summary} detail={detail} />
        </div>
        <Conversation system={system} tools={tools} input={input} output={output} below={below} />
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

/** The dockable panel beside or under a trace, naming its span above the fields the caller shows. */
export function InspectorFrame({
  summary,
  kind,
  layout,
  share,
  onFlipDock,
  children,
}: {
  readonly summary: TraceSpanSummary | undefined;
  /** What to call the span, instead of its recorded kind. */
  readonly kind?: string;
  readonly layout: Dock | 'stacked';
  /** Percent of the work area this takes while docked. */
  readonly share: number;
  readonly onFlipDock: () => void;
  readonly children: ReactNode;
}) {
  const below = layout === 'bottom';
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
        <SpanHeader summary={summary} kind={kind ?? spanKind(summary)} color={serviceColor(summary.service_name)} below={below} actions={actions} />
      ) : (
        <div className="flex min-h-[44px] items-center px-[19px] pt-2 text-[14px] font-semibold">
          Span
          {actions}
        </div>
      )}
      {children}
    </aside>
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

  return (
    <InspectorFrame summary={summary} layout={layout} share={share} onFlipDock={onFlipDock}>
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
                      {/* Keyed, so what was opened on one span is not open on the next. */}
                      <Overview
                        key={record.summary.span_id}
                        summary={record.summary}
                        detail={read}
                        below={below}
                        timeZone={timeZone}
                      />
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
    </InspectorFrame>
  );
}

/** Stacked lines beside the plot; one compact row under it. */
function SpanHeader({
  summary,
  kind,
  color,
  below,
  actions,
}: {
  readonly summary: TraceSpanSummary;
  readonly kind: string;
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
      <span>{kind}</span>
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
        <ProblemNotice problem={shownProblem(spanDetail.error)} />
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
