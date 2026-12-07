/**
 * What an exact Service, Model or Data version declares, drawn from the Card
 * and file manifest the page already read. Nothing here reads telemetry or
 * results, so nothing here is a health verdict: those are links to Observe
 * and Verify.
 */
import type { ReactNode } from 'react';
import { Link } from 'react-router';
import type { CardTypes } from 'wyrd-ai';
import type { ArtifactTableProps } from 'wyrd-ai-ui/cards';
import { fmtShortId, fmtYaml } from 'wyrd-ai-ui/format';
import type { AbsoluteRange, RegisteredCard } from 'wyrd-ai-ui/loaders';
import { writeDetail } from '$lib/cards-host';
import type { ServiceBinding, ServiceSelection } from '$lib/service-host';
import { VERIFY_WINDOW } from '$lib/subject-host';
import { CONTROL, DataTable, LINK, MONO, SUB, TD } from '~/components/repositories/parts';
import { EmptyState, KeyValueList, Section, cn } from '~/components/ui/primitives';
import { Copy, EYEBROW, MUTED, unsettled } from './CardPanels';

type Component = ServiceSelection['components'][number];

/** One box of a declared graph: a heading line, an optional eyebrow above and a detail below. */
const NODE = 'grid min-w-[180px] gap-0.5 rounded-[2px] border border-[var(--border)] bg-[var(--surface)] px-3 py-2 text-[13px] text-[var(--text)] no-underline';
/** The box the graph is about. */
const SELF = 'border-[var(--selected-border)] bg-[var(--selected)]';
const COLUMN = 'flex flex-col gap-2';
const DETAIL = 'font-mono text-[11px] text-[var(--muted)]';
const ARROW = 'self-center font-mono text-[var(--muted)]';
const SCROLL = 'overflow-x-auto focus-visible:outline-2 focus-visible:outline-offset-1 focus-visible:outline-[var(--declare)]';
const PRE = 'm-0 font-mono text-[12px] leading-[1.6] whitespace-pre-wrap text-[var(--text)] [overflow-wrap:anywhere]';

/**
 * The main column of one exact Service version's Overview: its declared
 * component graph and verification bindings, and one link to the executions
 * Verify recorded under this Service's name over the Overview range.
 */
export function ServiceOverview({ base, spec, selection, bindings, range }: { base: string; spec: CardTypes.ServiceSpec; selection: ServiceSelection; bindings: readonly ServiceBinding[]; range: AbsoluteRange }) {
  const service = selection.service;
  /** The graph's middle column: the Agents the entry point calls; every other component is a leaf. */
  const agents = selection.components.filter((component) => component.ref.kind === 'Agent');
  const leaves = selection.components.filter((component) => component.ref.kind !== 'Agent');
  /** Verify over every version recorded under this Service's name, within the range. */
  const verify = `${base}/verify?${new URLSearchParams({ from: range.from, to: range.to, where: JSON.stringify([{ column: 'service_name', value: service.ref.name }]) })}`;
  const node = (component: Component) => (
    <Link
      key={`${component.alias}:${component.ref.name}`}
      className={cn(NODE, 'hover:border-[var(--declare)] focus-visible:outline-2 focus-visible:outline-offset-1 focus-visible:outline-[var(--declare)]')}
      to={`${base}/cards/detail${writeDetail(component.ref)}`}
      data-component={component.alias}
    >
      <span className={EYEBROW}>{component.ref.kind}</span>
      <span className="font-mono text-[12.5px] text-[var(--declare)]">
        {component.ref.name} v{component.ref.version}
      </span>
      {component.alias && <span className={DETAIL}>{component.alias}</span>}
    </Link>
  );
  return (
    <>
      <Section title="Components" description="Declared by this version. Open one to read it.">
        <div className={SCROLL} role="region" aria-label="Component graph" tabIndex={0}>
          <div className="flex w-max items-start gap-3">
            <div className={cn(NODE, SELF, 'self-center')}>
              <span className={EYEBROW}>Entry</span>
              <span className="font-mono text-[12.5px]">{spec.entry_point ?? `${service.ref.name} v${service.ref.version}`}</span>
              <span className={DETAIL}>{spec.entry_point ? 'entry_point' : 'no entry_point declared'}</span>
            </div>
            {agents.length > 0 && (
              <>
                <span className={ARROW} aria-hidden="true">
                  →
                </span>
                <div className={COLUMN}>{agents.map(node)}</div>
              </>
            )}
            {leaves.length > 0 && (
              <>
                <span className={ARROW} aria-hidden="true">
                  →
                </span>
                <div className={COLUMN}>{leaves.map(node)}</div>
              </>
            )}
          </div>
        </div>
        {selection.components.length === 0 && <p className={cn(SUB, 'm-0 mt-3')}>This version declares no components.</p>}
      </Section>

      <Section
        title="Verification"
        description="Declared bindings."
        padded={false}
        actions={
          <Link className={CONTROL} to={verify}>
            View verification
          </Link>
        }
      >
        {bindings.length ? (
          <DataTable label="Verification bindings" columns={['Verifier', 'Bound on', 'Runs on', 'On failure']}>
            {bindings.map((binding, index) => (
              <tr key={index} data-verifier={binding.verifier?.name ?? binding.authored} data-alias={binding.alias ?? ''}>
                <td className={cn(TD, MONO)}>
                  {binding.verifier ? (
                    <Link className={cn(LINK, MONO)} to={`${base}/cards/detail${writeDetail(binding.verifier)}`}>
                      {binding.verifier.name}
                    </Link>
                  ) : (
                    binding.authored
                  )}
                </td>
                <td className={cn(TD, MUTED)}>{binding.alias === null ? 'Service' : `${binding.kind} component · ${binding.alias}`}</td>
                <td className={cn(TD, MUTED)}>{binding.runsOn}</td>
                <td className={cn(TD, MUTED)}>{binding.onFailure.length ? binding.onFailure.join(', ') : '—'}</td>
              </tr>
            ))}
          </DataTable>
        ) : (
          <EmptyState title="No verification declared" description="Neither this Service nor its components declare verified_by." />
        )}
      </Section>
    </>
  );
}

/**
 * What one exact Service version declares about where it runs, and how its
 * records come to carry this version's UID. Both are the declaration only.
 */
export function ServiceDeclared({ spec, selection }: { spec: CardTypes.ServiceSpec; selection: ServiceSelection }) {
  /** The declared deployment facts; an undeclared one is absent. */
  const facts = (
    [
      ['service_type', spec.service_type],
      ['entry_point', spec.entry_point],
      ['runtime', spec.runtime ? [spec.runtime.kind, spec.runtime.framework, spec.runtime.mode].filter(Boolean).join(' · ') : undefined],
      ['deployment', spec.deployment && Object.keys(spec.deployment).length ? fmtYaml(spec.deployment).trim() : undefined],
      ['tables', spec.tables?.length ? spec.tables.map((table) => JSON.stringify(table)).join(', ') : undefined],
      ['credentials', spec.credential_refs?.length ? `${spec.credential_refs.length} refs` : undefined],
    ] as const
  ).filter((fact): fact is readonly [(typeof fact)[0], string] => typeof fact[1] === 'string' && fact[1] !== '');
  const subject = [
    `# ${selection.service.ref.name}@${selection.service.ref.version}\nwyrd.card_uid=${selection.service.uid}`,
    ...selection.components.flatMap((component) => (component.uid ? [`# ${component.alias} · ${component.ref.name}@${component.ref.version}\nwyrd.card_uid=${component.uid}`] : [])),
  ].join('\n');
  return (
    <>
      <Section title="Deployment" description="Declared.">
        {facts.length ? (
          <KeyValueList items={facts.map(([label, value]) => ({ label, value: <span className="whitespace-pre-wrap">{value}</span>, mono: true }))} />
        ) : (
          <p className={cn(SUB, 'm-0')}>This version declares no deployment facts.</p>
        )}
      </Section>
      <Section title="Telemetry correlation" description="How records name this exact version.">
        <div className="grid gap-2">
          <p className={cn(SUB, 'm-0')}>Authenticate the running Service with a credential bound to this Service version; its spans, logs and Gateway calls then record workload_card_uid.</p>
          <p className={cn(SUB, 'm-0')}>Set the record attribute wyrd.card_uid to the exact Card a span or log is about; it records subject_card_uid.</p>
          <pre aria-label="Subject attribute" className={cn(PRE, 'rounded-[2px] border border-[var(--border-soft)] bg-[var(--surface-2)] px-3 py-2.5')}>
            {subject}
          </pre>
        </div>
      </Section>
    </>
  );
}

/** One side of a Model's signature: its declared fields, each with dtype, shape and nullability. */
function Fields({ side, list }: { side: string; list: CardTypes.ModelSignature['inputs'] }) {
  return (
    <div className={COLUMN}>
      <span className={EYEBROW}>
        {side} · {list.length}
      </span>
      {list.length ? (
        list.map((field) => (
          <div key={field.name} className={NODE}>
            <span className="font-mono text-[12.5px]">{field.name}</span>
            <span className={DETAIL}>
              {field.dtype}
              {field.shape?.length ? ` · ${JSON.stringify(field.shape)}` : ''}
              {field.nullable ? ' · nullable' : ''}
            </span>
          </div>
        ))
      ) : (
        <span className={SUB}>none declared</span>
      )}
    </div>
  );
}

/**
 * The main column of one exact Model or Data version's Overview. A Model
 * links to Verify over its own exact subject and `verification` range; a Data
 * Card's Verifiers are in its Relationships.
 */
export function SubjectOverview({ base, card, artifacts, verification }: { base: string; card: RegisteredCard; artifacts: ArtifactTableProps; verification?: AbsoluteRange }) {
  const uid = card.metadata.uid;
  if (card.kind === 'Model') {
    const model = card.spec as CardTypes.ModelSpec;
    const meta = model.interface.meta as { framework_version?: string; loader_module?: string; loader_class?: string };
    /** The Model's loader as its interface declares it: the custom loader class, or the framework. */
    const loader = meta.loader_module && meta.loader_class ? { name: `${meta.loader_module}.${meta.loader_class}`, sub: 'loader_module · loader_class' } : { name: model.interface.kind, sub: 'framework' };
    const verify = verification && uid ? `${base}/verify?${new URLSearchParams({ from: verification.from, to: verification.to, where: JSON.stringify([{ column: 'subject_card_uid', value: uid }]) })}` : undefined;
    const files = artifacts.result;
    return (
      <>
        <Section title="Interface" description={`${model.interface.kind}${meta.framework_version ? ` ${meta.framework_version}` : ''} · task ${model.task_type} · signature declared`}>
          <div className={SCROLL} role="region" aria-label="Signature" tabIndex={0}>
            <div className="flex w-max items-start gap-3">
              <Fields side="Inputs" list={model.signature.inputs} />
              <span className={ARROW} aria-hidden="true">
                →
              </span>
              <div className={cn(NODE, SELF, 'self-center')}>
                <span className="font-mono text-[12.5px]">{loader.name}</span>
                <span className={DETAIL}>{loader.sub}</span>
              </div>
              <span className={ARROW} aria-hidden="true">
                →
              </span>
              <Fields side="Outputs" list={model.signature.outputs} />
            </div>
          </div>
        </Section>
        <Section title="Artifacts" description="Content-addressed." padded={false}>
          {files.state === 'populated' ? (
            <DataTable label="Artifacts" columns={['File', 'Type', 'Hash', 'Download']}>
              {files.data.map((file) => (
                <tr key={file.relative_path}>
                  <td className={cn(TD, MONO)}>{file.relative_path}</td>
                  <td className={cn(TD, MONO, MUTED)}>{file.content_type ?? '—'}</td>
                  <td className={cn(TD, MONO, MUTED, 'whitespace-nowrap')} title={file.sha256}>
                    sha256 {fmtShortId(file.sha256)} <Copy text={file.sha256} label={`Copy sha256 of ${file.relative_path}`} />
                  </td>
                  <td className={TD}>
                    {uid ? (
                      <a className={LINK} href={`${base}/cards/artifact?${new URLSearchParams({ uid, path: file.relative_path })}`} download>
                        Download
                      </a>
                    ) : (
                      <span className={MUTED}>—</span>
                    )}
                  </td>
                </tr>
              ))}
            </DataTable>
          ) : (
            unsettled(files, `Loading files of ${card.metadata.name}`)
          )}
        </Section>
        <Section title="Verification" description={`Executions judging this exact Model · last ${VERIFY_WINDOW}.`}>
          {verify ? (
            <Link className={CONTROL} to={verify}>
              Results in Verify
            </Link>
          ) : (
            <p className={cn(SUB, 'm-0')}>This version has no Card UID to filter by.</p>
          )}
        </Section>
      </>
    );
  }
  if (card.kind !== 'Data') return null;
  const data = card.spec as CardTypes.DataSpec;
  const columns = data.schema.columns ?? [];
  const declared = (value: string | undefined, none = 'none declared'): ReactNode => (value ? <span className="whitespace-pre-wrap">{value}</span> : <span className={MUTED}>{none}</span>);
  return (
    <>
      <Section title="Schema" description="spec.schema" padded={false}>
        {columns.length ? (
          <DataTable label="Schema columns" columns={['Column', 'dtype']} className="min-w-0">
            {columns.map((column) => (
              <tr key={column.name} data-column={column.name}>
                <td className={cn(TD, MONO)}>{column.name}</td>
                <td className={cn(TD, MONO, MUTED)}>{column.dtype}</td>
              </tr>
            ))}
          </DataTable>
        ) : (
          <EmptyState title="The schema declares no columns." className="py-6" />
        )}
      </Section>
      <Section title="Declared" description="Everything else in spec.">
        <KeyValueList
          items={[
            { label: 'splits', mono: true, value: declared(data.splits && Object.keys(data.splits).length ? fmtYaml(data.splits).trim() : undefined) },
            { label: 'target_columns', mono: true, value: declared(data.target_columns?.length ? data.target_columns.join(', ') : undefined) },
            { label: 'sql', mono: true, value: declared(data.sql ? fmtYaml(data.sql).trim() : undefined, `none declared · file-backed ${data.interface.kind}`) },
          ]}
        />
      </Section>
    </>
  );
}
