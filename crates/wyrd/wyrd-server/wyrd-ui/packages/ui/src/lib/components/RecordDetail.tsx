/**
 * One stored span or log record, whole. A span reads as GenAI messages beside
 * its other attributes, with Attributes, Events, Exception and Raw tabs counted
 * from what was recorded; a log record reads as its body and attributes. A
 * recorded exception heads either. Message roles and parts come from the
 * recorded message attributes; a value that is not the GenAI message shape
 * shows as recorded. A section with nothing recorded names the attribute or
 * column that would fill it; nothing is inferred.
 */
import { Fragment, useState } from 'react';
import type { ActionProps } from '../contract.js';
import { cellText, type RecordDetailProps } from '../loaders.js';
import { fmtDuration } from '../format.js';
import { columnIndex, numeric } from '../plot.js';
import ActionButton from './ActionButton.js';
import EmptyState from './EmptyState.js';
import StatusPill from './StatusPill.js';
import './RecordDetail.css';

type Props = RecordDetailProps & ActionProps;

const MESSAGES = ['gen_ai.system_instructions', 'gen_ai.input.messages', 'gen_ai.output.messages'];
const TABS = ['Messages', 'Attributes', 'Events', 'Exception', 'Raw'] as const;

/** One part of a message: text reads as prose, anything else as its recorded JSON. */
interface Part {
  readonly text: string;
  readonly mono: boolean;
}
/** One heading and its parts, in recorded order. */
interface Block {
  readonly label: string;
  readonly parts: readonly Part[];
}
const json = (value: unknown) => (typeof value === 'string' ? value : JSON.stringify(value, null, 2));
const part = (value: unknown): Part => {
  const each = value as { type?: unknown; content?: unknown; arguments?: unknown; response?: unknown; result?: unknown };
  if (each && typeof each === 'object' && each.type === 'text' && typeof each.content === 'string') return { text: each.content, mono: false };
  const payload = each?.arguments ?? each?.response ?? each?.result;
  return { text: json(payload === undefined ? value : payload), mono: true };
};
/** The blocks one message attribute recorded; JSON text is parsed, anything unparseable shows whole under its key. */
function blocks(key: string, recorded: unknown): Block[] {
  let value = recorded;
  if (typeof value === 'string') {
    try {
      value = JSON.parse(value);
    } catch {
      return [{ label: key, parts: [{ text: recorded as string, mono: false }] }];
    }
  }
  if (!Array.isArray(value)) return [{ label: key, parts: [{ text: json(value), mono: true }] }];
  if (key === 'gen_ai.system_instructions') return [{ label: 'system instructions', parts: value.map(part) }];
  return value.map((message) => {
    const { role, parts, content } = (message ?? {}) as { role?: unknown; parts?: unknown; content?: unknown };
    const call = Array.isArray(parts) ? parts.find((each) => each?.type === 'tool_call' && typeof each.name === 'string') : undefined;
    const label = `${typeof role === 'string' ? role : key}${call ? ` · ${call.name}` : ''}`;
    if (Array.isArray(parts)) return { label, parts: parts.map(part) };
    if (typeof content === 'string') return { label, parts: [{ text: content, mono: false }] };
    return { label, parts: [{ text: json(message), mono: true }] };
  });
}

export default function RecordDetail({ input, result, actions = {}, onaction }: Props) {
  const [chosen, setChosen] = useState<string>('Messages');

  const isLog = 'log' in input;
  const data = result.state === 'populated' ? result.data : undefined;
  const row = data?.rows[0];
  const at = (name: string) => (data && row && columnIndex(data, name) >= 0 ? row[columnIndex(data, name)] : undefined);
  const recordedAttributes = at('attributes');
  const attributes = recordedAttributes && typeof recordedAttributes === 'object' && !Array.isArray(recordedAttributes) ? (recordedAttributes as Record<string, unknown>) : {};
  const others = Object.entries(attributes).filter(([key]) => !MESSAGES.includes(key));
  const events = Array.isArray(at('events')) ? (at('events') as unknown[]) : [];
  const exception = ['exception_type', 'exception_message', 'exception_stacktrace'].filter((name) => at(name) !== null && at(name) !== undefined);
  const headline = [at('exception_type'), at('exception_message')].filter((value) => value !== null && value !== undefined).join(': ');
  const messages = MESSAGES.filter((key) => attributes[key] !== undefined).flatMap((key) => blocks(key, attributes[key]));
  const counts: Record<string, number> = { Messages: messages.length, Attributes: Object.keys(attributes).length, Events: events.length };

  const traceId = at('trace_id') as string | null | undefined;
  const spanId = at('span_id') as string | null | undefined;
  const erring = !isLog && at('status_code') !== undefined && numeric(at('status_code')) === 2;
  /** OTLP severity: 13–16 warn, 17 and above error or fatal. */
  const severityNumber = at('severity_number');
  const severity = severityNumber === null || severityNumber === undefined ? undefined : numeric(severityNumber) >= 17 ? 'danger' : numeric(severityNumber) >= 13 ? 'warn' : undefined;
  const filterColumn = isLog ? 'service_name' : 'name';
  const filterValue = at(filterColumn) as string | null | undefined;
  const instant = at(isLog ? 'time_unix_nano' : 'start_time_unix_nano');

  const attributeList = (entries: [string, unknown][]) =>
    entries.length === 0 ? (
      <EmptyState state="empty" title="No attributes recorded" detail="Recorded in the attributes column." />
    ) : (
      <dl className="wyrd-record-detail-list">
        {entries.map(([key, value]) =>
          // A multi-line value, such as a stack trace, keeps its lines across the full width.
          typeof value === 'string' && value.includes('\n') ? (
            <Fragment key={key}>
              <dt className="wyrd-record-detail-key wyrd-record-detail-wide">{key}</dt>
              <dd className="wyrd-record-detail-value wyrd-record-detail-wide">
                <pre className="wyrd-record-detail-pre wyrd-record-detail-lines">{value}</pre>
              </dd>
            </Fragment>
          ) : (
            <Fragment key={key}>
              <dt className="wyrd-record-detail-key">{key}</dt>
              <dd className="wyrd-record-detail-value">{json(value)}</dd>
            </Fragment>
          )
        )}
      </dl>
    );

  const raw = () => (
    <pre className="wyrd-record-detail-pre wyrd-record-detail-raw">
      {JSON.stringify(Object.fromEntries((data?.columns ?? []).map((column, index) => [column.name, row?.[index] ?? null])), null, 2)}
    </pre>
  );

  if (result.state === 'populated' && data && row) {
    return (
      <article className="wyrd-record-detail">
        <header className="wyrd-record-detail-head">
          {isLog ? (
            <h3 className="wyrd-record-detail-title severity" data-tone={severity}>
              {cellText('severity_text', at('severity_text'))}
            </h3>
          ) : (
            <>
              <h3 className={`wyrd-record-detail-title${erring ? ' wyrd-record-detail-error' : ''}`}>{String(at('name'))}</h3>
              {erring && <StatusPill tone="danger" label="error" />}
            </>
          )}
          <p className="wyrd-record-detail-meta">
            {traceId && <span>trace {traceId}</span>}
            {spanId && <span>span {spanId}</span>}
            {!isLog && at('duration_nano') !== null && at('duration_nano') !== undefined && <span>{fmtDuration(Math.round(numeric(at('duration_nano')) / 1e6))}</span>}
            {at('service_name') !== null && at('service_name') !== undefined && <span>{String(at('service_name'))}</span>}
            <time dateTime={String(instant)} title={String(instant)}>
              {cellText(isLog ? 'time_unix_nano' : 'start_time_unix_nano', instant)} UTC
            </time>
          </p>
          {data.rows.length > 1 && (
            <p className="wyrd-record-detail-warn" role="note">
              {data.rows.length} records share this key; showing the first
            </p>
          )}
        </header>

        {headline && (
          <p className="wyrd-record-detail-exception" role="note">
            {headline}
          </p>
        )}

        {isLog ? (
          <>
            {/* A string body is recorded as `body_text`; `body` holds any other value. */}
            {at('body') !== null && at('body') !== undefined ? (
              <pre className="wyrd-record-detail-pre wyrd-record-detail-body">{json(at('body'))}</pre>
            ) : at('body_text') !== null && at('body_text') !== undefined ? (
              <pre className="wyrd-record-detail-pre wyrd-record-detail-body">{String(at('body_text'))}</pre>
            ) : (
              <EmptyState state="empty" title="No body recorded" detail="Recorded in the body column." />
            )}
            <h4 className="wyrd-record-detail-heading">Attributes</h4>
            {attributeList(Object.entries(attributes))}
            <details className="wyrd-record-detail-details">
              <summary className="wyrd-record-detail-summary">Raw</summary>
              {raw()}
            </details>
          </>
        ) : (
          <>
            <div className="wyrd-record-detail-tabs" role="tablist" aria-label="Record sections">
              {TABS.map((name) => (
                <button key={name} type="button" className="wyrd-record-detail-tab" role="tab" aria-selected={chosen === name} onClick={() => setChosen(name)}>
                  {name}
                  {counts[name] ? ` ${counts[name]}` : ''}
                </button>
              ))}
            </div>

            <div className="panel" role="tabpanel" aria-label={chosen}>
              {chosen === 'Messages' ? (
                <div className="wyrd-record-detail-messages">
                  <div className="wyrd-record-detail-blocks">
                    {messages.length === 0 ? (
                      <EmptyState state="empty" title="No GenAI messages recorded" detail={`Recorded under the ${MESSAGES.join(', ')} span attributes.`} />
                    ) : (
                      messages.map((block, index) => (
                        <Fragment key={index}>
                          <h4 className="wyrd-record-detail-heading">{block.label}</h4>
                          {block.parts.map((each, position) => (
                            <div key={position} className={`wyrd-record-detail-msg${each.mono ? ' wyrd-record-detail-mono' : ''}`}>
                              {each.text}
                            </div>
                          ))}
                        </Fragment>
                      ))
                    )}
                  </div>
                  {others.length > 0 && (
                    <dl className="wyrd-record-detail-list wyrd-record-detail-side" aria-label="Other attributes">
                      {others.map(([key, value]) => (
                        <Fragment key={key}>
                          <dt className="wyrd-record-detail-key">{key}</dt>
                          <dd className="wyrd-record-detail-value" title={json(value)}>
                            {json(value)}
                          </dd>
                        </Fragment>
                      ))}
                    </dl>
                  )}
                </div>
              ) : chosen === 'Attributes' ? (
                attributeList(Object.entries(attributes))
              ) : chosen === 'Events' ? (
                events.length === 0 ? (
                  <EmptyState state="empty" title="No events recorded" detail="Recorded in the events column." />
                ) : (
                  <pre className="wyrd-record-detail-pre">{json(events)}</pre>
                )
              ) : chosen === 'Exception' ? (
                exception.length === 0 ? (
                  <EmptyState state="empty" title="No exception recorded" detail="Recorded in the exception_type, exception_message and exception_stacktrace columns." />
                ) : (
                  <dl className="wyrd-record-detail-list">
                    {exception.map((name) => (
                      <Fragment key={name}>
                        <dt className="wyrd-record-detail-key">{name}</dt>
                        <dd className="wyrd-record-detail-value">
                          <pre className="wyrd-record-detail-pre">{String(at(name))}</pre>
                        </dd>
                      </Fragment>
                    ))}
                  </dl>
                )
              ) : (
                raw()
              )}
            </div>
          </>
        )}

        {onaction && (
          <div className="wyrd-record-detail-actions">
            {filterValue !== undefined && (
              <>
                <ActionButton
                  label={`Filter = ${filterValue ?? 'not set'}`}
                  state={actions['record.filter']}
                  onclick={() => onaction?.({ name: 'record.filter', input: { signal: isLog ? 'logs' : 'spans', column: filterColumn, value: filterValue } })}
                />
                <ActionButton
                  label="Exclude"
                  state={actions['record.filter']}
                  onclick={() => onaction?.({ name: 'record.filter', input: { signal: isLog ? 'logs' : 'spans', column: filterColumn, value: filterValue, not: true } })}
                />
              </>
            )}
            {!isLog && traceId && spanId ? (
              <ActionButton label="Logs for this span" state={actions['record.logs']} onclick={() => onaction?.({ name: 'record.logs', input: { trace_id: traceId, span_id: spanId } })} />
            ) : isLog && traceId ? (
              <ActionButton
                label="Open trace"
                icon="↗"
                state={actions['record.open']}
                onclick={() => onaction?.({ name: 'record.open', input: { trace_id: traceId, ...(spanId ? { span_id: spanId } : {}) } })}
              />
            ) : null}
          </div>
        )}
      </article>
    );
  }
  if (result.state === 'empty') return <EmptyState state="empty" title={result.reason} />;
  if (result.state === 'loading') return <EmptyState state="loading" title={`Loading ${'log' in input ? 'log record' : `span ${input.spanId}`}`} />;
  if (result.state === 'denied' || result.state === 'error') return <EmptyState state={result.state} problem={result.problem} />;
  return null;
}
