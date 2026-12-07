/**
 * The panels of one exact Card version, each drawn from the props its loader
 * shaped: facts, files, relationships, a Prompt's definition, variables and
 * users, a Verifier's definition and owners, and the family's versions.
 * Nothing here reads on its own except a file's preview, on a click.
 */
import { useEffect, useState, type ReactNode } from 'react';
import { Link } from 'react-router';
import { Copy as CopyIcon } from 'lucide-react';
import type { ArtifactTableProps, CardFactsProps, CardRelationship, PromptMessagesProps, PromptVariablesProps, RelationshipListProps, UsedByProps, VersionDiffProps, VersionPage } from 'wyrd-ai-ui/cards';
import type { ActionIntent, ActionProps, ActionState, CardRef, IntentLink, Loaded } from 'wyrd-ai-ui/contract';
import { diffLines, fmtBytes, fmtCardRef, fmtInstant, fmtShortId, fmtYaml, parseInstant } from 'wyrd-ai-ui/format';
import type { Language } from 'wyrd-ai-ui/highlight';
import type { RunsOnProps, VerifierDefinitionData, VerifierDefinitionProps } from 'wyrd-ai-ui/verifier';
import { writeDetail } from '$lib/cards-host';
import { FilePreview } from '~/components/FilePreview';
import { ActionNotice, CONTROL, DataTable, IntentNav, LINK, MONO, ProblemNotice, SUB, TD } from '~/components/repositories/parts';
import { Badge, Button, EmptyState, KeyValueList, Section, cn } from '~/components/ui/primitives';
import { Code } from '~/components/verify/parts';
import { VerifierGraph } from '~/components/verify/VerifierGraph';
import { inlineTypeOf, previewOf } from '~/lib/artifacts';

type NavProps = ActionProps & { link?: IntentLink };

/** A small table that fits a narrow column instead of scrolling at the dense table's width. */
const NARROW = 'min-w-0';
export const MUTED = 'text-[var(--muted)]';
export const EYEBROW = 'm-0 font-mono text-[11px] uppercase tracking-[0.06em] text-[var(--muted)]';

/** A value copied on a click; a refused clipboard changes nothing. */
export function Copy({ text, label }: { text: string; label: string }) {
  return (
    <button
      type="button"
      aria-label={label}
      title={label}
      onClick={() => void navigator.clipboard.writeText(text).catch(() => {})}
      className="inline-grid h-5 w-5 cursor-pointer place-items-center rounded-[2px] border-0 bg-transparent align-middle text-[var(--muted)] hover:text-[var(--text)] focus-visible:outline-2 focus-visible:outline-[var(--declare)]"
    >
      <CopyIcon className="h-3 w-3" aria-hidden="true" />
    </button>
  );
}

const STATUS_TONES = { active: 'ok', pending: 'declare', deprecated: 'warn', expired: 'warn', failed: 'danger' } as const;

/** One Card lifecycle status, toned by token and named by its word. */
export function StatusBadge({ status }: { status: string }) {
  return <Badge tone={STATUS_TONES[status as keyof typeof STATUS_TONES] ?? 'neutral'}>{status}</Badge>;
}

/** Highlighted source in the shared code block. */
export function Source({ text, language = 'yaml', label }: { text: string; language?: Language; label?: string }) {
  return (
    <div className="wyrd-verify">
      <Code text={text} language={language} label={label} />
    </div>
  );
}

/** A panel's result when it holds nothing to draw; null once populated. */
export function unsettled(result: Loaded<unknown>, loading: string): ReactNode {
  if (result.state === 'populated') return null;
  if (result.state === 'empty') return <EmptyState title={result.reason} />;
  if (result.state === 'loading') return <EmptyState title={loading} />;
  return (
    <div className="p-4">
      <ProblemNotice problem={result.problem} />
    </div>
  );
}

/** The next page of a related-Card list, and the refusal of opening a Card or paging. */
function RelatedFooter({ next, open, more, link, onaction }: { next?: string; open?: ActionState; more?: ActionState } & NavProps) {
  // A pending navigation says nothing here; only a refusal does.
  const refused = [open, more].filter((state) => state && state.state !== 'pending' && state.state !== 'success');
  if (!next && !refused.length) return null;
  return (
    <div className="flex flex-col items-start gap-2 border-t border-[var(--border-soft)] px-4 py-3">
      {refused.map((state, index) => (
        <ActionNotice key={index} state={state} />
      ))}
      {next && (
        <IntentNav intent={{ name: 'related.more', input: { cursor: next } }} link={link} onaction={onaction} className={CONTROL}>
          Next page
        </IntentNav>
      )}
    </div>
  );
}

/** A declared fact the host shows first; an undefined value reads "none", and a `true` third entry shows a shortened hash with a copy button. */
export type ExtraFact = readonly [string, string | undefined, boolean?];

/**
 * An exact Card's server-managed facts, or, with `yaml`, the whole Card as
 * the server returned it. Nothing here is editable. `only` names the
 * server-managed rows to show after `extra`; every one by default.
 */
export function CardFacts({ input, result, extra = [], only }: CardFactsProps & { extra?: readonly ExtraFact[]; only?: readonly string[] }) {
  if (result.state !== 'populated') return result.state === 'empty' ? null : unsettled(result, `Loading ${input.cardRef.name}@${input.cardRef.version}`);
  const card = result.data;
  if (input.yaml)
    return (
      <Section title="YAML" description="The Card as the server returned it.">
        <Source text={fmtYaml(card)} label="Card YAML" />
      </Section>
    );
  const metadata = card.metadata;
  const labels = Object.entries(metadata.labels ?? {}).map(([key, value]) => `${key}=${value}`);
  // The header already carries the uid and lifecycle phase.
  const rows: ExtraFact[] = [
    ...extra,
    ['labels', labels.length > 0 ? labels.join(', ') : undefined],
    ...Object.entries(metadata.annotations ?? {}).map(([key, value]): ExtraFact => [`annotations.${key}`, typeof value === 'string' ? value : JSON.stringify(value)]),
    ['spec hash', metadata.spec_hash ?? undefined, true],
    ['artifact hash', metadata.artifact_hash ?? undefined, true],
    ['message', card.status?.message ?? undefined],
    ['updated', card.status?.updated_at ? fmtInstant(parseInstant(card.status.updated_at)) : undefined],
    ['origin', metadata.origin ? JSON.stringify(metadata.origin) : undefined],
  ];
  const declared = new Set(extra.map(([term]) => term));
  const facts = rows.filter(([term, value]) => (term === 'labels' || declared.has(term) || value !== undefined) && (!only || declared.has(term) || only.includes(term)));
  return (
    <Section title="Metadata" description="Server-managed.">
      <KeyValueList
        items={facts.map(([term, value, hash]) => ({
          label: term,
          mono: true,
          value:
            value === undefined ? (
              <span className={MUTED}>none</span>
            ) : hash ? (
              <span title={value}>
                {fmtShortId(value)} <Copy text={value} label={`Copy ${term}`} />
              </span>
            ) : (
              value
            ),
        }))}
      />
    </Section>
  );
}

/**
 * One artifact file read once through the artifact route, on the click that
 * opened it, and drawn by the one `FilePreview`: text as text, an image or
 * PDF from an object URL typed by its extension, since the route always
 * answers an untyped attachment. `inline=1` has the route read a storage
 * plan itself, within the preview bound, so a bucket without CORS previews.
 */
function ArtifactPreview({ href, path, media }: { href: string; path: string; media: 'text' | 'image' | 'pdf' }) {
  const [read, setRead] = useState<{ text: string } | { src: string } | { failed: true }>();
  useEffect(() => {
    const controller = new AbortController();
    let src: string | undefined;
    fetch(`${href}&inline=1`, { signal: controller.signal })
      .then(async (response) => {
        if (!response.ok) throw new Error(String(response.status));
        if (media === 'text') return setRead({ text: await response.text() });
        src = URL.createObjectURL(new Blob([await response.arrayBuffer()], { type: inlineTypeOf(path) }));
        setRead({ src });
      })
      .catch(() => {
        if (!controller.signal.aborted) setRead({ failed: true });
      });
    return () => {
      controller.abort();
      if (src) URL.revokeObjectURL(src);
    };
  }, [href, path, media]);
  if (!read)
    return (
      <p className={cn(SUB, 'm-0')} role="status">
        Reading {path}…
      </p>
    );
  if ('failed' in read) return <FilePreview bare file={{ path }} preview={{ state: 'populated', data: { content: null, limitations: ['This file could not be read for a preview. Download it instead.'] } }} />;
  return 'text' in read ? <FilePreview bare file={{ path }} text={read.text} /> : <FilePreview bare file={{ path }} src={read.src} media={media === 'pdf' ? 'pdf' : 'image'} />;
}

/**
 * The files registration recorded for one exact Card version, as stored:
 * relative path, size, SHA-256 digest and content type. With `href`, the
 * artifact route's URL of one file, each file offers its download and the
 * preview its type and size allow.
 */
export function CardFiles({ input, result, href }: ArtifactTableProps & { href?: (path: string) => string }) {
  const [open, setOpen] = useState<string>();
  const columns = ['Path', 'Size', 'SHA-256', 'Content type', ...(href ? ['Open'] : [])];
  return (
    <Section title="Files" description="Recorded at registration." padded={false}>
      {result.state === 'populated' ? (
        <DataTable label="Files" columns={columns} right={['Size']}>
          {result.data.map((file) => {
            const preview = previewOf(file.relative_path, file.size_bytes);
            const download = href?.(file.relative_path);
            if (open === file.relative_path && download && preview.kind !== 'blocked')
              return (
                <tr key={file.relative_path} data-file={file.relative_path}>
                  <td colSpan={columns.length} className={TD}>
                    <div className="mb-3 flex flex-wrap items-center gap-2">
                      <span className={cn(MONO, 'mr-auto font-medium')}>{file.relative_path}</span>
                      <Button size="xs" aria-expanded="true" onClick={() => setOpen(undefined)}>
                        Hide preview
                      </Button>
                      <a className={cn(CONTROL, 'h-7 px-2.5 text-[12px]')} href={download} download>
                        Download
                      </a>
                    </div>
                    <ArtifactPreview href={download} path={file.relative_path} media={preview.kind} />
                  </td>
                </tr>
              );
            return (
              <tr key={file.relative_path} data-file={file.relative_path} className="hover:bg-[var(--surface-hover)]">
                <td className={cn(TD, MONO)}>{file.relative_path}</td>
                <td className={cn(TD, 'text-right font-mono text-[12.5px] tabular-nums whitespace-nowrap')} title={`${file.size_bytes} bytes`}>
                  {fmtBytes(file.size_bytes)}
                </td>
                <td className={cn(TD, MONO, MUTED, 'whitespace-nowrap')} title={file.sha256}>
                  {fmtShortId(file.sha256)} <Copy text={file.sha256} label={`Copy sha256 of ${file.relative_path}`} />
                </td>
                <td className={cn(TD, MONO)}>{file.content_type ?? '—'}</td>
                {download && (
                  <td className={TD}>
                    <span className="flex items-center gap-3 whitespace-nowrap">
                      {preview.kind === 'blocked' ? (
                        <span className={cn(MUTED, 'text-[12px]')} title={preview.why}>
                          no preview
                        </span>
                      ) : (
                        <button type="button" className={LINK} aria-expanded="false" onClick={() => setOpen(file.relative_path)}>
                          Preview
                        </button>
                      )}
                      <a className={LINK} href={download} download>
                        Download
                      </a>
                    </span>
                  </td>
                )}
              </tr>
            );
          })}
        </DataTable>
      ) : (
        unsettled(result, `Loading files of ${input.cardRef.name}@${input.cardRef.version}`)
      )}
    </Section>
  );
}

/**
 * An exact Card's server-derived relationships: the Cards it references, then
 * one page of the Cards that reference it, each an exact version the host can
 * open, and the next page. `label` is the host's name for one edge, such as
 * "component of"; undefined keeps the alias or the direction.
 */
export function RelationshipList({
  input,
  result,
  actions = {},
  onaction,
  link,
  label,
}: RelationshipListProps & NavProps & { label?: (direction: 'references' | 'used by', relationship: CardRelationship) => string | undefined }) {
  return (
    <Section title="Relationships" description="Server-derived." padded={false}>
      {result.state === 'populated' ? (
        <>
          {result.data.outbound.length + result.data.inbound.length === 0 && <EmptyState title="No relationships" description="This version references no Card and no Card references it." className="py-6" />}
          <ul className="m-0 list-none divide-y divide-[var(--border-soft)] p-0">
            {(
              [
                ['references', result.data.outbound],
                ['used by', result.data.inbound],
              ] as const
            ).flatMap(([edge, refs]) =>
              refs.map((relationship) => {
                const named = label?.(edge, relationship) ?? relationship.alias ?? edge;
                return (
                  <li key={`${edge}:${fmtCardRef(relationship.ref)}`}>
                    <IntentNav
                      intent={{ name: 'card.open', input: { card_ref: relationship.ref } }}
                      link={link}
                      onaction={onaction}
                      title={`${named} ${fmtCardRef(relationship.ref)}`}
                      className="flex w-full cursor-pointer flex-wrap items-center gap-x-2 gap-y-1 border-0 bg-transparent px-4 py-2.5 text-left no-underline hover:bg-[var(--surface-hover)] focus-visible:outline-2 focus-visible:-outline-offset-2 focus-visible:outline-[var(--declare)]"
                    >
                      <Badge>{named}</Badge>
                      <span className="text-[12px] text-[var(--muted)]">{relationship.ref.kind}</span>
                      <span className={cn(MONO, 'text-[var(--declare)] [overflow-wrap:anywhere]')}>
                        {relationship.ref.name}@{relationship.ref.version}
                      </span>
                    </IntentNav>
                  </li>
                );
              }),
            )}
          </ul>
          <RelatedFooter next={result.data.next} open={actions['card.open']} more={actions['related.more']} link={link} onaction={onaction} />
        </>
      ) : (
        unsettled(result, `Loading relationships of ${input.cardRef.name}`)
      )}
    </Section>
  );
}

/** Splits text so odd parts are `{{placeholder}}` spans; display only, the server derives the variables. */
const PLACEHOLDER = /(\{\{[^{}]*\}\})/;
/** One content block as text; media keeps its literal source or `${media:name}` binding. */
const block = (part: { type: string; text?: string; source?: unknown }) =>
  part.type === 'text' ? (part.text ?? '') : `[${part.type}] ${typeof part.source === 'string' ? part.source : JSON.stringify(part.source)}`;

/** One turn as the provider receives it, its `{{variable}}` placeholders marked. */
function Turn({ label, heading, text }: { label: string; heading: string; text: string }) {
  return (
    <section aria-label={label} className="grid gap-1.5">
      <h3 className={EYEBROW}>{heading}</h3>
      <div className="rounded-[2px] border border-[var(--border-soft)] bg-[var(--surface-2)] px-3 py-2.5 font-mono text-[12.5px] leading-[1.6] whitespace-pre-wrap text-[var(--text)] [overflow-wrap:anywhere]">
        {text.split(PLACEHOLDER).map((part, index) =>
          index % 2 ? (
            <span key={index} className="rounded-[2px] bg-[var(--declare-soft)] px-0.5 text-[var(--declare)]">
              {part}
            </span>
          ) : (
            part
          ),
        )}
      </div>
    </section>
  );
}

/**
 * An exact Prompt as authored, which is exactly what the provider receives:
 * provider, model and response format, then portable system text and numbered
 * turns, or the native format's body unchanged, extension fields included. A
 * response schema is a closed row naming its fields, opened on request.
 */
export function PromptMessages({ input, result }: PromptMessagesProps) {
  if (result.state !== 'populated') return result.state === 'empty' ? null : unsettled(result, `Loading ${input.cardRef.name}@${input.cardRef.version}`);
  const spec = result.data;
  /** A named response format fits the chip; a schema is reference material, closed until asked for. */
  const schema = spec.response_format != null && typeof spec.response_format !== 'string' ? spec.response_format : undefined;
  const responseFormat = schema ? 'JSON schema' : (spec.response_format as string | null | undefined);
  /** The schema's top-level field names, so the closed row says what the response holds. */
  const fields = Object.keys((schema as { properties?: object } | undefined)?.properties ?? {}).join(', ');
  return (
    <Section title="Prompt" description="Exactly what the provider receives.">
      <div className="grid gap-4">
        <p className="m-0 flex flex-wrap gap-1.5">
          <Badge>provider {spec.provider}</Badge>
          <Badge>model {spec.model}</Badge>
          {spec.format && <Badge>native {spec.format}</Badge>}
          <Badge>response · {responseFormat ?? 'text'}</Badge>
        </p>
        {spec.body ? (
          <section aria-label="Native body" className="grid gap-1.5">
            <h3 className={EYEBROW}>Native body · unchanged</h3>
            <Source text={fmtYaml(spec.body)} />
          </section>
        ) : (
          <>
            {spec.system && <Turn label="System" heading="System" text={spec.system} />}
            {(spec.messages ?? []).map((message, index) => (
              <Turn key={index} label={`Message ${index + 1}`} heading={`${index + 1} · ${message.role}`} text={typeof message.content === 'string' ? message.content : message.content.map(block).join('\n\n')} />
            ))}
            {!spec.system && <p className={cn(SUB, 'm-0')}>No system message.</p>}
          </>
        )}
        {schema && (
          <details aria-label="Response format" className="rounded-[2px] border border-[var(--border-soft)]">
            <summary className="cursor-pointer px-3 py-2 font-mono text-[12px] text-[var(--muted)] hover:text-[var(--text)]">Response format · JSON schema{fields ? ` · ${fields}` : ''}</summary>
            <div className="border-t border-[var(--border-soft)] p-3">
              <Source text={JSON.stringify(schema, null, 2)} language="json" />
            </div>
          </details>
        )}
        {spec.settings && Object.keys(spec.settings).length > 0 && (
          <section aria-label="Settings" className="grid gap-1.5">
            <h3 className={EYEBROW}>Settings</h3>
            <Source text={fmtYaml(spec.settings)} />
          </section>
        )}
      </div>
    </Section>
  );
}

/** The variables the server's Prompt compiler derived from an exact Prompt. */
export function PromptVariables({ input, result }: PromptVariablesProps) {
  return (
    <Section title="Variables" description="Derived from the messages." padded={false}>
      {result.state === 'populated' ? (
        <DataTable label="Variables" columns={['Name', 'Kind']} className={NARROW}>
          {result.data.map((variable) => (
            <tr key={`${variable.kind}:${variable.name}`}>
              <td className={cn(TD, MONO)}>{variable.name}</td>
              <td className={cn(TD, MUTED)}>{variable.kind}</td>
            </tr>
          ))}
        </DataTable>
      ) : (
        unsettled(result, `Loading variables of ${input.cardRef.name}`)
      )}
    </Section>
  );
}

/** One page of the exact Agents whose spec references an exact Prompt, and the next page. */
export function UsedBy({ input, result, actions = {}, onaction, link }: UsedByProps & NavProps) {
  return (
    <Section title="Used by" description="Agents whose spec.prompt references this Card." padded={false}>
      {result.state === 'populated' ? (
        <>
          <DataTable label="Agents using this Prompt" columns={['Agent']} className={NARROW}>
            {result.data.users.map((user) => (
              <tr key={fmtCardRef(user)}>
                <td className={TD}>
                  <IntentNav intent={{ name: 'card.open', input: { card_ref: user } }} link={link} onaction={onaction} className={cn(LINK, MONO)} title={fmtCardRef(user)}>
                    {user.name}@{user.version}
                  </IntentNav>
                </td>
              </tr>
            ))}
          </DataTable>
          <RelatedFooter next={result.data.next} open={actions['card.open']} more={actions['related.more']} link={link} onaction={onaction} />
        </>
      ) : (
        unsettled(result, `Loading Agents using ${input.cardRef.name}`)
      )}
    </Section>
  );
}

/**
 * Where an exact Verifier version runs: one page of the Services and Agents
 * that reference it, the subject of each binding and when it runs, and the
 * next page.
 */
export function RunsOn({ input, result, actions = {}, onaction, link }: RunsOnProps & NavProps) {
  return (
    <Section title="Runs on" description="Bindings that pin this exact version." padded={false}>
      {result.state === 'populated' ? (
        <>
          <ul className="m-0 list-none divide-y divide-[var(--border-soft)] p-0">
            {result.data.owners.map((owner) => (
              <li key={fmtCardRef(owner.ref)} className="grid gap-1 px-4 py-2.5">
                <span className="flex flex-wrap items-center gap-2">
                  <Badge>{owner.ref.kind}</Badge>
                  <IntentNav intent={{ name: 'card.open', input: { card_ref: owner.ref } }} link={link} onaction={onaction} className={cn(LINK, MONO)} title={fmtCardRef(owner.ref)}>
                    {owner.ref.name}@{owner.ref.version}
                  </IntentNav>
                </span>
                {owner.bindings.length ? (
                  owner.bindings.map((binding, index) => (
                    <span key={index} className={SUB}>
                      {binding.subject ? `component ${binding.subject}` : 'the whole Card'} · {binding.when}
                    </span>
                  ))
                ) : (
                  <span className={SUB}>references this version without a binding</span>
                )}
              </li>
            ))}
          </ul>
          <RelatedFooter next={result.data.next} open={actions['card.open']} more={actions['related.more']} link={link} onaction={onaction} />
        </>
      ) : (
        unsettled(result, `Loading where ${input.cardRef.name}@${input.cardRef.version} runs`)
      )}
    </Section>
  );
}

const NODE_WORDS = { input: 'Input', step: 'Step', req: 'Requirement' } as const;

/** The authored block a node key names, exactly as the spec carries it. */
function declaration({ spec }: VerifierDefinitionData, key: string) {
  const [type, id] = key.split(/:(.*)/s) as [keyof typeof NODE_WORDS, string];
  const steps = spec.steps ?? [];
  const owner = steps.find((step) => step.requirements?.some((each) => each.id === id));
  const authored = type === 'input' ? spec.inputs?.[id] : type === 'step' ? steps.find((step) => step.id === id) : [...(spec.requirements ?? []), ...(owner?.requirements ?? [])].find((each) => each.id === id);
  if (authored === undefined) return undefined;
  const where = type === 'req' ? (owner ? `judged after step ${owner.id}` : 'judged after every step') : undefined;
  return { title: `${NODE_WORDS[type]} ${id}`, where, yaml: fmtYaml(type === 'input' ? { [id]: authored } : authored) };
}

/**
 * An exact Verifier as declared: its purpose, the graph of inputs, steps and
 * requirements, and the authored declaration of whichever node is selected.
 * Definition only: no execution state, and nothing here edits the Verifier.
 * The host keys this component by the exact version, so another one starts unselected.
 */
export function VerifierDefinition({ input, result }: VerifierDefinitionProps) {
  const [selected, setSelected] = useState('');
  if (result.state !== 'populated') return result.state === 'empty' ? null : unsettled(result, `Loading the definition of ${input.cardRef.name}@${input.cardRef.version}`);
  const shown = selected ? declaration(result.data, selected) : undefined;
  return (
    <>
      {result.data.spec.description && <p className="m-0 max-w-[80ch] text-[13.5px] text-[var(--muted)]">{result.data.spec.description}</p>}
      <div className="wyrd-verify">
        <VerifierGraph graph={result.data.graph} selected={selected} onSelect={setSelected} />
      </div>
      <Section title={shown?.title ?? 'Declaration'} description={shown?.where}>
        {shown ? <Source text={shown.yaml} label={shown.title} /> : <p className={cn(SUB, 'm-0')}>Select an input, step or requirement in the graph to read its declaration.</p>}
      </Section>
    </>
  );
}

/** Changed lines above which a field starts closed. */
const OPEN_LINES = 12;
const DIFF_MARK = { same: ' ', gap: ' ', removed: '−', added: '+' } as const;
const DIFF_TONE = { same: '', gap: 'text-[var(--muted)]', removed: 'bg-[var(--danger-soft)]', added: 'bg-[var(--ok-soft)]' } as const;
const asText = (value: unknown) => (value === undefined ? undefined : typeof value === 'string' ? value : fmtYaml(value));
const PAGES = 'flex flex-wrap items-center gap-2 border-t border-[var(--border-soft)] px-4 py-3';

/**
 * One page of a Prompt family's versions, highest SemVer precedence first,
 * each one a choice to compare with; once the reader chose one exact
 * counterpart, the authored differences from it to the shown version as a
 * unified diff: each changed field is a section counting its added and
 * removed lines, removed lines above added ones. A large change starts
 * closed. Nothing is compared, and no other version is read, until the reader
 * chooses. Choosing and paging are host navigations.
 */
export function VersionDiff({ input, result, actions = {}, onaction, link }: VersionDiffProps & NavProps) {
  if (result.state !== 'populated') return result.state === 'empty' ? null : unsettled(result, `Loading ${input.cardRef.name} versions`);
  const state = actions['prompt.compare'] ?? actions['card.versions'];
  const data = result.data;
  const comparison = data.comparison?.state === 'populated' ? data.comparison.data : undefined;
  const fields = (comparison?.changes ?? []).map((change) => {
    const lines = diffLines(asText(change.from), asText(change.to));
    const count = (kind: string) => lines.filter((line) => line.kind === kind).length;
    return { field: change.field, lines, added: count('added'), removed: count('removed') };
  });
  const nav = (intent: ActionIntent, text: string, className: string, title?: string) => (
    <IntentNav intent={intent} link={link} onaction={onaction} className={className} title={title}>
      {text}
    </IntentNav>
  );
  return (
    <>
      <Section title="Versions" description={`Highest version first; choose one to compare with v${input.cardRef.version}.`} padded={false}>
        {data.versions.state === 'populated' ? (
          <>
            <DataTable label="Versions" columns={['Version', 'Status', 'Registered', 'Compare']}>
              {data.versions.data.items.map((item) => {
                const current = item.version === input.cardRef.version;
                return (
                  <tr key={item.card_uid} aria-current={current ? 'page' : undefined} className={cn(current && 'bg-[var(--selected)]')}>
                    <td className={cn(TD, MONO)}>v{item.version}</td>
                    <td className={TD}>
                      <StatusBadge status={item.status} />
                    </td>
                    <td className={cn(TD, MONO, MUTED)}>{fmtInstant(parseInstant(item.created_at))}</td>
                    <td className={TD}>
                      {current ? (
                        <Badge tone="declare">shown</Badge>
                      ) : item.version === comparison?.other.version ? (
                        <Badge>compared</Badge>
                      ) : (
                        nav({ name: 'prompt.compare', input: { other_version: item.version, other_uid: item.card_uid } }, 'Compare', LINK, `Compare with v${item.version}`)
                      )}
                    </td>
                  </tr>
                );
              })}
            </DataTable>
            {data.versions.data.items.length < 2 && !input.cursor && !data.versions.data.next && (
              <EmptyState title={`Only version ${input.cardRef.version} is registered.`} description="Registering a new version lists it here to compare with." className="py-6" />
            )}
            {(input.cursor || data.versions.data.next) && (
              <div className={PAGES}>
                {input.cursor && nav({ name: 'card.versions', input: {} }, 'Highest versions', CONTROL)}
                {data.versions.data.next && nav({ name: 'card.versions', input: { cursor: data.versions.data.next } }, 'More versions', CONTROL)}
              </div>
            )}
          </>
        ) : (
          unsettled(data.versions, `Loading ${input.cardRef.name} versions`)
        )}
        {state && state.state !== 'pending' && (
          <div className="p-4">
            <ActionNotice state={state} />
          </div>
        )}
      </Section>
      {data.comparison && (
        <Section title={`Changes from v${input.otherVersion}`} description={`v${input.otherVersion} → v${input.cardRef.version}`} padded={false}>
          {data.comparison.state !== 'populated' ? (
            unsettled(data.comparison, `Comparing with v${input.otherVersion}`)
          ) : fields.length === 0 ? (
            <EmptyState title={`Versions ${input.otherVersion} and ${input.cardRef.version} are authored identically.`} />
          ) : (
            fields.map((each) => (
              <details key={each.field} aria-label={each.field} open={each.added + each.removed <= OPEN_LINES} className="border-t border-[var(--border-soft)] first:border-t-0">
                <summary className="flex cursor-pointer items-center gap-3 px-4 py-2 font-mono text-[12px] text-[var(--text)] hover:bg-[var(--surface-hover)]">
                  <span className="font-medium">{each.field}</span>
                  {each.added > 0 && <span className="text-[var(--ok)]">+{each.added}</span>}
                  {each.removed > 0 && <span className="text-[var(--danger)]">−{each.removed}</span>}
                </summary>
                <pre className="m-0 overflow-x-auto border-t border-[var(--border-soft)] bg-[var(--code-bg)] py-2 font-mono text-[12px] leading-[1.6] text-[var(--code-text)]">
                  {each.lines.map((line, index) => (
                    <span key={index} data-line={line.kind} className={cn('block px-4', DIFF_TONE[line.kind])}>
                      {DIFF_MARK[line.kind]} {line.text}
                    </span>
                  ))}
                </pre>
              </details>
            ))
          )}
        </Section>
      )}
    </>
  );
}

/**
 * One page of one Card family's registered versions, highest SemVer
 * precedence first, as the server ordered them. Each row opens that exact
 * version; the shown one is marked. Further pages continue from the server's
 * cursor, so Back returns to the page before. `cursor` is the page shown.
 */
export function VersionList({ base, current, cursor, versions }: { base: string; current: CardRef; cursor?: string; versions: Loaded<VersionPage> }) {
  const page = (next?: string) => `${base}/cards/detail${writeDetail(current, { tab: 'versions', versions: next })}`;
  return (
    <Section title="Versions" description="Registered versions, highest first." padded={false}>
      {versions.state === 'populated' ? (
        <>
          <DataTable label="Versions" columns={['Version', 'Status', 'Registered']}>
            {versions.data.items.map((item) => {
              const shown = item.version === current.version;
              return (
                <tr key={item.card_uid} aria-current={shown ? 'page' : undefined} className={cn('hover:bg-[var(--surface-hover)]', shown && 'bg-[var(--selected)]')}>
                  <td className={TD}>
                    <span className="flex items-center gap-2">
                      <Link className={cn(LINK, MONO)} to={`${base}/cards/detail${writeDetail({ kind: item.kind, name: item.name, version: item.version })}`}>
                        {item.version}
                      </Link>
                      {shown && <Badge tone="declare">shown</Badge>}
                    </span>
                  </td>
                  <td className={TD}>
                    <StatusBadge status={item.status} />
                  </td>
                  <td className={cn(TD, MONO, MUTED)}>{fmtInstant(parseInstant(item.created_at))}</td>
                </tr>
              );
            })}
          </DataTable>
          {(cursor || versions.data.next) && (
            <div className={PAGES}>
              {cursor && (
                <Link className={CONTROL} to={page()} preventScrollReset>
                  Highest versions
                </Link>
              )}
              {versions.data.next && (
                <Link className={CONTROL} to={page(versions.data.next)} preventScrollReset>
                  More versions
                </Link>
              )}
            </div>
          )}
        </>
      ) : (
        unsettled(versions, `Loading versions of ${current.name}`)
      )}
    </Section>
  );
}
