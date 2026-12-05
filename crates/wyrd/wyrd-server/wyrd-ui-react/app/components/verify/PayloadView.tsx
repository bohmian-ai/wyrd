/**
 * How one recorded value is drawn. Shapes the server documents get their own
 * view: a `code_review` report, a pull request extraction, a requirement's
 * verdict and a drift report. Every other value is drawn from its own shape:
 * top-level scalars as a key-value grid, nested values as collapsible trees,
 * with the exact JSON one toggle away. Nothing here reads or fetches.
 */
import { Fragment, useMemo, useState, type ReactNode } from 'react';
import type { EChartsOption } from 'echarts';
import type { CardTypes } from 'wyrd-ai';
import type { DriftContext, Part } from 'wyrd-ai-ui/execution';
import { fmtBytes, fmtCardRef, fmtInstant, fmtYaml, parseInstant } from 'wyrd-ai-ui/format';
import { LANGUAGES, languageOfPath, type GutterLine } from 'wyrd-ai-ui/highlight';
import { EChart } from '~/components/EChart';
import { Expandable, FilePreview, formatOfPath } from '~/components/FilePreview';
import { JsonNode } from '~/components/RecordDetail';
import { TEXT_MAX } from '~/lib/artifacts';
import { SERIES_CSS_VARS, getChartPalette, resolveColorToken, useThemeMode } from '~/lib/chartTheme';
import { ActionButton, Code, CopyButton, Disclosure, EmptyState, StatusMark, Tabs } from './parts';

const SEVERITIES = ['critical', 'high', 'medium', 'low'] as const;
const record = (value: unknown): value is Record<string, unknown> => value !== null && typeof value === 'object' && !Array.isArray(value);

const str = (value: unknown): value is string => typeof value === 'string';
const num = (value: unknown): value is number => typeof value === 'number';
const idLike = (value: unknown) => str(value) || num(value);
const orNull = (value: unknown, is: (value: unknown) => boolean) => value == null || is(value);

/**
 * Whether `value` is a `code_review` report envelope with every field the report card reads.
 * A malformed envelope is drawn as any other value. The server's inspection, not this test, decides which output is *the* report.
 */
export const isReviewReport = (value: unknown): value is CardTypes.CodeReviewReport =>
  record(value) && value.format === 'code_review' && str(value.summary) && Array.isArray(value.findings) && value.findings.every(record) && record(value.coverage) && typeof value.coverage.complete === 'boolean';

/** One side of a changed file as the extraction retains it. */
type FileSource = { readonly blob: string } & ({ readonly kind: 'text'; readonly text: string } | { readonly kind: 'binary' } | { readonly kind: 'unavailable'; readonly limit_bytes: number } | { readonly kind: 'excluded'; readonly reason: string });
interface Hunk {
  readonly old_start: number;
  readonly old_lines: number;
  readonly new_start: number;
  readonly new_lines: number;
  readonly patch: string;
}
interface ChangedFile {
  readonly path: string;
  readonly previous_path: string | null;
  readonly status: string;
  readonly before: FileSource | null;
  readonly after: FileSource | null;
  readonly hunks: readonly Hunk[];
}
interface ChangeSet {
  readonly base: string;
  readonly head: string;
  readonly files: readonly ChangedFile[];
}
/** A pull request extraction, field for field: the shape is the server's `extract` output. */
interface Extraction {
  readonly format: 'pull_request';
  readonly pr: {
    readonly repository: { readonly card: CardTypes.CardRef; readonly host: string; readonly repository_id: string | number };
    readonly number: number;
    readonly url: string;
    readonly title: string;
    readonly body: string;
    readonly state: string;
    readonly draft: boolean;
    readonly base: { readonly ref: string; readonly sha: string };
    readonly head: { readonly repository_id: string | number; readonly ref: string; readonly sha: string };
    readonly merge_base: string;
  };
  readonly review: {
    readonly mode: string;
    readonly comparison_base: string;
    readonly previous: { readonly execution_id: string; readonly head: string } | null;
    readonly fallback_reason: string | null;
    readonly full_pr?: ChangeSet;
  };
  readonly changes: ChangeSet;
  /** The extraction library's `ReviewContext`, unchanged; its own `format_version` versions it, so it is read defensively. */
  readonly context: unknown;
}
const isFileSource = (value: unknown) =>
  record(value) && str(value.blob) && (value.kind === 'text' ? str(value.text) : value.kind === 'unavailable' ? num(value.limit_bytes) : value.kind === 'excluded' ? str(value.reason) : value.kind === 'binary');
const isChangedFile = (value: unknown) =>
  record(value) &&
  str(value.path) &&
  orNull(value.previous_path, str) &&
  str(value.status) &&
  orNull(value.before, isFileSource) &&
  orNull(value.after, isFileSource) &&
  Array.isArray(value.hunks) &&
  value.hunks.every((hunk) => record(hunk) && str(hunk.patch));
const isChangeSet = (value: unknown) => record(value) && str(value.base) && str(value.head) && Array.isArray(value.files) && value.files.every(isChangedFile);

/** Whether `value` is a pull request extraction with every field `ExtractionView` reads; a malformed one is drawn as any other value. */
const isExtraction = (value: unknown): value is Extraction => {
  if (!record(value) || value.format !== 'pull_request') return false;
  const { pr, review } = value;
  return (
    record(pr) &&
    num(pr.number) &&
    [pr.url, pr.title, pr.state, pr.merge_base].every(str) &&
    orNull(pr.body, str) &&
    typeof pr.draft === 'boolean' &&
    record(pr.repository) &&
    record(pr.repository.card) &&
    str(pr.repository.host) &&
    idLike(pr.repository.repository_id) &&
    record(pr.base) &&
    str(pr.base.ref) &&
    str(pr.base.sha) &&
    record(pr.head) &&
    idLike(pr.head.repository_id) &&
    str(pr.head.ref) &&
    str(pr.head.sha) &&
    record(review) &&
    str(review.mode) &&
    str(review.comparison_base) &&
    orNull(review.fallback_reason, str) &&
    orNull(review.previous, (previous) => record(previous) && str(previous.execution_id) && str(previous.head)) &&
    orNull(review.full_pr, isChangeSet) &&
    isChangeSet(value.changes)
  );
};

const STATUS_GLYPHS: Record<string, string> = { added: '+', deleted: '−', modified: '~', renamed: '→', type_changed: '~' };
const words = (value: string) => value.replaceAll('_', ' ');
const numbered = (text: string, from = 1): GutterLine[] => text.split('\n').map((_, index) => ({ no: from + index }));

/** Why one side of a file has no text to show. */
function unreadable(source: FileSource | null): string | undefined {
  if (!source) return 'No file on this side of the change.';
  if (source.kind === 'binary') return 'Binary file; its bytes are not retained as text.';
  if (source.kind === 'unavailable') return `Not retained: larger than the ${fmtBytes(source.limit_bytes)} source limit.`;
  if (source.kind === 'excluded') return `Excluded from review: ${words(source.reason)}.`;
  return undefined;
}

/**
 * Hunks as one block. Each patch line's marker moves to the gutter so the rest
 * tokenizes as the file's language; a hunk header keeps its ranges and moves
 * its `@@` to the gutter, so the marker is drawn once.
 */
function diffOf(hunks: readonly Hunk[]): { text: string; gutter: GutterLine[] } {
  const text: string[] = [];
  const gutter: GutterLine[] = [];
  for (const hunk of hunks) {
    const lines = hunk.patch.replace(/\n$/, '').split('\n');
    const header = lines[0]?.startsWith('@@') ? (lines.shift() as string).replace(/^@@\s*/, '').replace(/\s*@@\s*/, ' ') : `-${hunk.old_start},${hunk.old_lines} +${hunk.new_start},${hunk.new_lines}`;
    text.push(header.trimEnd());
    gutter.push({ no: '@@' });
    for (const line of lines) {
      text.push(line.slice(1));
      gutter.push({ no: line[0] ?? ' ', mark: line[0] === '+' ? 'add' : line[0] === '-' ? 'del' : undefined });
    }
  }
  return { text: text.join('\n'), gutter };
}

/** One comparison's changed files, then the selected file as its diff or either retained side. */
function ChangesView({ set }: { set: ChangeSet }) {
  const [path, setPath] = useState(set.files[0]?.path);
  const [mode, setMode] = useState<'diff' | 'after' | 'before'>('diff');
  const file = set.files.find((each) => each.path === path) ?? set.files[0];
  const diff = useMemo(() => diffOf(file?.hunks ?? []), [file]);
  if (!file) return <p className="hint">This comparison holds no changed file.</p>;
  const language = languageOfPath(file.path);
  const side = mode === 'before' ? file.before : file.after;
  const source = side?.kind === 'text' ? side.text.replace(/\n$/, '') : undefined;
  const markdown = formatOfPath(file.path) === 'markdown';
  const bar = (
    <>
      <span className="mono">{file.previous_path ? `${file.previous_path} → ${file.path}` : file.path}</span>
      <span className="tag">{LANGUAGES[language]}</span>
      {side && (
        <span className="muted" title={side.blob}>
          blob {side.blob.slice(0, 7)}
        </span>
      )}
      <span className="push" />
      {mode === 'diff' && markdown && file.after?.kind === 'text' && (
        <button type="button" className="tool" onClick={() => setMode('after')}>
          View rendered
        </button>
      )}
      <Tabs
        small
        label="File view"
        value={mode}
        onChange={setMode}
        tabs={[
          { id: 'diff', label: 'Diff', count: file.hunks.length },
          { id: 'after', label: 'After' },
          { id: 'before', label: 'Before' },
        ]}
      />
    </>
  );
  return (
    <div className="extraction-cols">
      <ul className="filelist" aria-label="Changed files">
        {set.files.map((each) => (
          <li key={each.path}>
            <button type="button" aria-pressed={each === file} title={each.previous_path ? `${each.previous_path} → ${each.path}` : each.path} onClick={() => setPath(each.path)}>
              <span className="glyph" data-change={each.status} aria-hidden="true">
                {STATUS_GLYPHS[each.status] ?? '~'}
              </span>
              <span className="path">{each.path}</span>
              <span className="muted">{words(each.status)}</span>
            </button>
          </li>
        ))}
      </ul>
      <div className="fileview">
        {mode === 'diff' && file.hunks.length ? (
          <Expandable title={`Diff of ${file.path}`} bar={bar} barClass="payload-bar">
            <Code text={diff.text} language={language} gutter={diff.gutter} label={`Diff of ${file.path}`} />
          </Expandable>
        ) : (
          <>
            <div className="payload-bar">{bar}</div>
            {mode === 'diff' ? (
              <p className="hint">No diff hunk is retained for this file. {unreadable(file.after) ?? unreadable(file.before)}</p>
            ) : source !== undefined ? (
              // Keyed by file and side, so a view chosen for one never carries to another. Markdown opens rendered; HTML and JSON open as source: this is a review of the text. The preview carries its own Expand.
              <FilePreview key={`${file.path}/${mode}`} bare initial={markdown ? 'rendered' : 'source'} file={{ path: file.path }} text={source} />
            ) : (
              <p className="hint">{unreadable(side)}</p>
            )}
          </>
        )}
      </div>
    </div>
  );
}

/** Top-level scalars of one object as a key-value grid. */
function Facts({ rows }: { rows: readonly (readonly [string, ReactNode])[] }) {
  return (
    <dl className="dkv">
      {rows.map(([key, each]) => (
        <Fragment key={key}>
          <dt>{key}</dt>
          <dd>{each === null || each === undefined ? <span className="muted">null</span> : typeof each === 'boolean' ? String(each) : each}</dd>
        </Fragment>
      ))}
    </dl>
  );
}

const scalarsOf = (value: Record<string, unknown>) => Object.entries(value).filter(([, each]) => each === null || typeof each !== 'object') as [string, string | number | boolean | null][];
const records = (value: unknown) => (Array.isArray(value) ? value.filter(record) : []);
/** A library reason as it is written: a bare name, or a name with its detail. */
const reasonOf = (reason: unknown) =>
  record(reason)
    ? Object.entries(reason)
        .map(([name, detail]) => (record(detail) ? `${name}: ${Object.values(detail).join(', ')}` : name))
        .join('; ')
    : String(reason ?? '');
const linesOf = (span: Record<string, unknown>) => `${String(span.path)}:${String(span.start)}–${String(span.end)}`;
const namesOf = (span: Record<string, unknown>) => (Array.isArray(span.names) ? span.names.join(', ') : '');

/** The fields of a `ReviewContext` this view draws itself; every other field is drawn as a tree, so none is hidden. */
const CONTEXT_FIELDS = ['spans', 'omissions', 'not_analyzed', 'budget', 'coverage'];

/** The extraction library's review context: versions and pins, coverage, budget, the selected spans with their source, and what was left out and why. */
function ContextView({ context }: { context: unknown }) {
  if (!record(context))
    return (
      <div className="jtree">
        <JsonNode value={context} />
      </div>
    );
  const [spans, omissions, skipped] = [records(context.spans), records(context.omissions), records(context.not_analyzed)];
  const { budget, coverage } = context;
  const rest = Object.entries(context).filter(([key, each]) => each !== null && typeof each === 'object' && !CONTEXT_FIELDS.includes(key));
  const [used, limit] = record(budget) ? [Number(budget.selected_tokens), Number(budget.context_tokens)] : [NaN, NaN];
  return (
    <>
      <Facts rows={scalarsOf(context)} />
      {record(coverage) && (
        <div className="field" data-context="coverage">
          <span className="label">Coverage</span>
          <Facts rows={scalarsOf(coverage)} />
          {Object.entries(coverage)
            .filter(([, each]) => each !== null && typeof each === 'object')
            .map(([key, each]) => (
              <Disclosure key={key} summary={record(each) && 'indexed' in each ? `${key} · ${String(each.indexed)} of ${String(each.eligible)} eligible indexed` : key}>
                <div className="jtree">
                  <JsonNode value={each} />
                </div>
              </Disclosure>
            ))}
        </div>
      )}
      {budget !== undefined && (
        <div className="field" data-context="budget">
          <span className="label">Budget</span>
          {Number.isFinite(used) && Number.isFinite(limit) ? (
            <p className="hint">
              <meter min={0} max={limit || 1} value={used} /> {used.toLocaleString('en-US')} of {limit.toLocaleString('en-US')} context tokens selected
            </p>
          ) : (
            <div className="jtree">
              <JsonNode value={budget} />
            </div>
          )}
        </div>
      )}
      <div className="field" data-context="spans">
        <span className="label">Selected spans · {spans.length}</span>
        {spans.length ? (
          spans.map((span, index) => (
            <Disclosure
              key={index}
              summary={
                <>
                  <span className="mono">{linesOf(span)}</span> <span className="muted">{[namesOf(span), typeof span.score === 'number' ? `score ${span.score.toFixed(2)}` : '', span.tokens !== undefined ? `${String(span.tokens)} tokens` : ''].filter(Boolean).join(' · ')}</span>
                </>
              }
            >
              {typeof span.text === 'string' ? (
                <Code text={span.text.replace(/\n$/, '')} language={languageOfPath(String(span.path))} gutter={numbered(span.text.replace(/\n$/, ''), Number(span.start) || 1)} label={`Selected source ${linesOf(span)}`} />
              ) : (
                <div className="jtree">
                  <JsonNode value={span} />
                </div>
              )}
            </Disclosure>
          ))
        ) : (
          <p className="hint">No span was selected.</p>
        )}
      </div>
      {[
        ['omissions', 'Omissions', omissions, 'No ranked span was left out by a ceiling.'] as const,
        ['not_analyzed', 'Not analyzed', skipped, 'Every file contributed.'] as const,
      ].map(([key, label, rows, none]) => (
        <div key={key} className="field" data-context={key}>
          <span className="label">
            {label} · {rows.length}
          </span>
          {rows.length ? (
            <div className="scroll" role="region" aria-label={label} tabIndex={0}>
              <table>
                <thead>
                  <tr>
                    <th>Path</th>
                    {key === 'omissions' && <th>Names</th>}
                    <th>Reason</th>
                  </tr>
                </thead>
                <tbody>
                  {rows.map((row, index) => (
                    <tr key={index}>
                      <td>{key === 'omissions' ? linesOf(row) : String(row.path)}</td>
                      {key === 'omissions' && <td className="wrap">{namesOf(row)}</td>}
                      <td className="wrap">{reasonOf(row.reason)}</td>
                    </tr>
                  ))}
                </tbody>
              </table>
            </div>
          ) : (
            <p className="hint">{none}</p>
          )}
        </div>
      ))}
      {rest.map(([key, each]) => (
        <Disclosure key={key} summary={key}>
          <div className="jtree">
            <JsonNode value={each} />
          </div>
        </Disclosure>
      ))}
    </>
  );
}

const sha = (value: string) => (
  <span className="mono" title={value}>
    {value.slice(0, 12)}
  </span>
);

/** A pull request extraction: its changes, the library's review context, the pinned PR and comparison, and the exact JSON. */
function ExtractionView({ value }: { value: Extraction }) {
  const { pr, review } = value;
  const [tab, setTab] = useState<'changes' | 'context' | 'pr' | 'raw'>('changes');
  const [scope, setScope] = useState<'active' | 'full'>('active');
  const full = review.mode === 'incremental' && Array.isArray(review.full_pr?.files) ? review.full_pr : undefined;
  const set = scope === 'full' && full ? full : value.changes;
  const raw = useMemo(() => (tab === 'raw' ? JSON.stringify(value, null, 2) : ''), [tab, value]);
  return (
    <div className="extraction" data-payload="extraction">
      <p className="hint">
        Pull request <b className="mono">#{pr.number}</b> {pr.title} ·{' '}
        <span className="mono">
          {value.changes.base.slice(0, 7)}…{value.changes.head.slice(0, 7)}
        </span>{' '}
        · {review.mode} review
      </p>
      <div className="payload-bar">
        <Tabs
          small
          label="Extraction"
          value={tab}
          onChange={setTab}
          tabs={[
            { id: 'changes', label: 'Changes', count: value.changes.files.length },
            { id: 'context', label: 'Context' },
            { id: 'pr', label: 'PR & Review' },
            { id: 'raw', label: 'Raw JSON' },
          ]}
        />
        <span className="push" />
        {tab === 'changes' && full && (
          <Tabs
            small
            label="Comparison"
            value={scope}
            onChange={setScope}
            tabs={[
              { id: 'active', label: 'Active diff', count: value.changes.files.length },
              { id: 'full', label: 'Full PR', count: full.files.length },
            ]}
          />
        )}
        {tab === 'raw' && <CopyButton text={raw} />}
      </div>
      {tab === 'changes' ? (
        <>
          {full && (
            <p className="hint">
              {scope === 'full' ? 'The whole pull request, merge base to head' : 'Only what changed since the previous review'} ·{' '}
              <span className="mono">
                {set.base.slice(0, 7)}…{set.head.slice(0, 7)}
              </span>
            </p>
          )}
          {/* Keyed by comparison, so the selected file never names a path the other side lacks. */}
          <ChangesView key={scope} set={set} />
        </>
      ) : tab === 'context' ? (
        <ContextView context={value.context} />
      ) : tab === 'pr' ? (
        <>
          <div className="field" data-extraction="pr">
            <span className="label">Pull request</span>
            <Facts
              rows={[
                ['branch', `${pr.head.ref} → ${pr.base.ref}`],
                ['head sha', sha(pr.head.sha)],
                ['base sha', sha(pr.base.sha)],
                ['merge base', sha(pr.merge_base)],
                ['state', pr.state],
                ['draft', pr.draft],
                ['repository', record(pr.repository) && record(pr.repository.card) ? fmtCardRef(pr.repository.card) : null],
                ['host', pr.repository?.host],
                ['repository id', pr.repository?.repository_id],
                ['head repository id', pr.head.repository_id],
                [
                  'url',
                  /^https?:\/\//.test(pr.url) ? (
                    <a href={pr.url} target="_blank" rel="noopener noreferrer">
                      {pr.url} ↗
                    </a>
                  ) : (
                    pr.url
                  ),
                ],
              ]}
            />
            {pr.body && <pre className="text">{pr.body}</pre>}
          </div>
          <div className="field" data-extraction="review">
            <span className="label">Review</span>
            <Facts
              rows={[
                ['mode', review.mode],
                ['comparison base', sha(review.comparison_base)],
                ['fallback reason', review.fallback_reason && words(review.fallback_reason)],
                [
                  'previous',
                  review.previous && (
                    <>
                      <a href={`../executions/${encodeURIComponent(review.previous.execution_id)}`}>{review.previous.execution_id}</a> at {sha(review.previous.head)}
                    </>
                  ),
                ],
                ['active diff', `${value.changes.base.slice(0, 12)}…${value.changes.head.slice(0, 12)} · ${value.changes.files.length} files`],
                ['full pr', review.full_pr ? `${review.full_pr.base.slice(0, 12)}…${review.full_pr.head.slice(0, 12)} · ${review.full_pr.files.length} files` : null],
              ]}
            />
          </div>
        </>
      ) : (
        <>
          <Code text={raw.slice(0, TEXT_MAX)} language="json" />
          {raw.length > TEXT_MAX && <p className="hint">Shown up to {fmtBytes(TEXT_MAX)}; Copy takes the whole value.</p>}
        </>
      )}
    </div>
  );
}

/** A `code_review` report where a step produced it: what it found, and the way to the Review tab that reads it. */
function ReportCard({ report, onreview }: { report: CardTypes.CodeReviewReport; onreview?: () => void }) {
  return (
    <div className="reportcard" data-payload="code_review">
      <p className="prose">{report.summary}</p>
      <div className="payload-bar">
        {SEVERITIES.map((severity) => (
          <span key={severity} className="tag" data-severity={severity}>
            <b>{report.findings.filter((each) => each.severity === severity).length}</b> {severity}
          </span>
        ))}
        <span className="tag">{report.coverage.complete ? 'complete coverage' : 'incomplete coverage'}</span>
        <span className="push" />
        {onreview && (
          <button type="button" className="tool" onClick={onreview}>
            Open in Review tab →
          </button>
        )}
      </div>
    </div>
  );
}

/** Any other value, drawn from its own shape, with the exact JSON one toggle away. */
function DynamicValue({ value }: { value: unknown }) {
  const [mode, setMode] = useState<'formatted' | 'raw'>('formatted');
  const text = useMemo(() => (typeof value === 'string' ? value : (JSON.stringify(value, null, 2) ?? 'null')), [value]);
  const entries = record(value) ? Object.entries(value) : [];
  const scalars = entries.filter(([, each]) => each === null || typeof each !== 'object');
  const nested = entries.filter(([, each]) => each !== null && typeof each === 'object');
  return (
    <div className="payload" data-payload="dynamic">
      <div className="payload-bar">
        <Tabs
          small
          label="Value view"
          value={mode}
          onChange={setMode}
          tabs={[
            { id: 'formatted', label: 'Formatted' },
            { id: 'raw', label: 'Raw JSON' },
          ]}
        />
        <span className="muted small">{fmtBytes(text.length)}</span>
        <span className="push" />
        <CopyButton text={text} />
      </div>
      {mode === 'raw' ? (
        <>
          <Code text={text.slice(0, TEXT_MAX)} language={typeof value === 'string' ? 'text' : 'json'} />
          {text.length > TEXT_MAX && <p className="hint">Shown up to {fmtBytes(TEXT_MAX)}; Copy takes the whole value.</p>}
        </>
      ) : typeof value === 'string' ? (
        <pre className="text">{text.slice(0, TEXT_MAX)}</pre>
      ) : !record(value) ? (
        <div className="jtree">
          <JsonNode value={value} />
        </div>
      ) : (
        <>
          {scalars.length > 0 && (
            <Facts rows={scalars as [string, string | number | boolean | null][]} />
          )}
          {nested.map(([key, each]) => (
            <div key={key} className="field">
              <span className="label">{key}</span>
              <div className="jtree">
                <JsonNode value={each} />
              </div>
            </div>
          ))}
          {!entries.length && <p className="hint">An empty object.</p>}
        </>
      )}
    </div>
  );
}

/** One recorded value, by the most specific view its shape has. `onreview` opens the Review tab from a report. */
export function PayloadView({ value, onreview }: { value: unknown; onreview?: () => void }) {
  if (isReviewReport(value)) return <ReportCard report={value} onreview={onreview} />;
  if (isExtraction(value)) return <ExtractionView value={value} />;
  return <DynamicValue value={value} />;
}

/** One declared or recorded value: a scalar as a typed pill, anything nested as a tree. */
function Value({ value }: { value: unknown }) {
  if (value === null || value === undefined)
    return (
      <span className="check-pill" data-type="null">
        null
      </span>
    );
  if (typeof value === 'object')
    return (
      <div className="jtree">
        <JsonNode value={value} />
      </div>
    );
  return (
    <span className="check-pill" data-type={typeof value}>
      {typeof value === 'string' ? JSON.stringify(value) : String(value)}
    </span>
  );
}

const OPERATOR_SYMBOLS: Record<string, string> = { equals: '==', not_equals: '!=', greater_than: '>', greater_than_or_equals: '>=', less_than: '<', less_than_or_equals: '<=' };
/** Operators that compare with nothing, so an omitted `expected` is not a declared null. */
const UNARY = /^(is_|unique_values$)/;

/** A map of names to references or sources, as `name → source` rows. */
function Bindings({ label, entries }: { label: string; entries: unknown }) {
  if (!record(entries) || !Object.keys(entries).length) return null;
  return (
    <div className="field">
      <span className="label">{label}</span>
      <Facts rows={Object.entries(entries).map(([key, source]) => [key, <>→ {typeof source === 'string' ? source : JSON.stringify(source)}</>] as const)} />
    </div>
  );
}

const Recorded = ({ actual }: { actual: unknown }) =>
  actual != null && (
    <div className="field">
      <span className="label">Actual · recorded</span>
      <PayloadView value={actual} />
    </div>
  );

/**
 * One declared check, by its kind: an assertion or trace assertion as its
 * expression, a judge Agent as its identity and bindings, code as its
 * entrypoint and bindings, and any other kind as its own fields. `actual` is
 * the value the judgment recorded, when it recorded one. The exact
 * declaration stays with the caller.
 */
function CheckView({ check, actual }: { check: unknown; actual?: unknown }) {
  if (!record(check)) return <Recorded actual={actual} />;
  const kind = String(check.kind ?? 'check');
  if (kind === 'assert' || kind === 'trace') {
    const operator = check.operator;
    const name = record(operator) ? String(operator.kind) : String(operator);
    const params = record(operator) ? Object.entries(operator).filter(([key]) => key !== 'kind') : [];
    // A parameterized operator carries its own right-hand side; a unary one has none.
    const expects = check.expected !== undefined || !(record(operator) || UNARY.test(name));
    return (
      <div className="check-card" data-check={kind}>
        <div className="check-row">
          <span className="check-kind">{kind === 'trace' ? 'trace' : check.each != null ? 'assert each' : 'assert'}</span>
          {kind === 'trace' && <span className="check-pill">{String(check.on)}</span>}
          <span className="check-pill">{String(kind === 'trace' ? check.span_selector : (check.path ?? check.each))}</span>
          <span className="check-op">
            {OPERATOR_SYMBOLS[name] && <b>{OPERATOR_SYMBOLS[name]}</b>}
            {words(name)}
          </span>
          {params.map(([key, each]) => (
            <span key={key} className="check-pill">
              <span className="muted">{words(key)}</span> {typeof each === 'string' ? each : JSON.stringify(each)}
            </span>
          ))}
          {expects && actual == null && <Value value={check.expected} />}
        </div>
        {actual != null && (
          <div className="versus">
            <div className="field">
              <span className="label">Expected</span>
              {expects ? <Value value={check.expected} /> : <span className="check-pill">{[words(name), ...params.map(([, each]) => (typeof each === 'string' ? each : JSON.stringify(each)))].join(' ')}</span>}
            </div>
            <div className="field">
              <span className="label">Actual · recorded</span>
              <Value value={actual} />
            </div>
          </div>
        )}
      </div>
    );
  }
  if (kind === 'agent') {
    const agent = check.agent;
    const named = record(agent) && typeof agent.name === 'string';
    return (
      <div className="check-card" data-check="agent">
        <div className="check-row">
          <span className="check-kind">judge agent</span>
          <span className="check-pill">{named ? `${String(agent.name)}${agent.version != null ? `@${String(agent.version)}` : ''}` : typeof agent === 'string' ? agent : 'inline agent'}</span>
          {record(agent) && typeof agent.uid === 'string' && (
            <span className="muted mono" title={agent.uid}>
              uid {agent.uid.slice(0, 8)}
            </span>
          )}
        </div>
        <Bindings label="Inputs" entries={check.inputs} />
        <Bindings label="Workspace" entries={check.workspace} />
        {['rubric', 'criteria', 'prompt'].map((key) => {
          const text = check[key];
          return (
            text != null && (
              <div key={key} className="field">
                <span className="label">{key}</span>
                {typeof text === 'string' ? <pre className="text">{text}</pre> : <Value value={text} />}
              </div>
            )
          );
        })}
        <Recorded actual={actual} />
      </div>
    );
  }
  if (kind === 'code') {
    const source = check.source;
    const artifact = record(source) && record(source.artifact) ? source.artifact : undefined;
    return (
      <div className="check-card" data-check="code">
        <div className="check-row">
          <span className="check-kind">code</span>
          <span className="check-pill">{String(check.entrypoint)}()</span>
          <span className="tag">{String(check.runtime ?? 'python')}</span>
          <span className="muted">
            {artifact
              ? `${record(artifact.card) ? fmtCardRef(artifact.card as unknown as CardTypes.CardRef) : String(artifact.card)}${artifact.path ? ` · ${String(artifact.path)}` : ''}`
              : record(source) && typeof source.inline === 'string'
                ? `inline source · ${source.inline.trimEnd().split('\n').length} lines`
                : ''}
          </span>
        </div>
        <Bindings label="Inputs" entries={check.inputs} />
        <Bindings label="Workspace" entries={check.workspace} />
        <Recorded actual={actual} />
      </div>
    );
  }
  const nested = Object.entries(check).filter(([, each]) => each !== null && typeof each === 'object');
  return (
    <div className="check-card" data-check={kind}>
      <div className="check-row">
        <span className="check-kind">{words(kind)}</span>
      </div>
      <Facts rows={scalarsOf(check).filter(([key]) => key !== 'kind')} />
      {nested.map(([key, each]) => (
        <div key={key} className="field">
          <span className="label">{words(key)}</span>
          <div className="jtree">
            <JsonNode value={each} />
          </div>
        </div>
      ))}
      <Recorded actual={actual} />
    </div>
  );
}

/**
 * One judgment of a requirement: the verdict and its statement, the reason,
 * the way to the Review report when `onreview` is given, then the declared
 * check drawn by its kind beside whatever the judgment recorded. The exact
 * declaration is one fold away. `findings` is that report's finding count,
 * when it is known.
 */
export function VerdictView({ judgment, check, onreview, findings }: { judgment: CardTypes.RequirementResult; check?: unknown; onreview?: () => void; findings?: number }) {
  return (
    <div className="verdict" data-outcome={judgment.outcome}>
      <div className="verdict-banner">
        <StatusMark value={judgment.outcome} badge />
        <span className="statement">{judgment.statement}</span>
      </div>
      {judgment.reason && <p className="prose">{judgment.reason}</p>}
      {onreview && (
        <div className="payload-bar" data-verdict="review">
          <ActionButton variant="primary" label={findings === undefined ? 'Open Review report' : `Open Review report · ${findings} ${findings === 1 ? 'finding' : 'findings'}`} icon="→" onClick={onreview} />
        </div>
      )}
      <CheckView check={check} actual={judgment.actual} />
      {check !== undefined ? (
        <Disclosure summary="Inspect check YAML">
          <Code text={fmtYaml(check).trim()} language="yaml" />
        </Disclosure>
      ) : (
        <p className="hint">The declaration is not available.</p>
      )}
    </div>
  );
}

const DRIFT_WORDS: Record<CardTypes.DriftVerdict, string> = { NoDrift: 'no drift', Drift: 'drift', Inconclusive: 'inconclusive' };
/** The most features one trend chart draws; drifted features come first. */
const TREND_FEATURES = 8;

/**
 * A drift judgment: each feature's recorded score against its threshold, and
 * the same binding's earlier results as a trend with this execution marked.
 * `context` is absent while its read is in flight.
 */
export function DriftView({ report, context, executionId }: { report: CardTypes.DriftReport; context?: Part<DriftContext>; executionId: string }) {
  const themeMode = useThemeMode();
  const features = useMemo(() => Object.values(report.features).sort((a, b) => Number(b.verdict === 'Drift') - Number(a.verdict === 'Drift') || a.feature.localeCompare(b.feature)), [report]);
  const history = context?.state === 'populated' ? context.data.history : undefined;
  const option = useMemo<EChartsOption | undefined>(() => {
    if (!history || history.length < 2) return undefined;
    const palette = getChartPalette(themeMode);
    const text = { color: palette.muted, fontSize: 10, fontFamily: 'JetBrains Mono, monospace' };
    const shown = features.slice(0, TREND_FEATURES);
    const current = history.findIndex((point) => point.execution_id === executionId);
    const thresholds = new Set(shown.map((feature) => feature.threshold));
    const threshold = thresholds.size === 1 ? shown[0]?.threshold : null;
    return {
      animationDuration: 150,
      grid: { top: 30, right: 16, bottom: 24, left: 44 },
      legend: { top: 0, left: 0, type: 'scroll', icon: 'roundRect', itemWidth: 10, itemHeight: 2, textStyle: text },
      tooltip: { trigger: 'axis', confine: true, backgroundColor: palette.tooltipBg, borderColor: palette.tooltipBorder, textStyle: { color: palette.text, fontSize: 11, fontFamily: 'JetBrains Mono, monospace' } },
      xAxis: { type: 'category', data: history.map((point) => fmtInstant(parseInstant(point.ended_at))), axisLine: { lineStyle: { color: palette.grid } }, axisLabel: { ...text, hideOverlap: true }, axisTick: { show: false } },
      yAxis: { type: 'value', splitNumber: 3, splitLine: { lineStyle: { color: palette.grid } }, axisLabel: text },
      series: shown.map((feature, index) => {
        const color = resolveColorToken(SERIES_CSS_VARS[index % SERIES_CSS_VARS.length], palette);
        return {
          name: feature.feature,
          type: 'line' as const,
          symbolSize: 5,
          connectNulls: false,
          lineStyle: { color, width: 1.75 },
          itemStyle: { color },
          data: history.map((point) => point.scores[feature.feature] ?? null),
          // The marks ride on the first series only: this execution's column, and the threshold when every shown feature shares one.
          ...(index === 0 && {
            markLine: {
              symbol: 'none',
              silent: true,
              label: { ...text, color: palette.text },
              data: [
                ...(current >= 0 ? [{ xAxis: current, label: { formatter: 'this execution' }, lineStyle: { color: palette.declare, type: 'solid' as const } }] : []),
                ...(typeof threshold === 'number' ? [{ yAxis: threshold, label: { formatter: 'threshold' }, lineStyle: { color: palette.warn, type: 'dashed' as const } }] : []),
              ],
            },
          }),
        };
      }),
    };
  }, [history, features, executionId, themeMode]);

  return (
    <div className="field" data-drift>
      <span className="label">Drift</span>
      <dl>
        <div className="fact">
          <dt>Method</dt>
          <dd>{report.method}</dd>
        </div>
        <div className="fact">
          <dt>Recorded verdict</dt>
          <dd>
            <StatusMark value={DRIFT_WORDS[report.verdict]} />
          </dd>
        </div>
        {context?.state === 'populated' && (
          <div className="fact">
            <dt>Window</dt>
            <dd>{context.data.window_start && context.data.window_end ? `${context.data.window_start} → ${context.data.window_end}` : 'no window recorded'}</dd>
          </div>
        )}
      </dl>
      <div className="scroll" role="region" aria-label="Drift features" tabIndex={0}>
        <table>
          <thead>
            <tr>
              <th>Feature</th>
              <th>Verdict</th>
              <th>Score</th>
              <th>Threshold</th>
            </tr>
          </thead>
          <tbody>
            {features.map((feature) => (
              <tr key={feature.feature} data-feature={feature.feature}>
                <td>{feature.feature}</td>
                <td>
                  <StatusMark value={DRIFT_WORDS[feature.verdict]} />
                </td>
                <td>{feature.score ?? '—'}</td>
                <td>{feature.threshold ?? '—'}</td>
              </tr>
            ))}
          </tbody>
        </table>
      </div>
      <span className="label">Recorded trend · same binding, oldest first</span>
      {option ? (
        <div className="trend" data-drift-trend>
          <EChart option={option} height={220} themeMode={themeMode} />
          {features.length > TREND_FEATURES && (
            <p className="hint">
              Showing {TREND_FEATURES} of {features.length} features, drifted first.
            </p>
          )}
        </div>
      ) : !context ? (
        <p className="hint" role="status">
          Reading the recorded history…
        </p>
      ) : context.state === 'populated' ? (
        <p className="hint">No earlier result of this binding is recorded, so there is no trend yet.</p>
      ) : context.state === 'empty' ? (
        <p className="hint">{context.reason}</p>
      ) : (
        <EmptyState state={context.state} title={`Window and history: ${context.problem.title}`} problem={context.problem} />
      )}
    </div>
  );
}
