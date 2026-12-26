/**
 * What one Card version declares, laid out for its kind. A body draws from
 * the loaded Card; only an Agent whose Prompt is a separate Card and a
 * Repository's recent executions read anything more.
 */
import { useId, useState, type ReactNode } from 'react';
import { Link } from '@tanstack/react-router';
import { useQuery } from '@tanstack/react-query';
import { ArrowUpRight, Cable, GitBranch, Scale, ShieldCheck, SlidersHorizontal, type LucideIcon } from 'lucide-react';
import { CardLink, KIND_ICONS } from '@spa/components/CardLink';
import { Outcome } from '@spa/components/Outcome';
import { VerifierGraph, layVerifierGraph } from '@spa/components/VerifierGraph';
import { CELL, SearchInput, WIDE } from '@spa/components/library';
import { CodeBlock } from '@spa/components/ui/CodeBlock';
import { Badge, FOCUS, LINK, ProblemNotice, SelectMenu, TableHead, TableRow, Tabs, cn } from '@spa/components/ui/core';
import type {
  AgentSpec,
  ArtifactSpec,
  Card,
  CardKind,
  DataSpec,
  ExperimentSpec,
  FieldSpec,
  McpSpec,
  ModelSpec,
  PromptSpec,
  Ref,
  RepositorySpec,
  ServiceSpec,
  VerifierSpec,
} from '@spa/generated/contracts';
import { READINESS } from '@spa/features/repositories/readiness';
import { PullLink, memberSearch } from '@spa/features/reviews/links';
import { fmtBytes, fmtCode, fmtNumber, fmtShortId, fmtYaml } from '@spa/lib/format';
import { narrowSpec } from '@spa/lib/http';
import { PULLS_DEFAULT_RANGE_MS, VERIFY_DEFAULT_RANGE_MS, type CardSearch, type VerifySearch } from '@spa/lib/investigation';
import { shownProblem } from '@spa/lib/problems';
import { exactCardQueryOptions, verifySearchQueryOptions } from '@spa/lib/queries';
import { fmtTimestamp, presetRange, readTimeZoneMode } from '@spa/lib/time';
import { useTenantSession } from '@spa/routes/tenant/TenantLayout';
import { BindingTable } from './BindingTable';
import { exactRef, ownBindings, serviceBindings, type DeclaredBinding } from './bindings';
import { Band, CopyIcon, Count, Facts, NOTE, PAD } from './parts';
import { PromptFacts, PromptMessages, ResponseSchema } from './PromptView';

/** Rows a list shows before it offers a search. */
const SEARCH_FROM = 8;

export interface KindBodyProps {
  readonly card: Card;
  readonly search: CardSearch;
  readonly apply: (change: Partial<CardSearch>) => void;
}

export function KindBody(props: KindBodyProps) {
  const { card } = props;
  switch (card.kind) {
    case 'Agent': {
      const spec = narrowSpec(card, 'Agent');
      return spec && <AgentBody {...props} spec={spec} />;
    }
    case 'Prompt': {
      const spec = narrowSpec(card, 'Prompt');
      return spec && <PromptBody card={card} spec={spec} />;
    }
    case 'Service': {
      const spec = narrowSpec(card, 'Service');
      return spec && <ServiceBody {...props} spec={spec} />;
    }
    case 'Model': {
      const spec = narrowSpec(card, 'Model');
      return spec && <ModelBody card={card} spec={spec} />;
    }
    case 'Data': {
      const spec = narrowSpec(card, 'Data');
      return spec && <DataBody spec={spec} />;
    }
    case 'Artifact': {
      const spec = narrowSpec(card, 'Artifact');
      return spec && <ArtifactBody spec={spec} />;
    }
    case 'Mcp': {
      const spec = narrowSpec(card, 'Mcp');
      return spec && <McpBody spec={spec} />;
    }
    case 'Verifier': {
      const spec = narrowSpec(card, 'Verifier');
      return spec && <VerifierBody spec={spec} />;
    }
    case 'Repository': {
      const spec = narrowSpec(card, 'Repository');
      return spec && <RepositoryBody {...props} spec={spec} />;
    }
    case 'Experiment': {
      const spec = narrowSpec(card, 'Experiment');
      return spec && <ExperimentBody spec={spec} />;
    }
  }
}

/* ── Shared pieces ─────────────────────────────────────────────────────── */

interface DiagramNode {
  readonly icon: LucideIcon;
  readonly eyebrow: ReactNode;
  readonly title: string;
  /** The element the node takes the reader to. */
  readonly target: string;
}

/** The Card and what it declares, one box each. Choosing a box goes to its part of the page. */
function Diagram({ label, hub, nodes }: { readonly label: string; readonly hub: Omit<DiagramNode, 'target'>; readonly nodes: readonly DiagramNode[] }) {
  const Hub = hub.icon;
  return (
    <section aria-label={label} className="wyrd-graph-canvas border-b border-[var(--border)] px-6 py-5 max-[740px]:px-3.5">
      <h2 className="m-0 text-[13px] font-medium text-[var(--muted)]">{label}</h2>
      <div className="mx-auto mt-1 flex w-fit max-w-full items-center gap-3 rounded-lg bg-[var(--rail)] px-6 py-2.5 text-[var(--rail-text)]">
        <Hub size={19} aria-hidden="true" className="shrink-0 text-[var(--evidence)]" />
        <span className="min-w-0">
          <b className="block truncate text-[14px] font-semibold">{hub.title}</b>
          <span className="block truncate font-mono text-[12px]">{hub.eyebrow}</span>
        </span>
      </div>
      {nodes.length > 0 && (
        <>
          <span aria-hidden="true" className="mx-auto block h-4 w-px bg-[var(--declare)]/50" />
          <ul
            style={{ gridTemplateColumns: 'repeat(auto-fit, minmax(190px, 1fr))' }}
            className="m-0 grid list-none gap-4 border-t border-[var(--declare)]/50 p-0 pt-4"
          >
            {nodes.map(({ icon: Icon, eyebrow, title, target }) => (
              <li key={target} className="min-w-0">
                <button
                  type="button"
                  onClick={() => {
                    const section = document.getElementById(target);
                    section?.scrollIntoView({ block: 'start' });
                    section?.focus({ preventScroll: true });
                  }}
                  className={cn(
                    'flex h-full w-full cursor-pointer items-center gap-3 rounded-lg border border-[var(--border)] bg-[var(--surface)] px-3.5 py-2.5 text-left text-[var(--text)] hover:border-[var(--declare)]',
                    FOCUS,
                  )}
                >
                  <span className="inline-flex h-8 w-8 shrink-0 items-center justify-center rounded-md bg-[var(--declare-soft)] text-[var(--declare)]">
                    <Icon size={16} aria-hidden="true" />
                  </span>
                  <span className="min-w-0">
                    <span className="block truncate text-[12px] text-[var(--muted)]">{eyebrow}</span>
                    <b className="block truncate text-[14px] font-semibold">{title}</b>
                  </span>
                </button>
              </li>
            ))}
          </ul>
        </>
      )}
    </section>
  );
}

/** Where a diagram's box lands. */
function Anchor({ id, children }: { readonly id: string; readonly children: ReactNode }) {
  return (
    <div id={id} tabIndex={-1} className="scroll-mt-2 outline-none">
      {children}
    </div>
  );
}

/** A declared reference: a link when registration resolved it to one version. */
function RefName({ reference }: { readonly reference: Parameters<typeof exactRef>[0] }) {
  const card = exactRef(reference);
  if (card) return <CardLink card={card} />;
  return <span className="font-mono text-[12px]">{typeof reference === 'string' ? reference : JSON.stringify(reference)}</span>;
}

function References({ title, refs }: { readonly title: string; readonly refs?: readonly Ref[] }) {
  if (!refs?.length) return null;
  return (
    <Band title={title} count={refs.length}>
      <ul className={cn(PAD, 'm-0 grid list-none gap-2 pb-4 text-[13px]')}>
        {refs.map((each, index) => (
          <li key={index} className="min-w-0 truncate">
            <span className="mr-2 text-[var(--muted)]">{exactRef(each)?.kind}</span>
            <RefName reference={each} />
          </li>
        ))}
      </ul>
    </Band>
  );
}

/** Declared values with no layout of their own, as YAML. */
function Declared({ title, value }: { readonly title: string; readonly value: object | null | undefined }) {
  if (!value || Object.keys(value).length === 0) return null;
  return (
    <Band title={title}>
      <div className={cn(PAD, 'pb-4')}>
        <CodeBlock code={fmtYaml(value)} language="yaml" copyable />
      </div>
    </Band>
  );
}

const TH = cn(CELL, 'first:pl-6 max-[740px]:first:pl-3.5');
const Head = ({ children, className }: { readonly children: ReactNode; readonly className?: string }) => (
  <th scope="col" className={cn(TH, className)}>
    {children}
  </th>
);

function FieldTable({
  title,
  fields,
  targets,
  shapes = true,
}: {
  readonly title: string;
  readonly fields: readonly FieldSpec[];
  /** The columns a Data Card declares as targets. */
  readonly targets?: readonly string[];
  readonly shapes?: boolean;
}) {
  const [search, setSearch] = useState('');
  const [type, setType] = useState('');
  const [targetsOnly, setTargetsOnly] = useState('');
  const needle = search.trim().toLowerCase();
  const shown = fields.filter(
    ({ name, dtype }) =>
      name.toLowerCase().includes(needle) && (type === '' || dtype === type) && (targetsOnly === '' || targets?.includes(name)),
  );
  const types = [...new Set(fields.map(({ dtype }) => dtype))].sort();
  return (
    <Band
      title={title}
      count={fields.length}
      actions={
        fields.length > SEARCH_FROM && (
          <>
            <SearchInput label={`Search ${title.toLowerCase()}`} value={search} onChange={setSearch} className="w-[200px]" />
            {types.length > 1 && (
              <SelectMenu
                ariaLabel={`${title} type`}
                value={type}
                options={[{ value: '', label: 'All types' }, ...types.map((each) => ({ value: each, label: each }))]}
                onChange={setType}
                align="end"
                triggerClassName="px-2.5 text-[13px]"
              />
            )}
            {Boolean(targets?.length) && (
              <SelectMenu
                ariaLabel={`${title} role`}
                value={targetsOnly}
                options={[
                  { value: '', label: 'All columns' },
                  { value: 'target', label: 'Targets' },
                ]}
                onChange={setTargetsOnly}
                align="end"
                triggerClassName="px-2.5 text-[13px]"
              />
            )}
          </>
        )
      }
    >
      {shown.length === 0 ? (
        <p className={cn(NOTE, PAD, 'pb-4')}>{fields.length === 0 ? 'None declared.' : `No matching ${title.toLowerCase()}.`}</p>
      ) : (
        <table aria-label={title} className="w-full table-fixed border-collapse text-left">
          <TableHead>
            <tr>
              <Head className="w-[42%]">Name</Head>
              <Head>Type</Head>
              {shapes && <Head>Shape</Head>}
              <Head className="w-[90px] text-right">Nullable</Head>
            </tr>
          </TableHead>
          <tbody>
            {shown.map((field) => (
              <TableRow key={field.name} data-field={field.name} className="h-9 border-[var(--border-soft)]">
                <td className={cn(TH, 'font-mono text-[12px]')} title={field.name}>
                  {field.name}
                  {targets?.includes(field.name) && (
                    <Badge tone="declare" className="ml-2 font-sans">
                      Target
                    </Badge>
                  )}
                </td>
                <td className={cn(CELL, 'font-mono text-[12px] text-[var(--declare)]')}>{field.dtype}</td>
                {shapes && (
                  <td className={cn(CELL, 'font-mono text-[12px] text-[var(--muted)]')}>
                    {field.shape?.length
                      ? `[${field.shape.map((dim) => (dim.kind === 'Fixed' ? dim.value : (dim.value ?? '?'))).join(', ')}]`
                      : 'Scalar'}
                  </td>
                )}
                <td className={cn(CELL, 'text-right')}>{field.nullable ? 'Yes' : 'No'}</td>
              </TableRow>
            ))}
          </tbody>
        </table>
      )}
    </Band>
  );
}

/** Opens Verify over the last day, narrowed to `selection`. */
function VerifyLink({ selection, children }: { readonly selection: Partial<VerifySearch>; readonly children: ReactNode }) {
  const { tenant } = useTenantSession();
  const [range] = useState(() => presetRange(VERIFY_DEFAULT_RANGE_MS));
  return (
    <Link
      to={`/t/${encodeURIComponent(tenant)}/verify` as never}
      search={{ ...range, ...selection } as never}
      className={cn(LINK, 'inline-flex shrink-0 items-center gap-1 text-[13px]')}
    >
      {children}
      <ArrowUpRight size={14} aria-hidden="true" />
    </Link>
  );
}

function Verification({
  bindings,
  search,
  apply,
  title = 'Verification',
}: Pick<KindBodyProps, 'search' | 'apply'> & { readonly bindings: readonly DeclaredBinding[]; readonly title?: string }) {
  return (
    <Band title={title} count={bindings.length} icon={<ShieldCheck size={16} aria-hidden="true" />}>
      <BindingTable bindings={bindings} selected={search.binding} onSelect={(binding) => apply({ binding })} />
    </Band>
  );
}

/* ── Agent and Prompt ──────────────────────────────────────────────────── */

function AgentBody({ card, spec, search, apply }: KindBodyProps & { readonly spec: AgentSpec }) {
  const id = useId();
  const { tenant, principal_id } = useTenantSession();
  const inline = typeof spec.prompt === 'object' && 'provider' in spec.prompt ? spec.prompt : null;
  const promptRef = inline ? null : exactRef(spec.prompt);
  const prompt = useQuery({
    ...exactCardQueryOptions(tenant, principal_id, { ...promptRef, kind: 'Prompt', uid: promptRef?.uid ?? undefined }),
    enabled: promptRef !== null,
  });
  const promptSpec = inline ?? (prompt.data && narrowSpec(prompt.data.card, 'Prompt'));
  const bindings = ownBindings(spec.verified_by);
  const sources = spec.tool_sources ?? [];
  const tools = spec.tool_names ?? [];
  const route = spec.execution_route;
  const config = Object.entries(spec.run_config ?? {}).filter(([, value]) => value !== null && value !== undefined);

  return (
    <>
      <Diagram
        label="Declared composition"
        hub={{ icon: KIND_ICONS.Agent, title: card.metadata.name, eyebrow: `Agent · v${card.metadata.version}` }}
        nodes={[
          {
            icon: KIND_ICONS.Prompt,
            eyebrow: promptRef ? `Prompt · v${promptRef.version}` : 'Prompt · inline',
            title: promptRef?.name ?? inline?.model ?? 'Prompt',
            target: `${id}prompt`,
          },
          {
            icon: Cable,
            eyebrow: 'Execution route',
            title: route.kind === 'wyrd_gateway' ? `Wyrd Gateway · ${route.deployment}` : 'Native',
            target: `${id}route`,
          },
          ...(sources.length + tools.length > 0
            ? [
                {
                  icon: KIND_ICONS.Mcp,
                  eyebrow: 'Tools',
                  title:
                    sources.length > 0
                      ? sources.map((source) => (source.kind === 'mcp' ? source.name : 'Wyrd tools')).join(', ')
                      : `${tools.length} named`,
                  target: `${id}tools`,
                },
              ]
            : []),
          ...(bindings.length > 0
            ? [
                {
                  icon: ShieldCheck,
                  eyebrow: 'Verification',
                  title: bindings.length === 1 ? bindings[0].name : `${bindings.length} Verifiers`,
                  target: `${id}verification`,
                },
              ]
            : []),
        ]}
      />
      {config.length > 0 && (
        <section
          aria-label="Run configuration"
          className={cn(PAD, 'flex flex-wrap items-center gap-x-6 gap-y-2 border-b border-[var(--border)] bg-[var(--surface-2)] py-3 text-[13px]')}
        >
          <h2 className="m-0 flex items-center gap-2 text-[13px] font-semibold">
            <SlidersHorizontal size={15} aria-hidden="true" className="text-[var(--declare)]" />
            Run configuration
          </h2>
          {config.map(([name, value]) => (
            <span key={name}>
              <span className="mr-2 text-[var(--muted)]">{fmtCode(name)}</span>
              <span className="font-mono">
                {typeof value === 'number' ? fmtNumber(value) : typeof value === 'string' ? value : JSON.stringify(value)}
              </span>
            </span>
          ))}
        </section>
      )}
      <Anchor id={`${id}prompt`}>
        <Band title="Prompt" icon={<KIND_ICONS.Prompt size={16} aria-hidden="true" />} actions={promptRef && <CardLink card={promptRef} />}>
          {promptSpec ? (
            <>
              <PromptFacts spec={promptSpec} />
              <PromptMessages spec={promptSpec} />
              <ResponseSchema spec={promptSpec} />
            </>
          ) : (
            <div className={cn(PAD, 'pb-4')}>
              {prompt.error ? (
                <ProblemNotice problem={shownProblem(prompt.error)} title="Prompt unavailable" />
              ) : promptRef ? (
                <p className={NOTE}>Loading Prompt…</p>
              ) : (
                <RefName reference={spec.prompt} />
              )}
            </div>
          )}
        </Band>
      </Anchor>
      <Anchor id={`${id}route`}>
        <Band title="Execution route" icon={<Cable size={16} aria-hidden="true" />}>
          <p className={cn(PAD, 'm-0 pb-4 text-[13px]')}>
            {route.kind === 'wyrd_gateway' ? (
              <>
                Wyrd Gateway, deployment <code className="font-mono">{route.deployment}</code>
              </>
            ) : (
              'Native: the caller’s own provider client'
            )}
          </p>
        </Band>
      </Anchor>
      {sources.length + tools.length > 0 && (
        <Anchor id={`${id}tools`}>
          <Band title="Tools" icon={<KIND_ICONS.Mcp size={16} aria-hidden="true" />}>
            <ul className={cn(PAD, 'm-0 grid list-none gap-2.5 pb-4 text-[13px]')}>
              {sources.map((source, index) => (
                <li key={index} data-tool-source={source.kind} className="flex min-w-0 flex-wrap items-baseline gap-x-3 gap-y-1">
                  {source.kind === 'wyrd' ? (
                    <span className="font-medium">Wyrd tools</span>
                  ) : source.version ? (
                    <CardLink card={{ kind: 'Mcp', name: source.name, version: source.version }} />
                  ) : (
                    <span className="font-medium">{source.name}</span>
                  )}
                  <span className="min-w-0 text-[12px] text-[var(--muted)] [overflow-wrap:anywhere]">
                    {source.only ? <code className="font-mono">{source.only.join(', ')}</code> : 'Every tool'}
                  </span>
                </li>
              ))}
              {tools.length > 0 && (
                <li className="font-mono text-[12px] [overflow-wrap:anywhere]">
                  <span className="mr-3 font-sans text-[13px] font-medium">Named tools</span>
                  {tools.join(', ')}
                </li>
              )}
            </ul>
          </Band>
        </Anchor>
      )}
      <Anchor id={`${id}verification`}>
        <Verification bindings={bindings} search={search} apply={apply} />
      </Anchor>
    </>
  );
}

function PromptBody({ card, spec }: { readonly card: Card; readonly spec: PromptSpec }) {
  const status = card.status?.prompt;
  const variables = [
    ...(status?.variables ?? []).map((name) => ({ name, type: 'Text' })),
    ...(status?.media_variables ?? []).map((name) => ({ name, type: 'Media' })),
  ];
  return (
    <>
      <PromptFacts spec={spec} />
      <PromptMessages spec={spec} />
      <ResponseSchema spec={spec} />
      <Band title="Variables" count={variables.length} className="border-t">
        {variables.length === 0 ? (
          <p className={cn(NOTE, PAD, 'pb-4')}>None. The request is sent as written.</p>
        ) : (
          <ul className={cn(PAD, 'm-0 flex list-none flex-wrap gap-x-6 gap-y-2 pb-4 text-[13px]')}>
            {variables.map(({ name, type }) => (
              <li key={`${type}:${name}`}>
                <code className="font-mono text-[var(--declare)]">{name}</code>{' '}
                <span className="text-[12px] text-[var(--muted)]">{type}</span>
              </li>
            ))}
          </ul>
        )}
      </Band>
    </>
  );
}

/* ── Service ───────────────────────────────────────────────────────────── */

function ServiceBody({ card, spec, search, apply }: KindBodyProps & { readonly spec: ServiceSpec }) {
  const id = useId();
  const components = spec.components ?? [];
  const bindings = serviceBindings(spec);
  const view = search.binding || search.list === 'verification' ? 'verification' : 'components';
  const [text, setText] = useState('');
  const [kind, setKind] = useState('');
  const kindOf = (reference: Ref): CardKind | undefined => exactRef(reference)?.kind;
  const kinds = [...new Set(components.flatMap(({ ref }) => kindOf(ref) ?? []))];
  const needle = text.trim().toLowerCase();
  const shown = components.filter(({ alias, ref }) => {
    const target = exactRef(ref);
    return (
      (kind === '' || target?.kind === kind) &&
      `${alias} ${target ? `${target.name} ${target.version}` : JSON.stringify(ref)}`.toLowerCase().includes(needle)
    );
  });
  const own = spec.verified_by?.length ?? 0;
  const runtime = spec.runtime;

  return (
    <>
      <Diagram
        label="Declared components"
        hub={{
          icon: KIND_ICONS.Service,
          title: card.metadata.name,
          eyebrow: `v${card.metadata.version} · ${components.length} ${components.length === 1 ? 'component' : 'components'}`,
        }}
        nodes={kinds.map((each) => {
          const count = components.filter(({ ref }) => kindOf(ref) === each).length;
          return {
            icon: KIND_ICONS[each],
            eyebrow: `${count} ${count === 1 ? 'component' : 'components'}`,
            title: each,
            target: `${id}components`,
          };
        })}
      />
      {spec.description && <p className={cn(PAD, 'm-0 border-b border-[var(--border)] py-3 text-[14px]')}>{spec.description}</p>}
      <Facts
        items={[
          ['Entry point', spec.entry_point],
          ['Type', spec.service_type],
          ['Runtime', runtime && [runtime.kind, runtime.framework, runtime.mode].filter(Boolean).join(' · ')],
          ['Service bindings', own],
          ['Component bindings', bindings.length - own],
        ]}
      />
      <Anchor id={`${id}components`}>
        <div className={cn(PAD, 'flex flex-wrap items-center gap-x-5 border-b border-[var(--border)]')}>
          <Tabs
            aria-label="Service declaration"
            className="border-b-0"
            value={view}
            onChange={(next) => apply(next === 'verification' ? { list: next } : { list: undefined, binding: undefined })}
            tabs={[
              { id: 'components', label: <>Components <Count>{components.length}</Count></> },
              { id: 'verification', label: <>Verification <Count>{bindings.length}</Count></> },
            ]}
          />
          <span className="ml-auto">
            <VerifyLink selection={{ service: [card.metadata.name] }}>View verification</VerifyLink>
          </span>
        </div>
        {view === 'verification' ? (
          <div className="pt-3">
            <BindingTable
              bindings={bindings}
              selected={search.binding}
              onSelect={(binding) => apply({ list: 'verification', binding })}
              scopes
            />
          </div>
        ) : components.length === 0 ? (
          <p className={cn(NOTE, PAD, 'py-4')}>This version declares no components.</p>
        ) : (
          <>
            {components.length > SEARCH_FROM && (
              <div className={cn(PAD, 'flex items-center gap-2.5 py-3')}>
                <SearchInput label="Search alias, Card or version" value={text} onChange={setText} className="min-w-0 flex-1" />
                <SelectMenu
                  ariaLabel="Component kind"
                  value={kind}
                  options={[{ value: '', label: 'All kinds' }, ...kinds.map((each) => ({ value: each as string, label: each }))]}
                  onChange={setKind}
                  align="end"
                  triggerClassName="px-2.5 text-[13px]"
                />
              </div>
            )}
            <table aria-label="Components" className="w-full table-fixed border-collapse text-left">
              <TableHead>
                <tr>
                  <Head className="w-[22%] max-[740px]:w-[30%]">Alias</Head>
                  <Head className={cn(WIDE, 'w-[16%]')}>Kind</Head>
                  <Head>Card</Head>
                  <Head className="w-[14%] max-[740px]:w-[22%]">Version</Head>
                  <Head className={cn(WIDE, 'w-[12%]')}>Bindings</Head>
                </tr>
              </TableHead>
              <tbody>
                {shown.map(({ alias, ref, verified_by }) => {
                  const target = exactRef(ref);
                  const Icon = target && KIND_ICONS[target.kind];
                  return (
                    <TableRow key={alias} data-component={alias} className="h-9 border-[var(--border-soft)]">
                      <td className={cn(TH, 'font-mono text-[12px]')}>{alias}</td>
                      <td className={cn(CELL, WIDE)}>
                        {Icon && <Icon size={14} aria-hidden="true" className="mr-2 inline align-[-2px] text-[var(--declare)]" />}
                        {target?.kind ?? '—'}
                      </td>
                      <td className={CELL}>{target ? <CardLink card={target}>{target.name}</CardLink> : <RefName reference={ref} />}</td>
                      <td className={cn(CELL, 'font-mono text-[12px]')}>{target?.version ?? '—'}</td>
                      <td className={cn(CELL, WIDE)}>{verified_by?.length || '—'}</td>
                    </TableRow>
                  );
                })}
              </tbody>
            </table>
            {shown.length === 0 && <p className={cn(NOTE, PAD, 'py-4')}>No matching components.</p>}
          </>
        )}
      </Anchor>
      <Declared title="Runtime configuration" value={runtime?.config} />
      <Declared title="Service configuration" value={spec.service_config} />
      <Declared title="Deployment" value={spec.deployment} />
      <Declared title="Tables" value={spec.tables} />
      <Declared title="Credential references" value={spec.credential_refs} />
    </>
  );
}

/* ── Model, Data, Artifact, Mcp, Experiment ────────────────────────────── */

/** The declared facts of a framework or storage interface. */
function interfaceFacts(meta: object): (readonly [string, ReactNode])[] {
  return Object.entries(meta)
    .filter(([name, value]) => name !== 'extra' && value !== null && value !== undefined)
    .map(([name, value]) => [fmtCode(name), typeof value === 'object' ? JSON.stringify(value) : String(value)] as const);
}

function ModelBody({ card, spec }: { readonly card: Card; readonly spec: ModelSpec }) {
  const { inputs, outputs } = spec.signature;
  return (
    <>
      <Facts
        items={[
          ['Interface', spec.interface.kind],
          ['Task', fmtCode(spec.task_type)],
          ...interfaceFacts(spec.interface.meta),
          ['Sample input', spec.sample_input?.kind],
        ]}
      />
      <div className="grid min-[1000px]:grid-cols-2 min-[1000px]:[&>*+*]:border-l">
        <FieldTable title="Inputs" fields={inputs} />
        <FieldTable title="Outputs" fields={outputs} />
      </div>
      <References title="Card references" refs={spec.card_refs} />
      {card.metadata.uid && (
        <Band title="Verification" actions={<VerifyLink selection={{ subject: [card.metadata.uid] }}>View verification</VerifyLink>}>
          <p className={cn(NOTE, PAD, 'pb-4')}>Executions that judged this exact version.</p>
        </Band>
      )}
    </>
  );
}

function DataBody({ spec }: { readonly spec: DataSpec }) {
  const splits = Object.entries(spec.splits ?? {});
  const queries = Object.entries(spec.sql?.queries ?? {});
  return (
    <>
      <Facts
        items={[
          ['Interface', spec.interface.kind],
          ...('meta' in spec.interface ? interfaceFacts(spec.interface.meta) : []),
          ['Rows', spec.stats.row_count != null ? fmtNumber(spec.stats.row_count) : null],
          ['Columns', spec.stats.col_count != null ? fmtNumber(spec.stats.col_count) : null],
          ['Size', fmtBytes(spec.stats.byte_count)],
        ]}
      />
      {splits.length > 0 && (
        <Band title="Splits" count={splits.length}>
          <ul className={cn(PAD, 'm-0 grid list-none gap-2 pb-4 text-[13px]')}>
            {splits.map(([name, { strategy }]) => (
              <li key={name} data-split={name}>
                <span className="mr-3 font-medium">{name}</span>
                <span className="font-mono text-[12px] text-[var(--muted)]">
                  {strategy.kind === 'IndexRange'
                    ? `rows ${strategy.value.start}–${strategy.value.stop}`
                    : strategy.kind === 'Column'
                      ? `${strategy.value.name} ${strategy.value.op} ${JSON.stringify(strategy.value.value)}`
                      : fmtCode(strategy.kind)}
                </span>
              </li>
            ))}
          </ul>
        </Band>
      )}
      <FieldTable title="Schema" fields={spec.schema.columns ?? []} targets={spec.target_columns} shapes={false} />
      {queries.length > 0 && (
        <Band title="SQL" count={queries.length}>
          <div className={cn(PAD, 'grid gap-3 pb-4')}>
            {queries.map(([name, sql]) => (
              <CodeBlock
                key={name}
                code={sql}
                language="sql"
                label={name === spec.sql?.default_query ? `${name} · default` : name}
                copyable
              />
            ))}
          </div>
        </Band>
      )}
      <References title="Card references" refs={spec.card_refs} />
    </>
  );
}

function ArtifactBody({ spec }: { readonly spec: ArtifactSpec }) {
  return (
    <>
      <Facts
        items={[
          ['Kind', spec.artifact_kind],
          ['Content type', spec.content_type],
          ['Size', spec.size_bytes != null ? fmtBytes(spec.size_bytes) : null],
          ['Integrity', spec.integrity],
          ['Schema', spec.schema_ref && <RefName reference={spec.schema_ref} />],
        ]}
      />
      {/* Copied, never linked: the address is the author's and may not be safe to open. */}
      {spec.external_uri && (
        <Band title="External location">
          <p className={cn(PAD, 'm-0 flex items-center gap-2 pb-4 font-mono text-[13px] [overflow-wrap:anywhere]')}>
            {spec.external_uri}
            <CopyIcon text={spec.external_uri} label="Copy external location" />
          </p>
        </Band>
      )}
      <Declared title="Framework adapter" value={spec.framework_adapter} />
      <Declared title="Metadata" value={spec.metadata} />
    </>
  );
}

function McpBody({ spec }: { readonly spec: McpSpec }) {
  const [search, setSearch] = useState('');
  const scopes = spec.scopes ?? [];
  const shown = scopes.filter((scope) => scope.toLowerCase().includes(search.trim().toLowerCase()));
  return (
    <>
      {spec.description && <p className={cn(PAD, 'm-0 border-b border-[var(--border)] py-3 text-[14px]')}>{spec.description}</p>}
      <Facts
        items={[
          [
            'Endpoint',
            <span key="url" className="inline-flex items-center gap-2">
              {spec.url}
              <CopyIcon text={spec.url} label="Copy endpoint" />
            </span>,
          ],
          ['Transport', spec.transport.toUpperCase()],
        ]}
      />
      <Band
        title="Requested scopes"
        count={scopes.length}
        actions={scopes.length > SEARCH_FROM && <SearchInput label="Filter scopes" value={search} onChange={setSearch} className="w-[220px]" />}
      >
        {shown.length === 0 ? (
          <p className={cn(NOTE, PAD, 'pb-4')}>{scopes.length === 0 ? 'None declared.' : 'No matching scopes.'}</p>
        ) : (
          <ul
            style={{ gridTemplateColumns: 'repeat(auto-fill, minmax(220px, 1fr))' }}
            className={cn(PAD, 'm-0 grid list-none gap-x-6 gap-y-2 pb-4 font-mono text-[13px]')}
          >
            {shown.map((scope) => (
              <li key={scope} className="[overflow-wrap:anywhere]">
                {scope}
              </li>
            ))}
          </ul>
        )}
      </Band>
      <Declared title="Details" value={spec.details} />
    </>
  );
}

function ExperimentBody({ spec }: { readonly spec: ExperimentSpec }) {
  return (
    <>
      {spec.description && <p className={cn(PAD, 'm-0 border-b border-[var(--border)] py-3 text-[14px]')}>{spec.description}</p>}
      <Facts items={[['Type', spec.experiment_type]]} />
      <Declared title="Default parameters" value={spec.default_parameters} />
      <References title="Targets" refs={spec.target_refs} />
      <References title="Card references" refs={spec.card_refs} />
      <Declared title="Details" value={spec.details} />
    </>
  );
}

/* ── Verifier ──────────────────────────────────────────────────────────── */

function VerifierBody({ spec }: { readonly spec: VerifierSpec }) {
  const [selected, setSelected] = useState<string | null>(null);
  const laid = layVerifierGraph(spec);
  const requirements = spec.requirements ?? [];
  const steps = spec.steps ?? [];
  const decide = spec.decide ?? 'all';
  const [kind, id] = selected ? [selected.slice(0, selected.indexOf(':')), selected.slice(selected.indexOf(':') + 1)] : [];
  const step = kind === 'step' ? steps.find((each) => each.id === id) : undefined;
  const input = kind === 'input' && id ? spec.inputs?.[id] : undefined;
  return (
    <>
      {spec.description && <p className={cn(PAD, 'm-0 border-b border-[var(--border)] py-3 text-[14px]')}>{spec.description}</p>}
      {laid && (
        <Band title="Declared dependencies">
          <VerifierGraph
            laidGraph={laid}
            selected={selected}
            onSelect={(type, name) => setSelected((current) => (current === `${type}:${name}` ? null : `${type}:${name}`))}
          />
          {(step ?? input) !== undefined && (
            <div className={cn(PAD, 'border-t border-[var(--border)] py-4')}>
              <CodeBlock code={fmtYaml(step ?? input)} language="yaml" label={`${fmtCode(kind ?? '')} ${id}`} copyable />
            </div>
          )}
        </Band>
      )}
      <Band title="Requirements" count={requirements.length}>
        {requirements.length === 0 && <p className={cn(NOTE, PAD, 'pb-4')}>None declared.</p>}
        <ul className="m-0 list-none border-t border-[var(--border)] p-0">
          {requirements.map((requirement) => {
            const open = selected === `req:${requirement.id}`;
            return (
              <li key={requirement.id} data-requirement={requirement.id} className="border-b border-[var(--border-soft)] last:border-b-0">
                <button
                  type="button"
                  aria-expanded={open}
                  onClick={() => setSelected(open ? null : `req:${requirement.id}`)}
                  className={cn(
                    PAD,
                    'flex min-h-10 w-full cursor-pointer items-center gap-3 border-0 bg-transparent py-2 text-left text-[14px] text-[var(--text)] hover:bg-[var(--surface-hover)]',
                    open && 'bg-[var(--declare-soft)] font-semibold text-[var(--declare)] hover:bg-[var(--declare-soft)]',
                    FOCUS,
                    'focus-visible:-outline-offset-2',
                  )}
                >
                  <ShieldCheck size={15} aria-hidden="true" className="shrink-0 text-[var(--declare)]" />
                  <span className="min-w-0 flex-1 [overflow-wrap:anywhere]">{requirement.statement}</span>
                  <span className="shrink-0 font-mono text-[12px] font-normal text-[var(--muted)]">{requirement.check.kind}</span>
                </button>
                {open && (
                  <div className={cn(PAD, 'grid gap-3 bg-[var(--surface-2)] py-4')}>
                    <p className={NOTE}>
                      <code className="font-mono text-[var(--text)]">{requirement.id}</code>
                    </p>
                    <CodeBlock code={fmtYaml(requirement.check)} language="yaml" label="Check" copyable />
                  </div>
                )}
              </li>
            );
          })}
        </ul>
      </Band>
      <section aria-label="Decision" className={cn(PAD, 'flex flex-wrap items-center gap-2.5 border-b border-[var(--border)] py-3.5 text-[13px]')}>
        <Scale size={15} aria-hidden="true" className="text-[var(--declare)]" />
        <b className="font-semibold">{decide === 'all' ? 'All applicable' : 'Pass rate'}</b>
        <span className="text-[var(--muted)]">
          {decide === 'all' ? 'Every applicable requirement must pass.' : <code className="font-mono">{JSON.stringify(decide)}</code>}
        </span>
      </section>
      <Declared title="Limits" value={spec.limits} />
      <Declared title="Context capture" value={spec.context_capture && { context_capture: spec.context_capture }} />
    </>
  );
}

/* ── Repository ────────────────────────────────────────────────────────── */

/** Recent executions a Repository's page previews before Verify takes over. */
const RECENT_EXECUTIONS = 8;

function RepositoryBody({ card, spec, search, apply }: KindBodyProps & { readonly spec: RepositorySpec }) {
  const status = card.status?.repository;
  const fullName = status?.full_name;
  // The registered version decides readiness, whichever version is open.
  const readiness = !status?.selected_version
    ? 'unselected'
    : !fullName
      ? 'inactive'
      : status.selected_bindings > 0
        ? 'ready'
        : 'none';
  return (
    <>
      <header className={cn(PAD, 'flex flex-wrap items-center gap-3.5 border-b border-[var(--border)] py-4')}>
        <span className="inline-flex h-10 w-10 items-center justify-center rounded-lg bg-[var(--declare-soft)] text-[var(--declare)]">
          <GitBranch size={20} aria-hidden="true" />
        </span>
        <div className="min-w-0">
          <h2 className="m-0 truncate text-[17px] font-semibold">{fullName ?? card.metadata.name}</h2>
          <p className={cn(NOTE, 'mt-0.5')}>
            {spec.host ?? 'github.com'} · Repository ID{' '}
            <span className="font-mono">{spec.repository_id == null ? 'not set' : String(spec.repository_id)}</span>
          </p>
          {status && (
            <p data-readiness={readiness} className={cn(NOTE, 'mt-0.5')}>
              Auto-verification: <b className="font-semibold text-[var(--text)]">{READINESS[readiness].label}</b>. {READINESS[readiness].why}.
            </p>
          )}
        </div>
        {status && (
          <p className="m-0 ml-auto text-right text-[13px] max-[740px]:ml-0 max-[740px]:text-left">
            {status.selected ? (
              <>
                <b className="font-semibold">Selected policy</b>
                <span className="block text-[var(--muted)]">Used for new pull request reviews</span>
              </>
            ) : status.selected_version ? (
              <>
                <span className="text-[var(--muted)]">New reviews use </span>
                <CardLink card={{ kind: 'Repository', name: card.metadata.name, version: status.selected_version }}>
                  v{status.selected_version}
                </CardLink>
              </>
            ) : (
              <span className="text-[var(--muted)]">No version is selected for reviews</span>
            )}
          </p>
        )}
      </header>
      <Verification title="Review policy" bindings={ownBindings(spec.verified_by)} search={search} apply={apply} />
      <ReviewExecutions repository={card.metadata.name} />
    </>
  );
}

function ReviewExecutions({ repository }: { readonly repository: string }) {
  const { tenant, principal_id } = useTenantSession();
  const [range] = useState(() => presetRange(PULLS_DEFAULT_RANGE_MS));
  const recent = useQuery(
    verifySearchQueryOptions(tenant, principal_id, {
      ...range,
      filters: { repositories: [repository] },
      limit: RECENT_EXECUTIONS,
      include_labels: true,
    }),
  );
  const rows = recent.data?.items ?? [];
  const timeZone = readTimeZoneMode();
  return (
    <Band
      title="Review executions"
      actions={<VerifyLink selection={{ repository: [repository], ...range }}>View all</VerifyLink>}
    >
      <p className={cn(NOTE, PAD, 'pb-3')}>All policy versions, last 30 days</p>
      {recent.error ? (
        <div className={cn(PAD, 'pb-4')}>
          <ProblemNotice problem={shownProblem(recent.error)} title="Review executions unavailable" />
        </div>
      ) : recent.isPending ? (
        <p className={cn(NOTE, PAD, 'pb-4')}>Loading executions…</p>
      ) : rows.length === 0 ? (
        <p className={cn(NOTE, PAD, 'pb-4')}>None recorded.</p>
      ) : (
        <table aria-label="Review executions" className="w-full table-fixed border-collapse text-left">
          <TableHead>
            <tr>
              <Head className="w-[16%] max-[740px]:w-[30%]">Pull request</Head>
              <Head className={cn(WIDE, 'w-[14%]')}>Head</Head>
              <Head>Verifier</Head>
              <Head className="w-[20%] max-[740px]:w-[30%]">Verdict</Head>
              <Head className={cn(WIDE, 'w-[22%] text-right')}>Recorded</Head>
            </tr>
          </TableHead>
          <tbody>
            {rows.map((row) => (
              <TableRow key={row.execution_id} className="h-9 border-[var(--border-soft)]">
                <td className={TH}>
                  {row.pr_number != null && row.review_set && row.review_host && row.review_repository_id ? (
                    <PullLink
                      pull={{ host: row.review_host, repository_id: row.review_repository_id, number: row.pr_number }}
                      search={memberSearch(row.review_set, row.execution_id)}
                      className="text-[13px]"
                    >
                      #{row.pr_number}
                    </PullLink>
                  ) : (
                    '—'
                  )}
                </td>
                <td className={cn(CELL, WIDE, 'font-mono text-[12px] text-[var(--muted)]')}>{row.head_sha?.slice(0, 7) ?? '—'}</td>
                <td className={CELL}>
                  <Link
                    to={`/t/${encodeURIComponent(tenant)}/verify/executions/${encodeURIComponent(row.execution_id)}` as never}
                    className={cn(LINK, 'text-[13px]')}
                  >
                    {row.verifier_name ?? fmtShortId(row.execution_id)}
                  </Link>
                </td>
                <td className={CELL}>
                  <Outcome value={row.verdict ?? row.status} className="text-[13px]" />
                </td>
                <td className={cn(CELL, WIDE, 'text-right text-[var(--muted)]')}>{fmtTimestamp(row.recorded_at, timeZone)}</td>
              </TableRow>
            ))}
          </tbody>
        </table>
      )}
    </Band>
  );
}
