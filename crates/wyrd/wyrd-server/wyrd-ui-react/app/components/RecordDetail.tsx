import { useState, useMemo } from 'react';
import { cellText, shortId, type RecordDetailProps } from 'wyrd-ai-ui/loaders';
import { fmtDuration } from 'wyrd-ai-ui/format';
import { columnIndex, numeric } from 'wyrd-ai-ui/plot';
import { Copy, Check, Search, ChevronRight, ChevronDown } from 'lucide-react';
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
function JsonNode({ value, depth = 0 }: { value: unknown; depth?: number }) {
  const [open, setOpen] = useState(depth < 1);
  if (value === null) return <span className="text-[var(--muted)]">null</span>;
  if (typeof value === 'boolean') return <span className="text-[var(--declare)]">{String(value)}</span>;
  if (typeof value === 'number') return <span className="text-[var(--warn)]">{String(value)}</span>;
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

interface LiveRecordDetailProps {
  record: RecordDetailProps;
  ancestors?: AncestorHop[];
  onSelectSpan?: (spanId: string) => void;
  onFilterAction?: (action: 'include' | 'exclude' | 'logs' | 'trace', value: string) => void;
}

/**
 * Researched Logfire + OpsML + Wyrd `SpanDetail` / `RecordDetail` component:
 * - Compact metadata pill ribbon + clickable ancestor breadcrumb
 * - Smart default `Overview` tab (general OTEL first-class, progressive `Messages` & `Verification` when present)
 * - Collapsible syntax-highlighted JSON tree for parsed JSON attributes
 * - Searchable `Attributes (N)` + Resource section, `Events (N)`, `Raw`
 * - Sticky action footer (`Filter =`, `Exclude`, `Logs for this span` / `Open trace`)
 */
export function LiveRecordDetail({ record, ancestors = [], onSelectSpan, onFilterAction }: LiveRecordDetailProps) {
  const isLog = 'log' in record.input;
  const data = record.result.state === 'populated' ? record.result.data : undefined;
  const row = data?.rows[0];
  const at = (name: string) => (data && row && columnIndex(data, name) >= 0 ? row[columnIndex(data, name)] : undefined);

  const attributes = useMemo(() => parseObject(at('attributes')), [data, row]);
  const resource = useMemo(() => parseObject(at('resource_attributes') ?? at('resource')), [data, row]);

  const messages = useMemo(
    () => MESSAGES_KEYS.filter((k) => attributes[k] !== undefined).flatMap((k) => parseMessageBlocks(k, attributes[k])),
    [attributes]
  );

  const otherAttrs = useMemo(
    () => Object.entries(attributes).filter(([k]) => !(MESSAGES_KEYS as readonly string[]).includes(k)),
    [attributes]
  );

  const wyrdAttrs = useMemo(() => otherAttrs.filter(([k]) => k.startsWith('wyrd.')), [otherAttrs]);
  const genaiAttrs = useMemo(() => otherAttrs.filter(([k]) => k.startsWith('gen_ai.')), [otherAttrs]);

  const events = useMemo(() => {
    const raw = tryParseJson(at('events'));
    return Array.isArray(raw) ? raw : [];
  }, [data, row]);

  const exceptionFields = useMemo(
    () =>
      (['exception_type', 'exception_message', 'exception_stacktrace'] as const)
        .map((k) => [k, at(k)] as const)
        .filter(([, v]) => v !== null && v !== undefined && v !== ''),
    [data, row]
  );

  const [tab, setTab] = useState<'Overview' | 'Messages' | 'Attributes' | 'Events' | 'Raw'>('Overview');
  const [attrFilter, setAttrFilter] = useState('');
  const [copiedId, setCopiedId] = useState<string | null>(null);

  const copyText = (id: string, text: string) => {
    navigator.clipboard?.writeText(text).catch(() => {});
    setCopiedId(id);
    setTimeout(() => setCopiedId(null), 1200);
  };

  if (record.result.state === 'loading') {
    return <p className="py-4 font-mono text-[12px] text-[var(--muted)]">Loading record…</p>;
  }
  if (record.result.state === 'empty') {
    return <p className="py-4 font-mono text-[12px] text-[var(--muted)]">{record.result.reason}</p>;
  }
  if (record.result.state === 'error' || record.result.state === 'denied') {
    return <p className="py-4 font-mono text-[12px] text-[var(--danger)]">{record.result.problem.title}</p>;
  }
  if (!data || !row) return null;

  const kindNum = at('kind') !== undefined && at('kind') !== null ? numeric(at('kind')) : undefined;
  const kindLabel = kindNum !== undefined ? (SPAN_KIND_LABELS[kindNum] ?? String(kindNum)) : undefined;
  const statusNum = at('status_code') !== undefined && at('status_code') !== null ? numeric(at('status_code')) : undefined;
  const statusMeta = statusNum !== undefined ? (STATUS_CODE_LABELS[statusNum] ?? { label: String(statusNum), tone: 'neutral' as const }) : undefined;

  const durationNano = at('duration_nano');
  const durationMs =
    at('duration_ms') !== undefined && at('duration_ms') !== null
      ? numeric(at('duration_ms'))
      : durationNano !== undefined && durationNano !== null
        ? numeric(durationNano) / 1_000_000
        : undefined;

  const serviceName = at('service_name') ? String(at('service_name')) : undefined;
  const spanName = at('name') ? String(at('name')) : undefined;
  const spanIdStr = at('span_id') ? String(at('span_id')) : undefined;
  const parentSpanIdStr = at('parent_span_id') ? String(at('parent_span_id')) : undefined;
  const traceIdStr = at('trace_id') ? String(at('trace_id')) : undefined;
  const body = at('body');
  const severityText = at('severity_text') ? String(at('severity_text')) : undefined;
  const severityNum = at('severity_number') !== undefined && at('severity_number') !== null ? numeric(at('severity_number')) : undefined;
  const severityTone: 'danger' | 'warn' | 'neutral' =
    severityNum !== undefined && severityNum >= 17 ? 'danger' : severityNum !== undefined && severityNum >= 13 ? 'warn' : 'neutral';

  const instant = at(isLog ? 'time_unix_nano' : 'start_time_unix_nano');
  const model = attributes['gen_ai.request.model'] ?? attributes['gen_ai.response.model'];
  const tokensIn = attributes['gen_ai.usage.input_tokens'];
  const tokensOut = attributes['gen_ai.usage.output_tokens'];

  const filteredAttrs = otherAttrs.filter(([k, v]) => {
    if (!attrFilter.trim()) return true;
    const q = attrFilter.toLowerCase();
    return k.toLowerCase().includes(q) || asJson(v).toLowerCase().includes(q);
  });

  const tabs: Array<{ id: typeof tab; label: string; count?: number }> = [
    { id: 'Overview', label: 'Overview' },
    ...(messages.length > 0 ? [{ id: 'Messages' as const, label: 'Messages', count: messages.length }] : []),
    { id: 'Attributes', label: 'Attributes', count: otherAttrs.length },
    ...(isLog ? [] : [{ id: 'Events' as const, label: 'Events', count: events.length }]),
    { id: 'Raw', label: 'Raw' },
  ];

  const rawObject = Object.fromEntries(data.columns.map((c, i) => [c.name, row[i] ?? null]));
  const filterTarget = isLog ? serviceName : spanName;

  return (
    <article className="flex h-full min-w-0 flex-col text-[var(--text)]">
      {/* Header & Compact Metadata Pill Ribbon (Logfire pattern) */}
      <div className="space-y-2 border-b border-[var(--border)] pb-3">
        {/* Clickable Ancestor Breadcrumb (OpsML pattern) */}
        {ancestors.length > 0 && onSelectSpan && (
          <nav aria-label="Span path" className="flex flex-wrap items-center gap-1 font-mono text-[11px] text-[var(--muted)]">
            {ancestors.map((hop, i) => (
              <span key={hop.spanId} className="inline-flex items-center gap-1">
                {i > 0 && <span>/</span>}
                <button
                  type="button"
                  onClick={() => onSelectSpan(hop.spanId)}
                  className="max-w-[150px] truncate border-0 bg-transparent p-0 font-mono text-[11px] text-[var(--declare)] hover:underline cursor-pointer"
                >
                  {hop.name}
                </button>
              </span>
            ))}
          </nav>
        )}

        <div className="flex flex-wrap items-center gap-1.5">
          {isLog ? (
            <Badge tone={severityTone}>{severityText ?? 'LOG'}</Badge>
          ) : (
            <>
              <h3 className={cn('m-0 font-mono text-[13.5px] font-semibold', statusMeta?.tone === 'danger' && 'text-[var(--danger)]')}>
                {spanName ?? 'Span'}
              </h3>
              {kindLabel && <Badge tone="neutral">{kindLabel}</Badge>}
              {statusMeta && <Badge tone={statusMeta.tone}>{statusMeta.label}</Badge>}
            </>
          )}
          {serviceName && <Badge tone="declare">{serviceName}</Badge>}
          {durationMs !== undefined && (
            <Badge tone="neutral">{fmtDuration(Math.round(durationMs))}</Badge>
          )}
        </div>

        {/* Metadata pill ribbon */}
        <div className="flex flex-wrap items-center gap-1.5 font-mono text-[11px] text-[var(--muted)]">
          {instant !== undefined && (
            <span className="rounded-[2px] border border-[var(--border-soft)] bg-[var(--surface-2)]/60 px-1.5 py-0.5">
              {cellText(isLog ? 'time_unix_nano' : 'start_time_unix_nano', instant)}
            </span>
          )}
          {spanIdStr && (
            <button
              type="button"
              onClick={() => copyText('span_id', spanIdStr)}
              title={`Copy span_id ${spanIdStr}`}
              className="inline-flex items-center gap-1 rounded-[2px] border border-[var(--border-soft)] bg-[var(--surface-2)]/60 px-1.5 py-0.5 font-mono text-[11px] text-[var(--muted)] hover:text-[var(--text)] cursor-pointer"
            >
              <span>span #{shortId(spanIdStr)}</span>
              {copiedId === 'span_id' ? <Check className="h-2.5 w-2.5 text-[var(--ok)]" /> : <Copy className="h-2.5 w-2.5" />}
            </button>
          )}
          {parentSpanIdStr && onSelectSpan && (
            <button
              type="button"
              onClick={() => onSelectSpan(parentSpanIdStr)}
              className="rounded-[2px] border border-[var(--border-soft)] bg-[var(--surface-2)]/60 px-1.5 py-0.5 font-mono text-[11px] text-[var(--declare)] hover:border-[var(--declare)] cursor-pointer"
            >
              parent #{shortId(parentSpanIdStr)} ↑
            </button>
          )}
          {model !== undefined && <Badge tone="observe">{String(model)}</Badge>}
          {(tokensIn !== undefined || tokensOut !== undefined) && (
            <span className="rounded-[2px] border border-[var(--border-soft)] bg-[var(--surface-2)]/60 px-1.5 py-0.5">
              ↗{String(tokensIn ?? '—')} ↙{String(tokensOut ?? '—')} tok
            </span>
          )}
        </div>
      </div>

      {/* Exception Banner */}
      {exceptionFields.length > 0 && (
        <div className="mt-3 rounded-[2px] border border-[var(--danger)]/50 bg-[var(--danger-soft)] px-3 py-2 font-mono text-[12px]">
          <strong className="text-[var(--danger)]">
            {String(at('exception_type') ?? 'Exception')}
            {at('exception_message') ? `: ${String(at('exception_message'))}` : ''}
          </strong>
          {at('exception_stacktrace') ? (
            <pre className="mt-2 m-0 max-h-[160px] overflow-auto whitespace-pre-wrap rounded-[2px] bg-[var(--bg)] p-2 text-[11px] text-[var(--text)]">
              {String(at('exception_stacktrace'))}
            </pre>
          ) : null}
        </div>
      )}

      {/* Tabs Bar */}
      <div className="mt-2 flex flex-wrap items-center gap-1 border-b border-[var(--border)]">
        {tabs.map((t) => (
          <button
            key={t.id}
            type="button"
            onClick={() => setTab(t.id)}
            className={cn(
              'inline-flex items-center gap-1.5 border-0 bg-transparent px-2.5 py-1.5 text-[12.5px] font-medium cursor-pointer transition-colors',
              tab === t.id
                ? 'text-[var(--text)] shadow-[inset_0_-2px_0_var(--declare)]'
                : 'text-[var(--muted)] hover:text-[var(--text)]'
            )}
          >
            <span>{t.label}</span>
            {t.count !== undefined && (
              <span className="font-mono text-[10.5px] text-[var(--muted)]">({t.count})</span>
            )}
          </button>
        ))}
      </div>

      {/* Scrollable Tab Body */}
      <div className="min-h-0 flex-1 overflow-y-auto py-3 space-y-3">
        {tab === 'Overview' && (
          <>
            {/* Log Body */}
            {isLog && body !== undefined && body !== null && (
              <div className="rounded-[2px] border border-[var(--border)] bg-[var(--bg)] p-3">
                <div className="mb-1 font-mono text-[10.5px] uppercase tracking-[0.06em] text-[var(--muted)]">Body</div>
                <pre className="m-0 whitespace-pre-wrap break-words font-mono text-[12px] leading-[1.55] text-[var(--text)]">
                  {asJson(body)}
                </pre>
              </div>
            )}

            {/* Wyrd Verification / Lineage Section (only when wyrd.* attrs exist) */}
            {wyrdAttrs.length > 0 && (
              <div className="overflow-hidden rounded-[2px] border border-[var(--observe)]/40 bg-[var(--surface)]">
                <div className="border-b border-[var(--border-soft)] bg-[var(--observe-soft)]/50 px-3 py-1.5 font-mono text-[10.5px] uppercase tracking-[0.06em] text-[var(--observe-text)]">
                  Wyrd Lineage &amp; Verification
                </div>
                <dl className="m-0 divide-y divide-[var(--border-soft)] font-mono text-[12px]">
                  {wyrdAttrs.map(([k, v]) => (
                    <div key={k} className="grid grid-cols-[minmax(120px,180px)_minmax(0,1fr)] gap-2 px-3 py-1.5">
                      <dt className="truncate text-[var(--muted)]">{k}</dt>
                      <dd className="m-0 break-all text-[var(--text)]">{asJson(v)}</dd>
                    </div>
                  ))}
                </dl>
              </div>
            )}

            {/* GenAI Summary & Messages Preview (only when gen_ai.* attrs exist) */}
            {(genaiAttrs.length > 0 || messages.length > 0) && (
              <div className="space-y-2">
                {genaiAttrs.length > 0 && (
                  <div className="overflow-hidden rounded-[2px] border border-[var(--border)]">
                    <div className="border-b border-[var(--border-soft)] bg-[var(--surface-2)]/60 px-3 py-1.5 font-mono text-[10.5px] uppercase tracking-[0.06em] text-[var(--muted)]">
                      GenAI Metadata
                    </div>
                    <dl className="m-0 divide-y divide-[var(--border-soft)] font-mono text-[12px]">
                      {genaiAttrs.map(([k, v]) => (
                        <div key={k} className="grid grid-cols-[minmax(130px,200px)_minmax(0,1fr)] gap-2 px-3 py-1.5">
                          <dt className="truncate text-[var(--muted)]">{k}</dt>
                          <dd className="m-0 break-all text-[var(--text)]">{asJson(v)}</dd>
                        </div>
                      ))}
                    </dl>
                  </div>
                )}
                {messages.slice(0, 3).map((block, idx) => (
                  <div key={idx} className="overflow-hidden rounded-[2px] border border-[var(--border)] bg-[var(--bg)]">
                    <div className="border-b border-[var(--border-soft)] bg-[var(--surface-2)]/60 px-3 py-1 font-mono text-[10.5px] uppercase tracking-[0.05em] text-[var(--muted)]">
                      {block.label}
                    </div>
                    <div className="space-y-1.5 p-2.5">
                      {block.parts.map((p, pIdx) =>
                        p.mono ? (
                          <pre key={pIdx} className="m-0 overflow-x-auto whitespace-pre-wrap font-mono text-[11.5px] text-[var(--text)]">
                            {p.text}
                          </pre>
                        ) : (
                          <p key={pIdx} className="m-0 whitespace-pre-wrap text-[12.5px] leading-relaxed text-[var(--text)]">
                            {p.text}
                          </p>
                        )
                      )}
                    </div>
                  </div>
                ))}
              </div>
            )}

            {/* General OTEL Structured Attributes (Logfire JSON Tree + KV) */}
            <div className="overflow-hidden rounded-[2px] border border-[var(--border)]">
              <div className="flex items-center justify-between border-b border-[var(--border-soft)] bg-[var(--surface-2)]/60 px-3 py-1.5">
                <span className="font-mono text-[10.5px] uppercase tracking-[0.06em] text-[var(--muted)]">
                  Attributes ({otherAttrs.length})
                </span>
                <button
                  type="button"
                  onClick={() => copyText('attrs-json', JSON.stringify(attributes, null, 2))}
                  className="inline-flex items-center gap-1 border-0 bg-transparent p-0 font-mono text-[10.5px] text-[var(--declare)] hover:underline cursor-pointer"
                >
                  {copiedId === 'attrs-json' ? 'Copied' : 'Copy JSON'}
                </button>
              </div>
              {otherAttrs.filter(([k]) => !k.startsWith('wyrd.')).length > 0 ? (
                <dl className="m-0 divide-y divide-[var(--border-soft)] font-mono text-[12px]">
                  {otherAttrs
                    .filter(([k]) => !k.startsWith('wyrd.'))
                    .map(([k, v]) => {
                    const parsed = tryParseJson(v);
                    const isComplex = parsed !== null && typeof parsed === 'object';
                    return (
                      <div
                        key={k}
                        className={cn(
                          'px-3 py-1.5 hover:bg-[var(--surface-hover)]',
                          isComplex ? 'flex flex-col gap-1' : 'grid grid-cols-[minmax(120px,190px)_minmax(0,1fr)] gap-2'
                        )}
                      >
                        <dt className="truncate text-[var(--muted)]" title={k}>
                          {k}
                        </dt>
                        <dd className="m-0 min-w-0 break-all text-[var(--text)]">
                          {isComplex ? <JsonNode value={parsed} /> : asJson(v)}
                        </dd>
                      </div>
                    );
                  })}
                </dl>
              ) : (
                <p className="m-0 px-3 py-4 text-center font-mono text-[12px] text-[var(--muted)]">
                  No attributes recorded.
                </p>
              )}
            </div>
          </>
        )}

        {tab === 'Messages' && (
          <div className="space-y-2.5">
            {messages.map((block, idx) => (
              <div key={idx} className="overflow-hidden rounded-[2px] border border-[var(--border)] bg-[var(--bg)]">
                <div className="border-b border-[var(--border-soft)] bg-[var(--surface-2)]/60 px-3 py-1 font-mono text-[11px] uppercase tracking-[0.05em] text-[var(--muted)]">
                  {block.label}
                </div>
                <div className="space-y-2 p-3">
                  {block.parts.map((p, pIdx) =>
                    p.mono ? (
                      <pre key={pIdx} className="m-0 overflow-x-auto whitespace-pre-wrap font-mono text-[11.5px] text-[var(--text)]">
                        {p.text}
                      </pre>
                    ) : (
                      <p key={pIdx} className="m-0 whitespace-pre-wrap text-[13px] leading-relaxed text-[var(--text)]">
                        {p.text}
                      </p>
                    )
                  )}
                </div>
              </div>
            ))}
          </div>
        )}

        {tab === 'Attributes' && (
          <div className="space-y-2.5">
            <div className="flex h-7 items-center gap-2 rounded-[2px] border border-[var(--border)] bg-[var(--bg)] px-2.5">
              <Search className="h-3 w-3 text-[var(--muted)]" />
              <input
                value={attrFilter}
                onChange={(e) => setAttrFilter(e.target.value)}
                placeholder="Filter attributes by key or value…"
                className="w-full border-0 bg-transparent font-mono text-[11.5px] text-[var(--text)] placeholder:text-[var(--muted)] focus:outline-none"
              />
            </div>
            <div className="overflow-hidden rounded-[2px] border border-[var(--border)]">
              <dl className="m-0 divide-y divide-[var(--border-soft)] font-mono text-[12px]">
                {filteredAttrs.map(([k, v]) => {
                  const text = asJson(v);
                  const parsed = tryParseJson(v);
                  const isComplex = parsed !== null && typeof parsed === 'object';
                  return (
                    <div
                      key={k}
                      className={cn(
                        'px-3 py-1.5 hover:bg-[var(--surface-hover)]',
                        isComplex || text.includes('\n') ? 'flex flex-col gap-1' : 'grid grid-cols-[minmax(120px,190px)_minmax(0,1fr)] gap-2'
                      )}
                    >
                      <dt className="truncate text-[var(--muted)]" title={k}>{k}</dt>
                      <dd className="m-0 min-w-0 break-all text-[var(--text)]">
                        {isComplex ? <JsonNode value={parsed} /> : text}
                      </dd>
                    </div>
                  );
                })}
              </dl>
            </div>

            {Object.keys(resource).length > 0 && (
              <div className="overflow-hidden rounded-[2px] border border-[var(--border)]">
                <div className="border-b border-[var(--border-soft)] bg-[var(--surface-2)]/60 px-3 py-1 font-mono text-[10.5px] uppercase tracking-[0.06em] text-[var(--muted)]">
                  Resource ({Object.keys(resource).length})
                </div>
                <dl className="m-0 divide-y divide-[var(--border-soft)] font-mono text-[12px]">
                  {Object.entries(resource).map(([k, v]) => (
                    <div key={k} className="grid grid-cols-[minmax(120px,190px)_minmax(0,1fr)] gap-2 px-3 py-1.5">
                      <dt className="truncate text-[var(--muted)]">{k}</dt>
                      <dd className="m-0 break-all text-[var(--text)]">{asJson(v)}</dd>
                    </div>
                  ))}
                </dl>
              </div>
            )}
          </div>
        )}

        {tab === 'Events' && (
          <div className="space-y-2">
            {events.length > 0 ? (
              events.map((ev, i) => (
                <pre key={i} className="m-0 overflow-x-auto rounded-[2px] border border-[var(--border)] bg-[var(--bg)] p-3 font-mono text-[11.5px] text-[var(--text)]">
                  {asJson(ev)}
                </pre>
              ))
            ) : (
              <p className="py-4 text-center font-mono text-[12px] text-[var(--muted)]">No span events recorded.</p>
            )}
          </div>
        )}

        {tab === 'Raw' && (
          <pre className="m-0 overflow-auto rounded-[2px] border border-[var(--border)] bg-[var(--bg)] p-3 font-mono text-[11.5px] leading-[1.55] text-[var(--text)]">
            {JSON.stringify(rawObject, null, 2)}
          </pre>
        )}
      </div>

      {/* Sticky Action Footer (Wyrd Svelte RecordDetail actions) */}
      {onFilterAction && (
        <footer className="mt-auto flex flex-wrap items-center gap-1.5 border-t border-[var(--border)] pt-2.5">
          {filterTarget && (
            <>
              <button
                type="button"
                onClick={() => onFilterAction('include', filterTarget)}
                className="h-7 rounded-[2px] border border-[var(--border)] bg-[var(--surface)] px-2.5 text-[12px] text-[var(--text)] hover:bg-[var(--surface-hover)] cursor-pointer"
              >
                Filter = {filterTarget}
              </button>
              <button
                type="button"
                onClick={() => onFilterAction('exclude', filterTarget)}
                className="h-7 rounded-[2px] border border-[var(--border)] bg-[var(--surface)] px-2.5 text-[12px] text-[var(--text)] hover:bg-[var(--surface-hover)] cursor-pointer"
              >
                Exclude
              </button>
            </>
          )}
          {!isLog && spanIdStr && (
            <button
              type="button"
              onClick={() => onFilterAction('logs', spanIdStr)}
              className="h-7 rounded-[2px] border border-[var(--border)] bg-[var(--surface)] px-2.5 text-[12px] text-[var(--declare)] hover:bg-[var(--surface-hover)] cursor-pointer"
            >
              Logs for this span
            </button>
          )}
          {isLog && traceIdStr && (
            <button
              type="button"
              onClick={() => onFilterAction('trace', traceIdStr)}
              className="h-7 rounded-[2px] border border-[var(--border)] bg-[var(--surface)] px-2.5 text-[12px] text-[var(--declare)] hover:bg-[var(--surface-hover)] cursor-pointer"
            >
              Open trace ↗
            </button>
          )}
        </footer>
      )}
    </article>
  );
}
