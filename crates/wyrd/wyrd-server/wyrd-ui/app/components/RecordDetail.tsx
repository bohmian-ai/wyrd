import { useState, useMemo } from 'react';
import { Link } from 'react-router';
import { CARD_KINDS, cellText, type CardRef, type RecordDetailProps } from 'wyrd-ai-ui/loaders';
import { fmtDuration } from 'wyrd-ai-ui/format';
import { columnIndex, numeric } from 'wyrd-ai-ui/plot';
import { Copy, Check, Search, ChevronRight, ChevronDown } from 'lucide-react';
import type { ReactNode } from 'react';
import { Badge, cn } from './ui/primitives';

const MESSAGES_KEYS = ['gen_ai.system_instructions', 'gen_ai.input.messages', 'gen_ai.output.messages'] as const;

const SPAN_KIND_LABELS: Record<number, string> = {
  0: 'UNSPECIFIED',
  1: 'INTERNAL',
  2: 'SERVER',
  3: 'CLIENT',
  4: 'PRODUCER',
  5: 'CONSUMER',
};

const STATUS_CODE_LABELS: Record<number, { label: string; tone: 'neutral' | 'ok' | 'danger' }> = {
  0: { label: 'UNSET', tone: 'neutral' },
  1: { label: 'OK', tone: 'ok' },
  2: { label: 'ERROR', tone: 'danger' },
};

interface MessagePart {
  readonly text: string;
  readonly mono: boolean;
}
interface MessageBlock {
  readonly label: string;
  readonly parts: readonly MessagePart[];
}

function asJson(value: unknown): string {
  return typeof value === 'string' ? value : JSON.stringify(value, null, 2);
}

function tryParseJson(value: unknown): unknown {
  if (typeof value !== 'string') return value;
  const trimmed = value.trim();
  if (!(trimmed.startsWith('{') || trimmed.startsWith('['))) return value;
  try {
    return JSON.parse(trimmed);
  } catch {
    return value;
  }
}

function parsePart(value: unknown): MessagePart {
  const each = value as { type?: unknown; content?: unknown; arguments?: unknown; response?: unknown; result?: unknown };
  if (each && typeof each === 'object' && each.type === 'text' && typeof each.content === 'string') {
    return { text: each.content, mono: false };
  }
  const payload = each?.arguments ?? each?.response ?? each?.result;
  return { text: asJson(payload === undefined ? value : payload), mono: true };
}

function parseMessageBlocks(key: string, recorded: unknown): MessageBlock[] {
  const value = tryParseJson(recorded);
  if (!Array.isArray(value)) return [{ label: key, parts: [{ text: asJson(value), mono: typeof value !== 'string' }] }];
  if (key === 'gen_ai.system_instructions') return [{ label: 'system instructions', parts: value.map(parsePart) }];
  return value.map((message) => {
    const { role, parts, content } = (message ?? {}) as { role?: unknown; parts?: unknown; content?: unknown };
    const call = Array.isArray(parts)
      ? parts.find((each) => each?.type === 'tool_call' && typeof each.name === 'string')
      : undefined;
    const label = `${typeof role === 'string' ? role : key}${call ? ` · ${call.name}` : ''}`;
    if (Array.isArray(parts)) return { label, parts: parts.map(parsePart) };
    if (typeof content === 'string') return { label, parts: [{ text: content, mono: false }] };
    return { label, parts: [{ text: asJson(message), mono: true }] };
  });
}

function parseObject(val: unknown): Record<string, unknown> {
  if (!val) return {};
  const parsed = tryParseJson(val);
  return parsed && typeof parsed === 'object' && !Array.isArray(parsed) ? (parsed as Record<string, unknown>) : {};
}

/** Lightweight collapsible JSON tree (Logfire pattern) using Wyrd palette tokens. */
export function JsonNode({ value, depth = 0 }: { value: unknown; depth?: number }) {
  const [open, setOpen] = useState(depth < 1);
  if (value === null) return <span className="text-[var(--muted)]">null</span>;
  if (typeof value === 'boolean') return <span className="text-[var(--declare)]">{String(value)}</span>;
  if (typeof value === 'number') return <span className="text-[var(--warn-text)]">{String(value)}</span>;
  if (typeof value === 'string') return <span className="text-[var(--observe-text)] break-all">&quot;{value}&quot;</span>;
  if (Array.isArray(value)) {
    if (value.length === 0) return <span className="text-[var(--muted)]">[]</span>;
    return (
      <span>
        <button
          type="button"
          onClick={() => setOpen((o) => !o)}
          className="inline-flex items-center gap-0.5 border-0 bg-transparent p-0 font-mono text-[11.5px] text-[var(--muted)] hover:text-[var(--text)] cursor-pointer"
        >
          {open ? <ChevronDown className="h-3 w-3" /> : <ChevronRight className="h-3 w-3" />}
          <span>[ {value.length} items</span>
          {!open && <span> ]</span>}
        </button>
        {open && (
          <div className="ml-3.5 border-l border-[var(--border-soft)] pl-2 space-y-0.5">
            {value.slice(0, 30).map((item, i) => (
              <div key={i}>
                <span className="mr-1.5 text-[var(--muted)]">{i}:</span>
                <JsonNode value={item} depth={depth + 1} />
              </div>
            ))}
            {value.length > 30 && <div className="text-[var(--muted)]">… {value.length - 30} more</div>}
          </div>
        )}
      </span>
    );
  }
  if (typeof value === 'object') {
    const entries = Object.entries(value as Record<string, unknown>);
    if (entries.length === 0) return <span className="text-[var(--muted)]">{'{}'}</span>;
    return (
      <span>
        <button
          type="button"
          onClick={() => setOpen((o) => !o)}
          className="inline-flex items-center gap-0.5 border-0 bg-transparent p-0 font-mono text-[11.5px] text-[var(--muted)] hover:text-[var(--text)] cursor-pointer"
        >
          {open ? <ChevronDown className="h-3 w-3" /> : <ChevronRight className="h-3 w-3" />}
          <span>{'{'} {entries.length} keys</span>
          {!open && <span> {'}'}</span>}
        </button>
        {open && (
          <div className="ml-3.5 border-l border-[var(--border-soft)] pl-2 space-y-0.5">
            {entries.slice(0, 40).map(([k, v]) => (
              <div key={k}>
                <span className="mr-1.5 text-[var(--declare)]">&quot;{k}&quot;:</span>
                <JsonNode value={v} depth={depth + 1} />
              </div>
            ))}
          </div>
        )}
      </span>
    );
  }
  return <span>{String(value)}</span>;
}

export interface AncestorHop {
  spanId: string;
  name: string;
}

/** The host's destinations for a span's recorded relationships. */
export interface ThreadLinks {
  /** An exact Card's detail page. */
  card(ref: CardRef): string;
  /** One span of a trace in Observe, with the Service the relationship itself names, if any. */
  span(traceId: string, spanId: string, service?: string): string;
}

interface LiveRecordDetailProps {
  record: RecordDetailProps;
  ancestors?: AncestorHop[];
  onSelectSpan?: (spanId: string) => void;
  onFilterAction?: (action: 'include' | 'exclude' | 'logs' | 'trace', value: string) => void;
  links?: ThreadLinks;
}

/** One relationship of the Thread: its role, the exact record it reaches and that record's product. */
interface Strand {
  readonly role: 'Declared' | 'Observed' | 'Called' | 'Judged' | 'Retained';
  readonly product: string;
  readonly label?: string;
  readonly href?: string;
  /** A span of this same trace: following it selects the span in place, as a row does. */
  readonly span?: string;
}

const PRODUCTS = { Declared: 'Cards', Observed: 'Observe', Called: 'Gateway', Judged: 'Verify', Retained: 'Bifrost' } as const;
const missing = (role: Strand['role']): Strand => ({ role, product: PRODUCTS[role] });
const hex = (value: unknown, length: number): value is string => typeof value === 'string' && value.length === length && /^[0-9a-f]+$/i.test(value);
const isKind = (value: unknown): value is CardRef['kind'] => CARD_KINDS.some((kind) => kind === value);
const filled = (value: unknown): value is string => typeof value === 'string' && value !== '';

/**
 * The span's recorded relationships, in Thread order. Declared is the exact subject Card the row
 * names in `subject_kind`, `subject_name` and `subject_version`; Observed is each `links[]` entry
 * with a full trace and span ID other than the row's own. The spans schema has no typed Called,
 * Judged or Retained target, so those are always missing. Undefined when nothing resolves.
 */
function threadOf(at: (name: string) => unknown, links: ThreadLinks): Strand[] | undefined {
  const [kind, name, version] = [at('subject_kind'), at('subject_name'), at('subject_version')];
  const declared: Strand | undefined =
    isKind(kind) && filled(name) && filled(version)
      ? { role: 'Declared', product: PRODUCTS.Declared, label: `${name} @ ${version}`, href: links.card({ kind, name, version }) }
      : undefined;
  const recorded = tryParseJson(at('links'));
  const observed = (Array.isArray(recorded) ? recorded : []).flatMap((link): Strand[] => {
    const { trace_id: traceId, span_id: spanId, attributes } = (link ?? {}) as { trace_id?: unknown; span_id?: unknown; attributes?: unknown };
    if (!hex(traceId, 32) || !hex(spanId, 16) || (traceId === at('trace_id') && spanId === at('span_id'))) return [];
    const service = parseObject(attributes)['service.name'];
    const named = filled(service) ? service : undefined;
    return [
      {
        role: 'Observed',
        product: PRODUCTS.Observed,
        label: `${named ? `${named} · ` : ''}span ${spanId}`,
        href: links.span(traceId, spanId, named),
        ...(traceId === at('trace_id') ? { span: spanId } : {}),
      },
    ];
  });
  if (!declared && observed.length === 0) return undefined;
  return [declared ?? missing('Declared'), ...(observed.length ? observed : [missing('Observed')]), missing('Called'), missing('Judged'), missing('Retained')];
}

const GLYPH: Record<Strand['role'], string> = {
  Declared: 'rounded-[1px] border-[1.5px] border-[var(--declare)]',
  Observed: 'rounded-full bg-[var(--observe)]',
  Called: 'rounded-full bg-[var(--observe)]',
  Judged: 'rotate-45 scale-[0.86] bg-[var(--muted)]',
  Retained: 'rotate-45 scale-[0.86] bg-[var(--observe)]',
};

/** The cross-product relationship list: a recorded relationship links to its exact record; a missing one does not. */
function Thread({ strands, onSelectSpan }: { strands: readonly Strand[]; onSelectSpan?: (spanId: string) => void }) {
  const line = 'grid h-[30px] grid-cols-[16px_62px_minmax(0,1fr)_auto] items-center gap-2 rounded-[2px] px-1.5 text-[12.5px]';
  return (
    <section aria-label="Wyrd lineage" className="flex flex-col gap-1">
      <h4 className={H4}>Wyrd lineage</h4>
      <ol aria-label="Thread" className="m-0 grid list-none p-0">
        {strands.map((strand, index) => {
          const body = (
            <>
              <i aria-hidden="true" className={cn('ml-[3.5px] h-[9px] w-[9px]', strand.href ? GLYPH[strand.role] : 'rounded-full border-[1.5px] border-dashed border-[var(--muted)]')} />
              <span className="text-[11.5px] text-[var(--muted)]">{strand.role}</span>
              <span className={cn('min-w-0 truncate', strand.href ? 'text-[var(--text)]' : 'text-[var(--muted)]')} title={strand.label}>
                {strand.label ?? 'not recorded'}
              </span>
              <span className="text-[11px] text-[var(--muted)]">
                {strand.product}
                {strand.href ? ' ↗' : ''}
              </span>
            </>
          );
          return (
            <li key={`${strand.role}:${index}`} data-role={strand.role} data-missing={strand.href ? undefined : ''}>
              {strand.href ? (
                <Link
                  to={strand.href}
                  onClick={(event) => {
                    // A plain click on a span of this trace selects it through the host; a modified click still opens the link.
                    if (!strand.span || !onSelectSpan || event.button !== 0 || event.metaKey || event.ctrlKey || event.shiftKey || event.altKey) return;
                    event.preventDefault();
                    onSelectSpan(strand.span);
                  }}
                  className={cn(line, 'no-underline hover:bg-[var(--surface-hover)]')}
                >
                  {body}
                </Link>
              ) : (
                <div className={line}>{body}</div>
              )}
            </li>
          );
        })}
      </ol>
    </section>
  );
}

const H4 = 'm-0 mt-1 font-mono text-[11px] font-normal uppercase tracking-[0.06em] text-[var(--muted)]';
const ACTION =
  'h-7 rounded-[2px] border border-[var(--border)] bg-[var(--surface)] px-2.5 text-[12px] hover:bg-[var(--surface-hover)] cursor-pointer';
/** A multi-line value keeps its lines: no wrapping, both scrollbars, capped height. */
const LINES =
  'm-0 max-h-[320px] overflow-auto whitespace-pre rounded-[2px] border border-[var(--border)] bg-[var(--code-bg)] p-2.5 font-mono text-[12px] leading-[1.5] text-[var(--code-text)]';

function Empty({ title, detail }: { title: string; detail?: string }) {
  return (
    <div className="py-3 font-mono text-[12px] text-[var(--muted)]">
      <p className="m-0 text-[var(--text)]">{title}</p>
      {detail && <p className="m-0 mt-0.5 text-[11px]">{detail}</p>}
    </div>
  );
}

/** Borderless key/value list: keys take what they need up to 40%; a multi-line value spans the full width. */
function AttributeList({ entries, tree = false }: { entries: readonly (readonly [string, unknown])[]; tree?: boolean }) {
  if (entries.length === 0) return <Empty title="No attributes recorded" detail="Recorded in the attributes column." />;
  return (
    <dl className="m-0 grid grid-cols-[fit-content(40%)_minmax(0,1fr)] gap-x-3.5 gap-y-1.5 font-mono text-[12px]">
      {entries.map(([key, value]) => {
        if (typeof value === 'string' && value.includes('\n')) {
          return (
            <div key={key} className="col-span-full grid gap-1.5">
              <dt className="text-[var(--muted)] [overflow-wrap:anywhere]">{key}</dt>
              <dd className="m-0 min-w-0">
                <pre className={LINES}>{value}</pre>
              </dd>
            </div>
          );
        }
        const parsed = tree ? tryParseJson(value) : value;
        return (
          <div key={key} className="contents">
            <dt className="text-[var(--muted)] [overflow-wrap:anywhere]">{key}</dt>
            <dd className="m-0 min-w-0 whitespace-pre-wrap [overflow-wrap:anywhere]">
              {tree && parsed !== null && typeof parsed === 'object' ? <JsonNode value={parsed} /> : asJson(value)}
            </dd>
          </div>
        );
      })}
    </dl>
  );
}

function Messages({ blocks }: { blocks: readonly MessageBlock[] }) {
  return (
    <div className="flex min-w-0 flex-col gap-2">
      {blocks.map((block, index) => (
        <div key={index} className="flex flex-col gap-2">
          <h4 className={H4}>{block.label}</h4>
          {block.parts.map((each, position) => (
            <div
              key={position}
              className={cn(
                'border border-[var(--border)] px-3 py-2.5 whitespace-pre-wrap [overflow-wrap:anywhere]',
                each.mono ? 'font-mono text-[12px] leading-[1.5]' : 'text-[13px] leading-[1.5]'
              )}
            >
              {each.text}
            </div>
          ))}
        </div>
      ))}
    </div>
  );
}

/** The whole record as JSON: mounted only while Raw is shown, and serialized once per record. */
function Raw({
  data,
  row,
  className,
}: {
  data: { readonly columns: readonly { readonly name: string }[] };
  row: readonly unknown[];
  className?: string;
}) {
  const text = useMemo(
    () => JSON.stringify(Object.fromEntries(data.columns.map((c, i) => [c.name, row[i] ?? null])), null, 2),
    [data, row]
  );
  return <pre className={cn(LINES, className)}>{text}</pre>;
}

function Section({ title, children }: { title: string; children: ReactNode }) {
  return (
    <details open className="group">
      <summary className="mb-2 cursor-pointer list-none font-mono text-[11px] uppercase tracking-[0.06em] text-[var(--muted)] hover:text-[var(--text)]">
        <span className="mr-1 inline-block group-open:rotate-90">▸</span>
        {title}
      </summary>
      {children}
    </details>
  );
}

/**
 * One stored span or log record, whole.
 *
 * A log record follows `RecordDetail.svelte`: severity, ids, a one-line exception note, the body,
 * a borderless attribute list and Raw. A span adds a sticky header with its path, counted tabs and
 * a pinned action footer; it fills its pane and scrolls only its tab body.
 */
export function LiveRecordDetail({ record, ancestors = [], onSelectSpan, onFilterAction, links }: LiveRecordDetailProps) {
  const isLog = 'log' in record.input;
  const data = record.result.state === 'populated' ? record.result.data : undefined;
  const row = data?.rows[0];
  const at = (name: string) => (data && row && columnIndex(data, name) >= 0 ? row[columnIndex(data, name)] : undefined);

  const attributes = useMemo(() => parseObject(at('attributes')), [data, row]);
  const resource = useMemo(() => parseObject(at('resource_attributes') ?? at('resource')), [data, row]);
  const blocksOf = (keys: readonly string[]) =>
    keys.filter((k) => attributes[k] !== undefined).flatMap((k) => parseMessageBlocks(k, attributes[k]));
  const input = useMemo(() => blocksOf(['gen_ai.system_instructions', 'gen_ai.input.messages']), [attributes]);
  const output = useMemo(() => blocksOf(['gen_ai.output.messages']), [attributes]);
  const events = useMemo(() => {
    const raw = tryParseJson(at('events'));
    return Array.isArray(raw) ? raw : [];
  }, [data, row]);

  const [tab, setTab] = useState<'main' | 'Attributes' | 'Events' | 'Exception' | 'Raw'>('main');
  const [attrFilter, setAttrFilter] = useState('');
  const [copied, setCopied] = useState(false);
  const [rawOpen, setRawOpen] = useState(false);

  if (record.result.state === 'loading') return <Empty title={isLog ? 'Loading log record' : 'Loading span'} />;
  if (record.result.state === 'empty') return <Empty title={record.result.reason} />;
  if (record.result.state === 'error' || record.result.state === 'denied') {
    return <p className="m-0 py-3 font-mono text-[12px] text-[var(--danger-text)]">{record.result.problem.title}</p>;
  }
  if (!data || !row) return null;

  const present = (name: string) => at(name) !== null && at(name) !== undefined;
  const text = (name: string) => (present(name) ? String(at(name)) : undefined);
  const traceId = text('trace_id');
  const spanId = text('span_id');
  const service = text('service_name');
  const headline = [at('exception_type'), at('exception_message')].filter((v) => v !== null && v !== undefined && v !== '').join(': ');
  const instantColumn = isLog ? 'time_unix_nano' : 'start_time_unix_nano';
  const instant = at(instantColumn);
  const filterTarget = text(isLog ? 'service_name' : 'name');

  const meta = (
    <p className="m-0 flex flex-wrap gap-x-2.5 gap-y-0.5 font-mono text-[11px] text-[var(--muted)] [overflow-wrap:anywhere]">
      {traceId && <span>trace {traceId}</span>}
      {isLog && spanId && <span>span {spanId}</span>}
      {!isLog && present('duration_nano') && <span>{fmtDuration(Math.round(numeric(at('duration_nano')) / 1e6))}</span>}
      {service && <span>{service}</span>}
      <time dateTime={String(instant)} title={String(instant)}>
        {cellText(instantColumn, instant)} UTC
      </time>
    </p>
  );
  const exceptionNote = headline ? (
    <p
      role="note"
      className="m-0 border border-[color-mix(in_srgb,var(--danger)_40%,var(--border))] bg-[var(--danger-soft)] px-2.5 py-2 font-mono text-[12px] text-[var(--danger-text)] [overflow-wrap:anywhere]"
    >
      {headline}
    </p>
  ) : null;
  const actions = onFilterAction && (
    <>
      {filterTarget && (
        <>
          <button type="button" onClick={() => onFilterAction('include', filterTarget)} className={cn(ACTION, 'text-[var(--text)]')}>
            Filter = {filterTarget}
          </button>
          <button type="button" onClick={() => onFilterAction('exclude', filterTarget)} className={cn(ACTION, 'text-[var(--text)]')}>
            Exclude
          </button>
        </>
      )}
      {!isLog && spanId && (
        <button type="button" onClick={() => onFilterAction('logs', spanId)} className={cn(ACTION, 'text-[var(--declare)]')}>
          Logs for this span
        </button>
      )}
      {isLog && traceId && (
        <button type="button" onClick={() => onFilterAction('trace', traceId)} className={cn(ACTION, 'text-[var(--declare)]')}>
          Open trace ↗
        </button>
      )}
    </>
  );

  if (isLog) {
    const severity = present('severity_number') ? numeric(at('severity_number')) : 0;
    return (
      <article className="flex min-w-0 flex-col gap-2.5 text-[var(--text)]">
        <header className="flex flex-wrap items-center gap-x-2.5 gap-y-1.5">
          <h3
            className={cn(
              'm-0 font-mono text-[13px] leading-[1.3] font-normal',
              severity >= 17 ? 'text-[var(--danger-text)]' : severity >= 13 ? 'text-[var(--warn-text)]' : undefined
            )}
          >
            {cellText('severity_text', at('severity_text'))}
          </h3>
          {meta}
        </header>
        {exceptionNote}
        {present('body') ? (
          <pre className="m-0 border border-[var(--border)] bg-[var(--bg)] p-2.5 font-mono text-[13px] leading-[1.5] whitespace-pre-wrap text-[var(--text)] [overflow-wrap:anywhere]">
            {asJson(at('body'))}
          </pre>
        ) : (
          <Empty title="No body recorded" detail="Recorded in the body column." />
        )}
        <h4 className={H4}>Attributes</h4>
        <AttributeList entries={Object.entries(attributes)} />
        <details onToggle={(event) => setRawOpen(event.currentTarget.open)}>
          <summary className="cursor-pointer font-mono text-[11px] uppercase tracking-[0.06em] text-[var(--muted)]">Raw</summary>
          {rawOpen && <Raw data={data} row={row} className="mt-2 max-h-[480px]" />}
        </details>
        {actions && <div className="flex flex-wrap gap-1.5">{actions}</div>}
      </article>
    );
  }

  const erring = present('status_code') && numeric(at('status_code')) === 2;
  const kind = present('kind') ? (SPAN_KIND_LABELS[numeric(at('kind'))] ?? String(at('kind'))) : undefined;
  const status = present('status_code') ? STATUS_CODE_LABELS[numeric(at('status_code'))] : undefined;
  const model = attributes['gen_ai.response.model'] ?? attributes['gen_ai.request.model'];
  const tiles = (
    [
      ['Model', model],
      ['Input tokens', attributes['gen_ai.usage.input_tokens']],
      ['Output tokens', attributes['gen_ai.usage.output_tokens']],
    ] as const
  ).filter(([, value]) => value !== undefined && value !== null);
  const messageCount = input.length + output.length;
  const plain = (key: string) => (attributes[key] === undefined ? undefined : asJson(attributes[key]));
  const [inputValue, outputValue] = [plain('input.value'), plain('output.value')];
  const shownElsewhere = new Set<string>([...MESSAGES_KEYS, 'input.value', 'output.value']);
  const rest = Object.entries(attributes).filter(([k]) => !shownElsewhere.has(k));
  // Read from the returned row before any display filtering; attributes never become destinations.
  const thread = links && threadOf(at, links);
  const exception = (['exception_type', 'exception_message', 'exception_stacktrace'] as const).filter(present);
  const query = attrFilter.trim().toLowerCase();
  const filtered = Object.entries(attributes).filter(
    ([k, v]) => !query || k.toLowerCase().includes(query) || asJson(v).toLowerCase().includes(query)
  );

  const tabs = [
    { id: 'main', label: messageCount ? 'Messages' : 'Overview', count: messageCount },
    { id: 'Attributes', label: 'Attributes', count: Object.keys(attributes).length },
    { id: 'Events', label: 'Events', count: events.length },
    { id: 'Exception', label: 'Exception', count: 0 },
    { id: 'Raw', label: 'Raw', count: 0 },
  ] as const;

  return (
    <article className="flex h-full min-h-0 min-w-0 flex-col text-[var(--text)]">
      <header className="flex shrink-0 flex-col gap-1.5 px-4 pt-3 pb-2.5">
        {ancestors.length > 0 && onSelectSpan && (
          <nav aria-label="Span path" className="flex flex-wrap items-center gap-1 font-mono text-[11px] text-[var(--muted)]">
            {ancestors.map((hop) => (
              <span key={hop.spanId} className="inline-flex items-center gap-1">
                <button
                  type="button"
                  onClick={() => onSelectSpan(hop.spanId)}
                  title={hop.name}
                  className="max-w-[160px] truncate rounded-[2px] border border-[var(--border)] bg-transparent px-1.5 py-px font-mono text-[11px] text-[var(--muted)] hover:border-[var(--declare)] hover:text-[var(--text)] cursor-pointer"
                >
                  {hop.name}
                </button>
                <span aria-hidden="true">›</span>
              </span>
            ))}
          </nav>
        )}
        <div className="flex flex-wrap items-center gap-1.5">
          <h3 className={cn('m-0 font-mono text-[13px] leading-[1.3] font-semibold [overflow-wrap:anywhere]', erring && 'text-[var(--danger-text)]')}>
            {String(at('name'))}
          </h3>
          {kind && <Badge tone="neutral">{kind}</Badge>}
          {status && <Badge tone={status.tone}>{status.label}</Badge>}
        </div>
        {spanId && (
          <p className="m-0 flex items-center gap-1.5 font-mono text-[11px] text-[var(--muted)]">
            <span>span {spanId}</span>
            <button
              type="button"
              aria-label="Copy span id"
              onClick={() => {
                navigator.clipboard?.writeText(spanId).catch(() => {});
                setCopied(true);
                setTimeout(() => setCopied(false), 1200);
              }}
              className="inline-flex border-0 bg-transparent p-0 text-[var(--muted)] hover:text-[var(--text)] cursor-pointer"
            >
              {copied ? <Check className="h-3 w-3 text-[var(--ok-text)]" /> : <Copy className="h-3 w-3" />}
            </button>
          </p>
        )}
        {meta}
      </header>

      <div className="flex shrink-0 flex-wrap border-b border-[var(--border)] px-2" role="tablist" aria-label="Record sections">
        {tabs.map((each) => (
          <button
            key={each.id}
            type="button"
            role="tab"
            aria-selected={tab === each.id}
            onClick={() => setTab(each.id)}
            className={cn(
              'border-0 bg-transparent px-3 py-2 font-mono text-[12px] cursor-pointer',
              tab === each.id ? 'text-[var(--text)] shadow-[inset_0_-2px_0_var(--declare)]' : 'text-[var(--muted)] hover:text-[var(--text)]'
            )}
          >
            {each.label}
            {each.count ? ` ${each.count}` : ''}
          </button>
        ))}
      </div>

      <div className="flex min-h-0 flex-1 flex-col gap-3 overflow-y-auto px-4 py-3" role="tabpanel">
        {tab === 'main' && (
          <>
            {exceptionNote}
            {tiles.length > 0 && (
              <dl className="m-0 flex flex-wrap gap-x-6 gap-y-2">
                {tiles.map(([label, value]) => (
                  <div key={label}>
                    <dt className="font-mono text-[11px] uppercase tracking-[0.06em] text-[var(--muted)]">{label}</dt>
                    <dd className="m-0 font-mono text-[13px] tabular-nums text-[var(--text)]">{String(value)}</dd>
                  </div>
                ))}
              </dl>
            )}
            {(input.length > 0 || inputValue !== undefined) && (
              <Section title="Input">
                {input.length > 0 ? <Messages blocks={input} /> : <pre className={LINES}>{inputValue}</pre>}
              </Section>
            )}
            {(output.length > 0 || outputValue !== undefined) && (
              <Section title="Output">
                {output.length > 0 ? <Messages blocks={output} /> : <pre className={LINES}>{outputValue}</pre>}
              </Section>
            )}
            <h4 className={H4}>Attributes</h4>
            <AttributeList entries={rest} tree />
            {/* The Thread ends the record: it leads out of this span to the records it relates to. */}
            {thread && <Thread strands={thread} onSelectSpan={onSelectSpan} />}
          </>
        )}

        {tab === 'Attributes' && (
          <>
            <div className="flex h-7 shrink-0 items-center gap-2 border border-[var(--border)] px-2.5">
              <Search className="h-3 w-3 text-[var(--muted)]" />
              <input
                value={attrFilter}
                onChange={(e) => setAttrFilter(e.target.value)}
                placeholder="Filter attributes by key or value…"
                className="w-full border-0 bg-transparent font-mono text-[11.5px] text-[var(--text)] placeholder:text-[var(--muted)] focus:outline-none"
              />
            </div>
            <AttributeList entries={filtered} tree />
            {Object.keys(resource).length > 0 && (
              <>
                <h4 className={H4}>Resource</h4>
                <AttributeList entries={Object.entries(resource)} tree />
              </>
            )}
          </>
        )}

        {tab === 'Events' &&
          (events.length === 0 ? (
            <Empty title="No events recorded" detail="Recorded in the events column." />
          ) : (
            <pre className={cn(LINES, 'max-h-none')}>{asJson(events)}</pre>
          ))}

        {tab === 'Exception' &&
          (exception.length === 0 ? (
            <Empty
              title="No exception recorded"
              detail="Recorded in the exception_type, exception_message and exception_stacktrace columns."
            />
          ) : (
            <AttributeList entries={exception.map((name) => [name, String(at(name))] as const)} />
          ))}

        {tab === 'Raw' && <Raw data={data} row={row} className="max-h-none shrink-0" />}
      </div>

      {actions && <footer className="flex shrink-0 flex-wrap gap-1.5 border-t border-[var(--border)] px-4 py-2.5">{actions}</footer>}
    </article>
  );
}
