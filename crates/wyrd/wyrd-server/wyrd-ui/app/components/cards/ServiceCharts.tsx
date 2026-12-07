/**
 * The Charts tab of one Service: the range, the population every chart reads
 * (the Service's recorded name, across every version), the family's charts
 * and the charts this version declares in ServiceSpec.charts, each drawn from
 * its own execution. Until the family saves a layout its charts are the four
 * starters; removing one saves the layout without it, and a saved layout,
 * empty included, replaces the starters. New chart saves to the family;
 * editing a declared chart registers the next version and keeps its typed
 * bindings. The editor's Preview runs the edited chart once in this
 * population and never gates saving. Open in Query carries the exact SQL,
 * binds and the Service name.
 */
import { useEffect, useRef, useState } from 'react';
import { useFetcher, useNavigate } from 'react-router';
import type { CardTypes, DashboardExecution } from 'wyrd-ai';
import { fmtYaml } from 'wyrd-ai-ui/format';
import type { ChartProps, Problem } from 'wyrd-ai-ui/loaders';
import { RANGES, dashboardOf, panelProps, type ChartDefinition, type Dashboard, type PanelRun } from '$lib/dashboards-host';
import { BIND_LABELS, STARTERS, declaredId, editedBindings, editedChart, nextMinor, runOf, startersDefinition, without } from '$lib/service-charts';
import type { ServiceSelection } from '$lib/service-host';
import { ProblemNotice, type ShownProblem } from '~/components/observe/Console';
import { PANEL, PanelChart } from '~/components/observe/DashboardGrid';
import { NOTE } from '~/components/repositories/parts';
import { Badge, Button, Drawer, Field, Input, KeyValueList, Notice, Select, Textarea, cn } from '~/components/ui/primitives';

/** What the Charts tab's loader read. */
export interface ServiceChartsData {
  readonly range: string;
  readonly selection: ServiceSelection;
  readonly spec: CardTypes.ServiceSpec;
  readonly defined: DashboardExecution | { problem: Problem };
  /** The family's saved dashboard, run; absent while the family has saved none. */
  readonly family?: DashboardExecution;
  /** The starters, run in place of a saved layout; a refusal is their problem. */
  readonly starters?: DashboardExecution | { problem: Problem };
}

/** What one of the tab's form actions answers with. */
export interface ChartsActed {
  readonly problem?: ShownProblem;
  readonly done?: string;
}

const NEW_SQL =
  'SELECT date_bin($3::interval, start_time_unix_nano) AS at, count(*) AS spans\nFROM bifrost.traces.spans\nWHERE start_time_unix_nano >= $1::timestamptz AND start_time_unix_nano < $2::timestamptz\nGROUP BY 1 ORDER BY 1';
const JSON_HEADERS = { 'content-type': 'application/json', accept: 'application/json' };
const CHART_HEIGHT = 220;
/** The editor form's id, so the drawer's footer submits it. */
const FORM = 'service-chart-editor';
const GRID = 'grid gap-3 md:grid-cols-2';
const HEADING = 'm-0 text-[14px] font-semibold text-[var(--text)]';
const MONO_FIELD = 'font-mono text-[12px]';
type Editing = { index: number } | { new: true };
/** The starter a family chart still is, for its fixed series colours and its source note. */
const starter = (id: string) => STARTERS.find((each) => each.id === id);

/** `base` is the tenant's root path; `back` is this page, where Query returns to. */
export function ServiceCharts({ base, back, range, selection, spec, defined, family, starters }: ServiceChartsData & { base: string; back: string }) {
  const navigate = useNavigate();
  const fetcher = useFetcher<ChartsActed>();
  const acted = fetcher.data;
  const service = selection.service.ref;
  const execution = 'problem' in defined ? undefined : defined;
  const declared = spec.charts ?? [];

  /** The family's charts as shown: the saved layout and its revision, else the starters, unsaved. */
  const saved = family?.asset ? dashboardOf(family.asset) : undefined;
  const shown =
    family?.asset && saved
      ? { runs: family.panels, layout: saved, asset: family.asset }
      : starters && !('problem' in starters)
        ? { runs: starters.panels, layout: startersDefinition() as Dashboard, asset: undefined }
        : undefined;

  /** The chart being edited: a declared one by index, a new family chart, or none. */
  const [editing, setEditing] = useState<Editing>();
  const editingDeclared = editing && 'index' in editing ? declared[editing.index] : undefined;
  /** The editor's fields, seeded from the chart being edited. */
  const [fields, setFields] = useState({ title: '', sql: '', type: 'timeseries', x: 'at', y: '', series: '', mark: 'line', unit: '' });
  const [previewed, setPreviewed] = useState<ChartProps | Problem>();
  const previewing = useRef<AbortController>(undefined);

  function edit(target: Editing) {
    setEditing(target);
    previewing.current?.abort();
    setPreviewed(undefined);
    const chart = 'index' in target ? (declared[target.index]?.chart as ChartDefinition | undefined) : undefined;
    const visual = chart?.visualization;
    setFields({
      title: 'index' in target ? (declared[target.index]?.title ?? '') : '',
      sql: chart && 'inline' in chart.query ? chart.query.inline.sql : NEW_SQL,
      type: visual?.type ?? 'timeseries',
      x: visual && 'x' in visual ? visual.x : 'at',
      y: visual && 'y' in visual ? [visual.y ?? []].flat().join(', ') : 'spans',
      series: visual?.type === 'timeseries' ? (visual.series ?? '') : '',
      mark: visual?.type === 'timeseries' && visual.mark === 'bar' ? 'bar' : 'line',
      unit: chart?.unit ?? '',
    });
  }
  // A saved chart closes the editor; a refused one keeps it and what was typed.
  useEffect(() => {
    if (acted?.done) setEditing(undefined);
  }, [acted]);

  /** The edited chart's bindings: its own typed ones while its SQL is unchanged; undefined when new SQL would drop one. */
  const bindings = editing ? editedBindings(editingDeclared?.chart as ChartDefinition | undefined, fields.sql) : [];
  const edited = editing && bindings ? editedChart(fields, bindings) : undefined;
  /** The declaration the editor would save, as the YAML the Card carries. */
  const preview = edited ? fmtYaml(editingDeclared ? { charts: [{ name: editingDeclared.name, title: fields.title, chart: edited }] } : { title: fields.title, chart: edited }) : '';
  const pageValues: Record<string, string> = execution ? { range_start: execution.range.from, range_end: execution.range.to, bucket: execution.bucket } : {};

  /** The edited chart's one preview, run in this Service's scope as this viewer. */
  async function runPreview() {
    if (!edited) return;
    previewing.current?.abort();
    const controller = (previewing.current = new AbortController());
    setPreviewed(undefined);
    const response = await fetch(`${base}/observe/dashboards/preview`, { method: 'POST', headers: JSON_HEADERS, body: JSON.stringify({ chart: edited, range: { last: range }, service: service.name }), signal: controller.signal }).catch(() => undefined);
    if (!response || controller.signal.aborted) return;
    const answer = (await response.json()) as (Pick<PanelRun, 'executed' | 'outcome'> & { chart?: ChartDefinition | null }) | Problem;
    setPreviewed('code' in answer ? answer : panelProps({ id: 'preview', title: fields.title || 'Preview', chart: answer.chart ?? edited, executed: answer.executed, outcome: answer.outcome }));
  }

  /** The exact SQL and binds in Query, keeping this Service's population across its versions. */
  const queryHref = (sql: string, params: readonly unknown[]) => `${base}/query?${new URLSearchParams({ sql, params: JSON.stringify(params), back, service_name: service.name })}`;
  const field = (name: keyof typeof fields) => ({ name, value: fields[name], onChange: (event: { currentTarget: { value: string } }) => setFields({ ...fields, [name]: event.currentTarget.value }) });
  const busy = fetcher.state !== 'idle';
  /** A refused save, said where the reader is: in the open editor, else above the charts. */
  const refusal = acted?.problem && <ProblemNotice problem={acted.problem}>{acted.problem.detail}</ProblemNotice>;

  return (
    <div className="flex flex-col gap-4">
      <div className="flex flex-wrap items-center gap-2">
        <Select
          aria-label="Range"
          className="w-auto"
          value={range}
          onChange={(event) => void navigate(`?${new URLSearchParams({ kind: 'Service', name: service.name, version: service.version, tab: 'charts', last: event.currentTarget.value })}`, { preventScrollReset: true })}
        >
          {RANGES.map((each) => (
            <option key={each} value={each}>
              Last {each}
            </option>
          ))}
        </Select>
        {execution && <Badge>bucket {execution.bucket} · auto</Badge>}
        <span className="font-mono text-[12px] text-[var(--muted)]" aria-label="Population">
          every chart: service_name = {service.name} · every version
        </span>
        <Button variant="primary" className="ml-auto" onClick={() => edit({ new: true })}>
          + New chart
        </Button>
      </div>

      {!editing && (refusal || (acted?.done && <Notice tone="ok" title={acted.done} />))}

      {'problem' in defined ? (
        <ProblemNotice problem={defined.problem} />
      ) : (
        <>
          <div>
            <h2 className={HEADING}>{shown?.asset ? `Saved to the ${service.name} family · ${shown.runs.length}` : 'Starter charts'}</h2>
            <p className={NOTE}>{shown?.asset ? 'Shared by every version · needs family write to change.' : 'Until the family saves its own layout · removing one saves it.'}</p>
          </div>
          {starters && 'problem' in starters ? (
            <ProblemNotice problem={starters.problem} />
          ) : shown?.runs.length ? (
            <section className={GRID} aria-label="Family charts">
              {shown.runs.map((run) => (
                <div key={run.id} className="flex min-w-0 flex-col gap-1.5">
                  <article className={PANEL}>
                    <PanelChart chart={panelProps(run)} height={CHART_HEIGHT} queryHref={queryHref} colors={shown.asset ? undefined : starter(run.id)?.colors} note={shown.asset ? undefined : starter(run.id)?.source} />
                  </article>
                  <fetcher.Form method="post" className="flex justify-end">
                    <input type="hidden" name="intent" value="layout" />
                    <input type="hidden" name="service" value={service.name} />
                    <input type="hidden" name="removed" value={run.title ?? run.id} />
                    <input type="hidden" name="definition" value={JSON.stringify(without(shown.layout, run.id))} />
                    {shown.asset && (
                      <>
                        <input type="hidden" name="dashboard" value={shown.asset.summary.id} />
                        <input type="hidden" name="base_revision" value={shown.asset.revision} />
                        <input type="hidden" name="title" value={shown.asset.title} />
                      </>
                    )}
                    <Button type="submit" variant="ghost" size="xs" disabled={busy}>
                      Remove {run.title}
                    </Button>
                  </fetcher.Form>
                </div>
              ))}
            </section>
          ) : (
            shown && <p className={NOTE}>The {service.name} family's saved layout has no charts. + New chart adds one for every version.</p>
          )}
        </>
      )}

      <div>
        <h2 className={HEADING}>Defined in ServiceSpec.charts · {declared.length}</h2>
        <p className={NOTE}>Versioned with {service.name} · edit opens a new version.</p>
      </div>
      {declared.length ? (
        <section className={GRID} aria-label="Declared charts">
          {declared.map((chart, index) => {
            const run = runOf(execution, declaredId(index));
            return (
              <div key={chart.name} className="flex min-w-0 flex-col gap-1.5" data-chart={chart.name}>
                {run && (
                  <article className={PANEL}>
                    <PanelChart chart={panelProps(run)} height={CHART_HEIGHT} queryHref={queryHref} note={`ServiceSpec.charts · ${chart.name}`} />
                  </article>
                )}
                <div className="flex justify-end">
                  <Button variant="ghost" size="xs" onClick={() => edit({ index })}>
                    Edit {chart.title}
                  </Button>
                </div>
              </div>
            );
          })}
        </section>
      ) : (
        <p className={NOTE}>This version declares no charts.</p>
      )}

      {editing && (
        <Drawer
          open
          onOpenChange={(open) => {
            if (!open) setEditing(undefined);
          }}
          className="w-[600px]"
          title={editingDeclared ? `Edit chart · ${editingDeclared.name}` : 'New chart'}
          subtitle={editingDeclared ? 'declared' : `saved to the ${service.name} family`}
          footer={
            <>
              <Button onClick={() => setEditing(undefined)}>Cancel</Button>
              <Button type="submit" form={FORM} variant="primary" disabled={busy}>
                {editingDeclared ? `Save chart → registers ${service.name} v${nextMinor(service.version) ?? '?'}` : `Save to the ${service.name} family`}
              </Button>
            </>
          }
        >
          <fetcher.Form method="post" id={FORM} className="grid gap-4">
            <input type="hidden" name="intent" value={editingDeclared ? 'declare' : 'chart'} />
            <input type="hidden" name="service" value={service.name} />
            {!editingDeclared && shown && !shown.asset && <input type="hidden" name="starters" value={JSON.stringify(shown.layout)} />}
            <input type="hidden" name="name" value={service.name} />
            <input type="hidden" name="version" value={service.version} />
            {'index' in editing && <input type="hidden" name="index" value={editing.index} />}
            {refusal}
            <Field label="Title" required>
              <Input required {...field('title')} />
            </Field>
            <Field label="SQL" required>
              <Textarea className={MONO_FIELD} rows={8} required {...field('sql')} />
            </Field>
            <div className="grid grid-cols-3 gap-3">
              <Field label="Type">
                <Select {...field('type')}>
                  <option>timeseries</option>
                  <option>bar</option>
                  <option>stat</option>
                  <option>table</option>
                </Select>
              </Field>
              {fields.type === 'timeseries' && (
                <Field label="Mark">
                  <Select {...field('mark')}>
                    <option>line</option>
                    <option>bar</option>
                  </Select>
                </Field>
              )}
              <Field label="Unit">
                <Input {...field('unit')} />
              </Field>
            </div>
            <div className="grid grid-cols-3 gap-3">
              {(fields.type === 'timeseries' || fields.type === 'bar') && (
                <Field label="x">
                  <Input className={MONO_FIELD} {...field('x')} />
                </Field>
              )}
              {fields.type !== 'table' && (
                <Field label="y">
                  <Input className={MONO_FIELD} {...field('y')} />
                </Field>
              )}
              {fields.type === 'timeseries' && (
                <Field label="series">
                  <Input className={MONO_FIELD} {...field('series')} />
                </Field>
              )}
            </div>
            <pre
              aria-label="Chart definition"
              className="m-0 max-h-[240px] overflow-auto rounded-[2px] border border-[var(--border-soft)] bg-[var(--surface-2)] px-3 py-2.5 font-mono text-[12px] leading-[1.6] text-[var(--text)]"
            >
              {preview}
            </pre>
            <div className="grid gap-1.5">
              <p className="m-0 font-mono text-[11px] uppercase tracking-[0.06em] text-[var(--muted)]">Binds</p>
              {!bindings ? (
                <Notice tone="warn" title="This chart binds typed variables, which this editor cannot declare." detail="Restore its SQL, or change it in the Service declaration." />
              ) : bindings.length ? (
                <KeyValueList
                  items={bindings.map((bind, index) => ({
                    label: `$${index + 1}`,
                    mono: true,
                    value:
                      bind.binding === 'variable'
                        ? `${bind.name}: ${bind.value_type}${bind.default === undefined || bind.default === null ? '' : ` = ${JSON.stringify(bind.default)}`} · declared`
                        : `${pageValues[bind.binding] ?? ''} · ${BIND_LABELS[bind.binding]}`,
                  }))}
                />
              ) : (
                <p className={NOTE}>This SQL uses no page binds.</p>
              )}
            </div>
            <div className="grid justify-items-start gap-2">
              <Button type="button" disabled={!edited || !fields.sql.trim()} onClick={() => void runPreview()}>
                Preview
              </Button>
              {previewed && 'code' in previewed ? (
                <ProblemNotice problem={previewed} />
              ) : (
                previewed && (
                  <article className={cn(PANEL, 'w-full')}>
                    <PanelChart chart={previewed} height={CHART_HEIGHT} />
                  </article>
                )
              )}
            </div>
          </fetcher.Form>
        </Drawer>
      )}
    </div>
  );
}
