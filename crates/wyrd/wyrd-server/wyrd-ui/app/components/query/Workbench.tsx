import { useEffect, useRef, useState } from 'react';
import type { ReactNode } from 'react';
import { ArrowLeft, ChevronDown, ChevronRight, Copy, Download, PanelLeftClose, PanelLeftOpen, Play, Square } from 'lucide-react';
import type { AnalyticsExecution } from 'wyrd-ai';
import { rowsCsv, wyrdProblem, type Problem, type QueryParam, type QueryResult, type TableDescriptionWire, type TableListing } from 'wyrd-ai-ui/loaders';
import {
  EXAMPLES,
  LIMITS,
  PRESETS,
  bindCount,
  describedColumns,
  namespaces,
  queriedTable,
  rangeBinds,
  shownPage,
  writeQuery,
  type ChartSettings,
  type DescribedColumns,
  type Example,
  type QueryState,
  type QueryView,
  type Reopened,
  type Workbench as Opened,
} from '$lib/query-host';
import { LiveRecordTable } from '~/components/RecordTable';
import { TimePicker, type PickedRange, type Zone } from '~/components/TimePicker';
import { Badge, Button, EmptyState, Field, Input, KeyValueList, Modal, Notice, Section, Select, Tabs, cn } from '~/components/ui/primitives';
import { ChartBuilder } from './ChartBuilder';
import { ProfileView } from './ProfileView';
import { SchemaBrowser } from './SchemaBrowser';
import { SqlEditor } from './SqlEditor';
import { CODE, EYEBROW, FOCUS, HINT, SIDE_HEAD, SubHead, TABLE, TD, TH, kv } from './parts';

type BindType = 'string' | 'number' | 'boolean' | 'null';
const BIND_TYPES: readonly BindType[] = ['string', 'number', 'boolean', 'null'];
/** The Service population the server resolved for a scoped Run. */
type Population = NonNullable<NonNullable<AnalyticsExecution['executed']>['population']>;
/** What the last Run answered: its request and result, or its refusal. */
interface Ran {
  run?: { sql: string; params: readonly QueryParam[]; limit: number };
  result?: QueryResult;
  problem?: Problem;
  population?: Population | null;
}
/** What a Save answered: the saved asset at its new revision. */
interface Saved {
  id: string;
  kind: 'query' | 'chart';
  revision: number;
  title: string;
}
/** The working state the URL follows. */
interface Work {
  sql: string;
  example?: Example;
  binds: readonly QueryParam[];
  ranged: boolean;
  range: PickedRange;
  limit: QueryState['limit'];
  view: QueryView;
  request?: string;
}
type Listing = { prefix: string; tables: TableListing['tables']; more: boolean; problem?: Problem };

const TABS: readonly { id: QueryView | 'history'; label: ReactNode; disabled?: boolean }[] = [
  { id: 'table', label: 'Results' },
  { id: 'chart', label: 'Chart' },
  { id: 'details', label: 'Details' },
  { id: 'profile', label: 'Profile' },
  { id: 'history', label: <span title="Query history is not available yet">History</span>, disabled: true },
];
const SOURCE: Record<string, string> = { iceberg: 'published Iceberg snapshot', hot_sealed: 'sealed, not yet published', live_tail: 'live rows from online Scribes' };
const MISSING = 'WYRD_VALA_404_QUERY_PROFILE_NOT_FOUND';
/** The header's controls share the time picker's height and never shrink or wrap their label. */
const BAR = 'h-[34px] shrink-0 whitespace-nowrap';
const ICON = 'h-3.5 w-3.5';
const BIND = 'h-7 w-auto px-1.5 font-mono text-[12px]';

const count = (n: number) => n.toLocaleString('en-US');
const typeOf = (value: QueryParam): BindType => (value === null ? 'null' : typeof value === 'number' ? 'number' : typeof value === 'boolean' ? 'boolean' : 'string');
/** `text` as a `type` bind: a number from its digits (empty is null), a boolean from `true`, null for null. */
const typed = (text: string, type: BindType): QueryParam =>
  type === 'string' ? text : type === 'number' ? (text.trim() === '' || !Number.isFinite(Number(text)) ? null : Number(text)) : type === 'boolean' ? text === 'true' : null;
/** What a scoped Run kept, as the server reports it: a Service family by name, or one exact version and its components. */
const populated = (population: Population) =>
  population.mode === 'family'
    ? `service_name = ${population.service_name} · every version`
    : `${population.service.name}@${population.service.version} · ${population.component_uids.length} declared component${population.component_uids.length === 1 ? '' : 's'}`;
const opening = (tables: Opened['tables']): Listing => (tables.ok ? { prefix: '', ...shownPage(tables.value) } : { prefix: '', tables: [], more: false, problem: tables.problem });

function download(name: string, type: string, text: string) {
  const link = document.createElement('a');
  link.href = URL.createObjectURL(new Blob([text], { type }));
  link.download = name;
  link.click();
  setTimeout(() => URL.revokeObjectURL(link.href));
}

/** A view with nothing to show yet; `detail` is the stable code that explains why. */
function Blank({ title, detail }: { title: string; detail?: string }) {
  return (
    <div role="status" className="rounded-[2px] border border-[var(--border)] bg-[var(--surface)]">
      <EmptyState title={title} description={detail && <code className="font-mono text-[11.5px]">{detail}</code>} />
    </div>
  );
}

/** The stable problem that refused a view: its title, detail, code and remediation. */
function Refused({ problem, detail = problem.detail }: { problem: Problem; detail?: string }) {
  return <Notice tone="danger" title={problem.title} detail={detail} code={problem.code} remediation={problem.remediation} />;
}

function Outcome({ outcome }: { outcome: QueryResult['terminal']['outcome'] }) {
  return outcome === 'success' ? <Badge tone="ok">✓ {outcome}</Badge> : outcome === 'degraded' ? <Badge tone="warn">△ {outcome}</Badge> : <Badge tone="danger">✕ {outcome}</Badge>;
}

/**
 * The Query workbench: the schema browser and examples beside the SQL panel,
 * and Results, Chart, Details and Profile over the one bounded result a Run
 * returned. Opening the page never runs SQL. Run sends the SQL once, bounded
 * by Limit and profiled; switching views, examples, range or limit reads
 * nothing, and the Profile view shows that same run's profile. A profile
 * named in the URL is reopened from history without running anything.
 */
export function Workbench({ data, base }: { data: Opened & { state: QueryState; saved?: Reopened | { problem: Problem } }; base: string }) {
  const reopenedAs = data.saved && !('problem' in data.saved) ? data.saved : undefined;
  const [work, setWork] = useState<Work>(() => ({ ...data.state, binds: data.state.params }));
  const { sql, example, ranged, range, limit, view } = work;
  const [zone, setZone] = useState<Zone>('utc');
  const [schemaOpen, setSchemaOpen] = useState(false);
  /** Whether a wide screen hides the schema sidebar so SQL and results take the full width. */
  const [schemaHidden, setSchemaHidden] = useState(false);

  /** Binds as many as the SQL references, missing ones null. */
  const shownBinds = Array.from({ length: bindCount(sql) }, (_, at) => work.binds[at] ?? null);
  /** Each bind's chosen type: its value's, until the reader picks another; an emptied number stays a number. */
  const [types, setTypes] = useState<readonly BindType[]>([]);
  const shownTypes = shownBinds.map((value, at) => (value === null && types[at] ? types[at] : typeOf(value)));

  // The chart settings of the current result, kept across views; a new run or example starts them again.
  // A reopened chart's settings are where each run's chart starts.
  const [chart, setChart] = useState<ChartSettings | undefined>(reopenedAs?.chart);
  // Save: the asset this work was reopened from or last saved as.
  const [savedAs, setSavedAs] = useState<Saved | undefined>(reopenedAs && { id: reopenedAs.id, kind: reopenedAs.kind, revision: reopenedAs.revision, title: reopenedAs.title });
  const [savedChart, setSavedChart] = useState<ChartSettings | undefined>(reopenedAs?.chart);
  const [saveOpen, setSaveOpen] = useState(false);
  const [saveTitle, setSaveTitle] = useState(reopenedAs?.title ?? '');
  const [saveProblem, setSaveProblem] = useState<Problem>();
  const [saving, setSaving] = useState(false);

  // The URL follows the working state without a navigation, so nothing is read again.
  const state: QueryState = { sql, example, params: shownBinds, ranged, range, limit, view, request: work.request, back: data.state.back, service: data.state.service, asset: savedAs?.id };
  const search = writeQuery(state).toString();
  const written = useRef(search);
  useEffect(() => {
    if (written.current === search) return;
    written.current = search;
    window.history.replaceState(window.history.state, '', `?${search}`);
  }, [search]);
  const href = (next: Partial<QueryState>) => `?${writeQuery({ ...state, ...next })}`;

  /** One page-scoped operation as JSON: its value, or the `problem` that refused it. */
  async function post<T>(operation: string, body: Record<string, string>, signal?: AbortSignal): Promise<T & { problem?: Problem }> {
    const response = await fetch(`${base}/api/${operation}`, { method: 'POST', headers: { 'content-type': 'application/json', accept: 'application/json' }, body: JSON.stringify(body), signal });
    return (await response.json()) as T & { problem?: Problem };
  }

  // Described tables by key: the page load's, then each one the reader opens, read once.
  const [described, setDescribed] = useState<Record<string, DescribedColumns | Problem | 'loading'>>(() =>
    data.described ? { [data.described.key]: data.described.result.ok ? describedColumns(data.described.result.value) : data.described.result.problem } : {}
  );
  async function describe(namespace: string, name: string) {
    const key = `${namespace}.${name}`;
    if (described[key]) return;
    setDescribed((current) => ({ ...current, [key]: 'loading' }));
    try {
      const answer = await post<{ described?: TableDescriptionWire }>('describe', { namespace, name });
      const entry = answer.problem ?? (answer.described ? describedColumns(answer.described) : wyrdProblem('upstream', `${key} could not be described`));
      setDescribed((current) => ({ ...current, [key]: entry }));
    } catch {
      // The read was not answered; opening the table again asks once more.
      setDescribed(({ [key]: _unanswered, ...rest }) => rest);
    }
  }
  function describeQueried(text: string) {
    const table = queriedTable(text);
    if (table) void describe(table.namespace, table.name);
  }
  const table = queriedTable(sql);
  const queried = table && `${table.namespace}.${table.name}`;

  // The schema browser's tables: the opening page, then each searched or next page read on request.
  const [listing, setListing] = useState<Listing>(() => opening(data.tables));
  // The newest table read owns the listing; `readingTables` is whether one is in flight.
  const tablesRead = useRef(0);
  const readingTables = useRef(false);
  /**
   * Read one page of tables: the first whose `namespace.table` starts with
   * `prefix`, or the one after those listed. A later read supersedes this one,
   * so a slow answer never replaces a newer search or appends to its tables.
   */
  async function readTables(prefix: string, after = '') {
    const read = ++tablesRead.current;
    readingTables.current = true;
    try {
      const answer = await post<{ tables?: TableListing }>('tables', { prefix, after });
      if (read !== tablesRead.current) return;
      if (!answer.tables) {
        setListing({ prefix, tables: [], more: false, problem: answer.problem ?? wyrdProblem('upstream', 'the tables could not be listed') });
        return;
      }
      const page = shownPage(answer.tables);
      setListing((current) => ({ prefix, tables: after ? [...current.tables, ...page.tables] : page.tables, more: page.more }));
    } catch {
      // The read was not answered; the listing stays as it was.
    } finally {
      if (read === tablesRead.current) readingTables.current = false;
    }
  }
  const moreTables = () => {
    // A press while a page is being read would append it twice, or replace a search not yet answered.
    if (readingTables.current) return;
    const last = listing.tables.at(-1);
    if (last) void readTables(listing.prefix, `${last.namespace}.${last.name}`);
  };

  const editor = useRef<HTMLTextAreaElement>(null);
  /** Put `text` at the SQL caret, over any selection, and leave the caret after it. */
  function insert(text: string) {
    const area = editor.current;
    const from = area?.selectionStart ?? sql.length;
    const to = area?.selectionEnd ?? sql.length;
    setWork((current) => ({ ...current, sql: current.sql.slice(0, from) + text + current.sql.slice(to) }));
    // The caret moves once the textarea holds the new SQL.
    requestAnimationFrame(() => {
      area?.focus();
      area?.setSelectionRange(from + text.length, from + text.length);
    });
  }

  function pickExample(next: Example) {
    setWork((current) => ({ ...current, example: next, sql: next.sql, binds: rangeBinds(next.sql, [], current.range), ranged: true }));
    setTypes([]);
    setChart(undefined);
    describeQueried(next.sql);
  }
  function applyRange(next: PickedRange, nextZone: Zone) {
    setZone(nextZone);
    const following = rangeBinds(sql, ranged ? [] : shownBinds, next);
    setWork((current) => ({ ...current, range: next, ranged: true, binds: following.map((value, at) => (ranged || at < 2 ? value : (shownBinds[at] ?? value))) }));
  }
  /** One bind edited, as text or as a new type; the URL follows without reading anything. */
  function editBind(at: number, text: string, type = shownTypes[at]) {
    setTypes(shownTypes.map((each, index) => (index === at ? type : each)));
    setWork((current) => ({ ...current, ranged: false, binds: shownBinds.map((each, index) => (index === at ? typed(text, type) : each)) }));
  }

  // Run and cancel.
  const [ran, setRan] = useState<Ran>();
  const [cancelled, setCancelled] = useState(false);
  const [running, setRunning] = useState(false);
  /** Whether a Run was ever sent; from then on the Profile view is that run's, never the reopened one. */
  const [started, setStarted] = useState(false);
  const active = useRef<AbortController | undefined>(undefined);
  useEffect(() => () => active.current?.abort(), []);
  async function run() {
    if (active.current) return;
    const controller = new AbortController();
    active.current = controller;
    setRunning(true);
    setCancelled(false);
    // This run supersedes a profile reopened from history, and the URL no longer names it.
    setStarted(true);
    setWork((current) => ({ ...current, request: undefined }));
    // A relative range resolves when the Run is sent, so "last 6 hours" ends now.
    const params = ranged && 'last' in range ? rangeBinds(sql, shownBinds, range) : shownBinds;
    let answer: Ran;
    try {
      answer = await post<Ran>('run', { sql, params: JSON.stringify(params), limit: String(limit), ...(data.state.service ? { service_name: data.state.service } : {}) }, controller.signal);
    } catch {
      answer = { problem: wyrdProblem('upstream', 'The run was not answered') };
    }
    // A cancelled run keeps no result, and a later run owns the page by then.
    if (active.current !== controller) return;
    active.current = undefined;
    setRunning(false);
    setRan(answer);
    setChart(savedAs?.kind === 'chart' ? savedChart : undefined);
    if (answer.result) setWork((current) => ({ ...current, request: answer.result?.terminal.profile?.request_id ?? undefined }));
  }
  function cancel() {
    active.current?.abort();
    active.current = undefined;
    setCancelled(true);
    setRunning(false);
  }

  async function save(kind: Saved['kind']) {
    setSaving(true);
    setSaveProblem(undefined);
    const answer = await post<{ saved?: Saved }>('save', {
      kind,
      title: saveTitle,
      sql,
      params: JSON.stringify(shownBinds),
      ranged: String(ranged),
      limit: String(limit),
      ...(chart ? { chart: JSON.stringify(chart) } : {}),
      ...(savedAs ? { asset: savedAs.id, asset_kind: savedAs.kind, base_revision: String(savedAs.revision) } : {}),
    }).catch(() => ({ saved: undefined, problem: undefined }));
    setSaving(false);
    if (answer.saved) {
      setSavedAs(answer.saved);
      if (kind === 'chart') setSavedChart(chart);
    } else setSaveProblem(answer.problem ?? wyrdProblem('upstream', 'The save was not answered'));
  }

  const result = cancelled ? undefined : ran?.result;
  const problem = cancelled ? undefined : ran?.problem;
  const terminal = result?.terminal;
  // The run's own profile, or the one the URL reopened until a Run is sent.
  const ranProfile = terminal?.profile ?? undefined;
  const history = started ? undefined : data.history;
  const title = example && sql === example.sql ? example.title : 'Authored SQL';
  const Disclosure = schemaOpen ? ChevronDown : ChevronRight;
  const Rail = schemaHidden ? PanelLeftOpen : PanelLeftClose;

  return (
    <div className={cn('grid min-h-screen text-[13px] text-[var(--text)] max-[900px]:min-h-0 max-[900px]:grid-cols-1', schemaHidden ? 'grid-cols-1' : 'grid-cols-[296px_minmax(0,1fr)]')}>
      {/* Below 900px the schema browser and examples fold behind this control so SQL and results get the full width. */}
      <button
        className={cn(
          'hidden min-h-10 w-full cursor-pointer items-center gap-2 border-0 border-b border-[var(--border)] bg-[var(--nav-surface)] px-4 py-2 text-left text-[13px] font-semibold whitespace-nowrap text-[var(--text)] max-[900px]:flex',
          FOCUS
        )}
        type="button"
        aria-expanded={schemaOpen}
        aria-controls="query-schema"
        onClick={() => setSchemaOpen((open) => !open)}
      >
        <Disclosure className={cn(ICON, 'shrink-0 text-[var(--muted)]')} aria-hidden="true" />
        Schema and examples<span className={cn(HINT, 'ml-auto min-w-0 truncate')}>bifrost · {title}</span>
      </button>
      <aside
        id="query-schema"
        className={cn(
          'sticky top-0 flex h-screen flex-col border-r border-[var(--border)] bg-[var(--nav-surface)]',
          'max-[900px]:static max-[900px]:h-auto max-[900px]:max-h-[70vh] max-[900px]:border-r-0 max-[900px]:border-b',
          !schemaOpen && 'max-[900px]:hidden',
          schemaHidden && 'min-[901px]:hidden'
        )}
        aria-label="Schema browser"
      >
        <SchemaBrowser
          namespaces={namespaces(listing.tables)}
          problem={listing.problem}
          more={listing.more}
          described={described}
          queried={queried}
          onDescribe={(namespace, name) => void describe(namespace, name)}
          onSearch={(text) => void readTables(text && !text.startsWith('bifrost.') ? `bifrost.${text}` : text)}
          onMore={moreTables}
          onInsert={insert}
        />
        <div className={cn(SIDE_HEAD, 'border-t')}>
          <span className={EYEBROW}>Examples</span>
        </div>
        <nav className="flex max-h-[34%] shrink-0 flex-col overflow-auto" aria-label="Example queries">
          {EXAMPLES.map((each) => {
            const on = example?.id === each.id && sql === each.sql;
            return (
              <a
                key={each.id}
                className={cn(
                  'flex flex-col gap-0.5 border-b border-[var(--border-soft)] px-3.5 py-2 text-[var(--text)] no-underline hover:bg-[var(--surface-hover)]',
                  FOCUS,
                  on && 'bg-[var(--declare-soft)] shadow-[inset_2px_0_0_var(--declare)] hover:bg-[var(--declare-soft)]'
                )}
                aria-current={on ? 'true' : undefined}
                href={href({ example: each, sql: each.sql, ranged: true, request: undefined })}
                onClick={(event) => {
                  event.preventDefault();
                  pickExample(each);
                }}
              >
                <b className="text-[12.5px] font-semibold">{each.title}</b>
                <span className={HINT}>{each.tables}</span>
              </a>
            );
          })}
        </nav>
      </aside>

      <section className="min-w-0" aria-label="Query">
        <header className="flex flex-wrap items-center gap-2 min-[1280px]:flex-nowrap border-b border-[var(--border)] px-6 py-3.5 max-[900px]:px-4 max-[900px]:py-3">
          <Button
            variant="ghost"
            className={cn(BAR, 'w-[34px] px-0 max-[900px]:hidden')}
            type="button"
            aria-expanded={!schemaHidden}
            aria-controls="query-schema"
            aria-label="Schema and examples"
            title={schemaHidden ? 'Show schema and examples' : 'Hide schema and examples'}
            onClick={() => setSchemaHidden((hidden) => !hidden)}
          >
            <Rail className="h-4 w-4" aria-hidden="true" />
          </Button>
          <h1 className="m-0 mr-2 shrink-0 text-[20px] font-semibold tracking-[-0.02em] text-[var(--text)]">Query</h1>
          <span className="min-w-0 truncate text-[var(--muted)]">{title}</span>
          {data.state.back && (
            <a className="inline-flex shrink-0 items-center gap-1 whitespace-nowrap text-[var(--declare)] no-underline hover:underline" href={data.state.back}>
              <ArrowLeft className={ICON} aria-hidden="true" /> Back
            </a>
          )}
          <span className="flex-1" />
          <div className="shrink-0">
            <TimePicker range={range} zone={zone} presets={PRESETS} onApply={applyRange} />
          </div>
          <label className="flex shrink-0 items-center gap-2 whitespace-nowrap text-[var(--muted)]">
            Limit
            <Select
              className={cn(BAR, 'w-auto font-mono tabular-nums')}
              value={limit}
              aria-label="Row limit (max_rows)"
              onChange={(event) => setWork((current) => ({ ...current, limit: LIMITS.find((each) => String(each) === event.target.value) ?? current.limit }))}
            >
              {LIMITS.map((each) => (
                <option key={each} value={each}>
                  {count(each)}
                </option>
              ))}
            </Select>
          </label>
          <Button className={BAR} type="button" onClick={() => void navigator.clipboard?.writeText(sql)}>
            <Copy className={ICON} aria-hidden="true" /> Copy SQL
          </Button>
          <Button className={BAR} type="button" aria-haspopup="dialog" onClick={() => setSaveOpen(true)}>
            Save
          </Button>
          {running ? (
            <>
              <Button className={BAR} type="button" onClick={cancel}>
                <Square className={ICON} aria-hidden="true" /> Cancel
              </Button>
              <Button variant="primary" className={BAR} type="button" disabled>
                Running…
              </Button>
            </>
          ) : (
            <Button variant="primary" className={BAR} type="button" onClick={() => void run()}>
              <Play className={ICON} aria-hidden="true" /> Run <kbd className="font-mono text-[11px] font-normal opacity-70">⌘↵</kbd>
            </Button>
          )}
        </header>

        <Modal
          open={saveOpen}
          onOpenChange={setSaveOpen}
          title="Save"
          footer={
            <>
              <Button type="submit" form="query-save" disabled={saving}>
                {savedAs?.kind === 'query' ? 'Save query revision' : 'Save query'}
              </Button>
              <Button type="button" disabled={saving || !chart || !saveTitle.trim()} title={chart ? undefined : 'Run the query and open Chart first'} onClick={() => void save('chart')}>
                {savedAs?.kind === 'chart' ? 'Save chart revision' : 'Save chart'}
              </Button>
            </>
          }
        >
          <form
            id="query-save"
            className="grid gap-3"
            aria-label="Save"
            onSubmit={(event) => {
              event.preventDefault();
              void save('query');
            }}
          >
            <Field label="Title" required>
              <Input value={saveTitle} required maxLength={200} onChange={(event) => setSaveTitle(event.target.value)} />
            </Field>
            {saveProblem ? (
              <Refused problem={saveProblem} detail={saveProblem.status === 409 ? 'Saved by someone else since you opened it; your draft is kept.' : saveProblem.detail} />
            ) : (
              savedAs && <Notice tone="ok" title={`Saved ${savedAs.title}`} detail={`${savedAs.kind} revision ${savedAs.revision}`} />
            )}
          </form>
        </Modal>

        <div className="flex flex-col gap-4 px-6 pt-5 pb-8 max-[900px]:px-4 max-[900px]:pt-4 max-[900px]:pb-6">
          {data.saved && 'problem' in data.saved && <Notice tone="danger" title="The saved query could not be opened" code={data.saved.problem.code} detail={data.saved.problem.detail} />}

          <Section aria-label="SQL" title="SQL" padded={false} actions={<span className={HINT}>one read-only SELECT · server deadline 2 h</span>}>
            <SqlEditor ref={editor} value={sql} onChange={(next) => setWork((current) => ({ ...current, sql: next }))} onRun={() => void run()} />
            {shownBinds.length > 0 && (
              <div className="flex flex-wrap items-center gap-x-4 gap-y-1.5 border-t border-[var(--border-soft)] px-4 py-2 font-mono text-[11.5px]" role="group" aria-label="Bind values">
                {shownBinds.map((value, at) => {
                  const type = shownTypes[at];
                  const text = value === null ? '' : String(value);
                  return (
                    <span className="inline-flex max-w-full items-center gap-1" key={at}>
                      <b className="mr-1 font-normal text-[var(--declare)]">${at + 1}</b>
                      {type === 'boolean' ? (
                        <Select className={BIND} aria-label={`Bind $${at + 1}`} value={String(value)} onChange={(event) => editBind(at, event.target.value)}>
                          <option value="true">true</option>
                          <option value="false">false</option>
                        </Select>
                      ) : (
                        <Input
                          className={cn(BIND, 'min-w-0')}
                          type={type === 'number' ? 'number' : 'text'}
                          value={text}
                          placeholder="NULL"
                          disabled={type === 'null'}
                          size={Math.max(4, text.length)}
                          aria-label={`Bind $${at + 1}`}
                          onChange={(event) => editBind(at, event.target.value)}
                        />
                      )}
                      <Select className={cn(BIND, 'text-[var(--muted)]')} aria-label={`Bind $${at + 1} type`} value={type} onChange={(event) => editBind(at, text, event.target.value as BindType)}>
                        {BIND_TYPES.map((each) => (
                          <option key={each} value={each}>
                            {each}
                          </option>
                        ))}
                      </Select>
                    </span>
                  );
                })}
                {ranged && <span className={cn(HINT, 'ml-auto')}>$1 and $2 bind the time range{bindCount(sql) >= 3 ? ', $3 its bucket' : ''}</span>}
              </div>
            )}
            {data.state.service && (
              <p className={cn(HINT, 'border-t border-[var(--border-soft)] px-4 py-2')} aria-label="Population">
                Every scan keeps only rows recorded under the Service <span className="text-[var(--text)]">{data.state.service}</span>, in every version: rows whose service_name is that name. Your own access to
                each table still applies.
                {ran?.population && <span role="status"> {populated(ran.population)}</span>}
              </p>
            )}
          </Section>

          <section aria-label="Results">
            <div className="mb-3 flex flex-wrap items-center gap-x-3 gap-y-1 border-b border-[var(--border)]">
              <Tabs
                aria-label="Result views"
                className="border-b-0"
                tabs={TABS}
                value={view}
                onChange={(id) => {
                  if (id !== 'history') setWork((current) => ({ ...current, view: id }));
                }}
              />
              {running ? (
                <span className={cn(HINT, 'ml-auto')} role="status">
                  Running · max_rows {count(limit)}
                </span>
              ) : cancelled ? (
                <span className={cn(HINT, 'ml-auto')} role="status">
                  Cancelled; no result was kept.
                </span>
              ) : result && terminal ? (
                <>
                  <span className={cn(HINT, 'ml-auto inline-flex items-center gap-1.5 tabular-nums')} role="status">
                    <Outcome outcome={terminal.outcome} /> · {count(terminal.row_count)} rows · {terminal.query_class} · max_rows {count(ran?.run?.limit ?? limit)}
                  </span>
                  <Button size="xs" type="button" onClick={() => download('query.csv', 'text/csv;charset=utf-8', rowsCsv(result, result.columns.map((column) => column.name)))}>
                    <Download className="h-3 w-3" aria-hidden="true" /> CSV
                  </Button>
                  <Button size="xs" type="button" onClick={() => download('query.json', 'application/json', JSON.stringify({ columns: result.columns, rows: result.rows }))}>
                    <Download className="h-3 w-3" aria-hidden="true" /> JSON
                  </Button>
                </>
              ) : (
                problem && (
                  <span className="ml-auto" role="status">
                    <Badge tone="danger" className="font-mono">✕ {problem.code}</Badge>
                  </span>
                )
              )}
            </div>

            {view === 'profile' ? (
              ranProfile ? (
                <ProfileView profile={ranProfile} />
              ) : history?.ok ? (
                <ProfileView profile={history.value.profile} recordedAt={history.value.recorded_at} />
              ) : history && history.problem.code === MISSING ? (
                <Blank title="No profile is retained for this request: it was not recorded, or it is past retention." detail={history.problem.code} />
              ) : history ? (
                <Refused problem={history.problem} />
              ) : problem ? (
                <Blank title="The run returned no profile: it failed before its terminal." detail={problem.code} />
              ) : running ? (
                <Blank title="Running; the profile follows the run's terminal." />
              ) : cancelled ? (
                <Blank title="Cancelled; no profile was kept." />
              ) : result ? (
                <Blank title="The run returned no profile." />
              ) : (
                <Blank title="Run the query to profile it." />
              )
            ) : running ? (
              <Blank title="Running the query" />
            ) : cancelled ? (
              <Blank title="Cancelled; no result was kept." />
            ) : problem ? (
              <Refused problem={problem} />
            ) : !result ? (
              <Blank title="Run the query to see its rows." />
            ) : view === 'chart' ? (
              <ChartBuilder sql={ran?.run?.sql ?? sql} params={ran?.run?.params ?? shownBinds} result={result} start={example?.chart} title={example?.title} chart={chart} onChart={setChart} />
            ) : view === 'details' ? (
              <div className="grid grid-cols-[repeat(auto-fit,minmax(min(100%,340px),1fr))] items-start gap-4">
                <Section aria-label="Terminal frame" title="Terminal" padded={false} actions={<Outcome outcome={result.terminal.outcome} />}>
                  <KeyValueList
                    className="px-4 py-3.5"
                    items={[
                      kv('outcome', result.terminal.outcome),
                      kv('query_class', result.terminal.query_class),
                      kv('row_count', result.terminal.row_count),
                      kv('warnings', result.terminal.warnings.length ? result.terminal.warnings.join(', ') : 'none'),
                    ]}
                  />
                  <SubHead title="source_completion" />
                  <table className={TABLE}>
                    <tbody>
                      {(result.terminal.source_completion ?? []).map((source) => (
                        <tr key={source.source}>
                          <td className={TD}>
                            {source.source} <span className="text-[11px] text-[var(--muted)]">{SOURCE[source.source] ?? ''}</span>
                          </td>
                          <td className={cn(TD, 'text-right')}>{source.outcome === 'complete' ? <Badge tone="ok">✓ complete</Badge> : <Badge tone="danger">✕ unavailable</Badge>}</td>
                        </tr>
                      ))}
                    </tbody>
                  </table>
                </Section>
                <Section aria-label="Request" title="Request" padded={false} actions={<span className={HINT}>bifrost.query</span>}>
                  <KeyValueList
                    className="px-4 py-3.5"
                    items={[
                      ...(ran?.run?.params ?? []).map((value, at) => kv(`$${at + 1}`, JSON.stringify(value))),
                      kv('deadline_ms', 'unset · server default 2 h'),
                      kv('max_rows', count(ran?.run?.limit ?? limit)),
                      kv('max_bytes', 'unset'),
                      kv('profile', 'true'),
                    ]}
                  />
                  <SubHead title="Same read from the CLI" />
                  <pre className={CODE}>wyrd query --file query.sql --format jsonl</pre>
                </Section>
                <Section aria-label="Columns" title="Columns" padded={false} actions={<span className={HINT}>{result.columns.length} · engine order</span>}>
                  {/* A long data_type widens this table past a phone; it scrolls inside its panel. */}
                  <div className="overflow-x-auto">
                    <table className={TABLE}>
                      <thead>
                        <tr>
                          <th scope="col" className={TH}>
                            name
                          </th>
                          <th scope="col" className={TH}>
                            data_type
                          </th>
                          <th scope="col" className={TH}>
                            nullable
                          </th>
                        </tr>
                      </thead>
                      <tbody>
                        {result.columns.map((column, at) => (
                          <tr key={at}>
                            <td className={TD}>{column.name}</td>
                            <td className={TD}>{column.data_type}</td>
                            <td className={TD}>{column.nullable ? 'yes' : 'no'}</td>
                          </tr>
                        ))}
                      </tbody>
                    </table>
                  </div>
                </Section>
              </div>
            ) : result.rows.length ? (
              <LiveRecordTable dense table={{ input: { sql: ran?.run?.sql ?? sql }, result: { state: 'populated', data: { rows: result } } }} />
            ) : (
              <Blank title="The SQL returned no rows." />
            )}
          </section>
        </div>
      </section>
    </div>
  );
}
