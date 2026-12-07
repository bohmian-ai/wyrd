/**
 * One exact Repository Card version: the viewed version apart from the
 * selected policy, the three separate facts, its exact Verifier bindings and
 * the read-only declaration. Viewing a version never selects it, and nothing
 * here edits, activates, pauses or rolls back policy.
 */
import type { ActionIntent, ActionProps, IntentLink } from 'wyrd-ai-ui/contract';
import { ACCESS_WORDS, READINESS_WORDS, accessWhy, readinessWhy, type RepositoryPolicyProps } from 'wyrd-ai-ui/loaders';
import { Badge, EmptyState, KeyValueList, Notice, PageHeader, Section, Tabs } from '~/components/ui/primitives';
import { Code, CopyButton } from '~/components/verify/parts';
import { ActionNotice, BODY, CONTROL, DataTable, Fact, IntentNav, LINK, MONO, NOTE, ProblemNotice, SUB, TD } from './parts';

const BINDING = {
  active: { glyph: '●', tone: 'ok' },
  'inactive · no access': { glyph: '⊘', tone: 'warn' },
  'not selected': { glyph: '○', tone: 'muted' },
} as const;
const DECLARATIONS = [
  { id: 'yaml', label: 'Card YAML' },
  { id: 'toml', label: 'wyrd.toml' },
] as const;

/** `link` is the URL a routing host gives an intent: each navigation is then a real link. Without one, it is a button. */
export function RepositoryPolicy({ input, result, actions = {}, onaction, link }: RepositoryPolicyProps & ActionProps & { link?: IntentLink }) {
  const viewed = input.cardRef.version;
  const identity = `Repository/${input.cardRef.name}@${viewed}`;
  const declaration = input.declaration ?? 'yaml';
  const view = (version: string): ActionIntent => ({ name: 'card.version', input: { card_ref: { ...input.cardRef, version } } });
  const nav = { link, onaction };

  if (result.state === 'loading') return <EmptyState title={`Loading ${input.cardRef.name}@${viewed}`} />;
  if (result.state === 'denied' || result.state === 'error') {
    return (
      <div className={BODY}>
        <ProblemNotice problem={result.problem} />
      </div>
    );
  }
  if (result.state !== 'populated') return null;
  const data = result.data;
  const spec = data.card.spec as { host: string; repository_id: string };
  const selected = data.selectedVersion;

  return (
    <>
      <PageHeader
        eyebrow="Repository"
        title={
          <span className="flex flex-wrap items-center gap-2.5">
            <span className="font-mono">{data.card.metadata.name}</span>
            <IntentNav {...nav} className={`${CONTROL} font-mono`} intent={data.versions ? view(viewed) : { name: 'card.versions', input: {} }}>
              {viewed} {data.versions ? '▴' : '▾'}
            </IntentNav>
            {data.selected ? <Badge tone="ok">✓ selected</Badge> : <Badge>not selected · viewing only</Badge>}
          </span>
        }
        description={
          <span className="font-mono text-[12px]">
            {identity}
            {data.card.metadata.uid && ` · uid ${data.card.metadata.uid}`}
          </span>
        }
        actions={
          <>
            <CopyButton className={CONTROL} label="Copy identity" text={identity} />
            <CopyButton className={CONTROL} label="Copy link" text={() => window.location.href} />
            {data.fullName ? (
              <a className={CONTROL} href={`https://${spec.host}/${data.fullName}`} target="_blank" rel="noopener noreferrer">
                {data.fullName} ↗
              </a>
            ) : (
              <Badge>repository_id {spec.repository_id}</Badge>
            )}
          </>
        }
      />
      <div className={BODY}>
        <ActionNotice state={actions['card.version'] ?? actions['card.open'] ?? actions['repository.declaration'] ?? actions['connection.open']} />
        {data.versions && (
          <Section title={`Versions of ${data.card.metadata.name}`}>
            {data.versions.state === 'populated' ? (
              <nav aria-label={`Versions of ${data.card.metadata.name}`} className="flex flex-wrap items-center gap-x-4 gap-y-2">
                {!data.versions.data.items.some((item) => item.version === viewed) && (
                  <span aria-current="page" className={`${MONO} font-semibold text-[var(--text)]`}>
                    {viewed} · viewing
                  </span>
                )}
                {data.versions.data.items.map((item) => (
                  <IntentNav
                    key={item.card_uid}
                    {...nav}
                    intent={view(item.version)}
                    current={item.version === viewed}
                    className={`${LINK} ${MONO} aria-[current=true]:font-semibold aria-[current=true]:text-[var(--text)]`}
                  >
                    {item.version === selected ? `${item.version} · selected` : item.version}
                  </IntentNav>
                ))}
                {data.versions.data.next && (
                  <IntentNav {...nav} intent={{ name: 'card.versions', input: { cursor: data.versions.data.next } }}>
                    More versions
                  </IntentNav>
                )}
              </nav>
            ) : (
              <ProblemNotice problem={data.versions.problem} />
            )}
          </Section>
        )}
        {!data.selected && selected && (
          <Notice
            title={`You are viewing ${viewed}`}
            detail={`Automatic verification uses the selected version ${selected}; viewing does not change it. To select ${viewed} again, declare it with wyrd declare.`}
          >
            <IntentNav {...nav} intent={view(selected)}>
              View {selected}
            </IntentNav>
          </Notice>
        )}
        <Section>
          <KeyValueList
            layout="grid"
            className="grid-cols-[repeat(auto-fill,minmax(260px,1fr))]"
            items={[
              {
                label: 'Card',
                value: (
                  <>
                    <Fact glyph="●" word="Registered" tone="ok" />
                    <span className={`${SUB} mt-1`}>{data.readiness === undefined ? 'selection unavailable' : selected ? `selected ${selected}` : 'none selected'}</span>
                  </>
                ),
              },
              {
                label: 'GitHub access',
                value: (
                  <>
                    <Fact {...ACCESS_WORDS[data.access]} />
                    <span className={`${SUB} mt-1`}>{accessWhy(data.access, data.fullName)}</span>
                    <IntentNav {...nav} document intent={{ name: 'connection.open', input: {} }} className={`${LINK} text-[12px]`}>
                      Manage connection
                    </IntentNav>
                  </>
                ),
              },
              {
                label: 'Automatic verification',
                value: data.readiness ? (
                  <>
                    <Fact {...READINESS_WORDS[data.readiness]} />
                    <span className={`${SUB} mt-1`}>{readinessWhy(data.readiness, data.selectedBindings ?? 0, selected)}</span>
                  </>
                ) : (
                  <>
                    <Fact glyph="○" word="Unavailable" tone="muted" />
                    <span className={`${SUB} mt-1`}>This version carries no Repository status.</span>
                  </>
                ),
              },
            ]}
          />
        </Section>
        <div className="grid grid-cols-1 items-start gap-4 xl:grid-cols-[minmax(0,3fr)_minmax(0,2fr)]">
          <Section title={<span className="font-mono text-[13px]">verified_by · {identity}</span>} padded={false}>
            {data.bindings.length ? (
              <DataTable label="Verifier bindings" columns={['Verifier', 'Exact version', 'Starts on', 'Binding', 'Definition']}>
                {data.bindings.map((binding, index) => (
                  <tr key={index}>
                    <td className={`${TD} ${MONO}`}>{binding.name}</td>
                    <td className={`${TD} ${MONO}`}>{binding.version ?? '—'}</td>
                    <td className={`${TD} ${MONO}`}>{binding.startsOn}</td>
                    <td className={TD}>
                      <Fact {...BINDING[binding.state]} word={binding.state} />
                    </td>
                    <td className={TD}>
                      {binding.ref ? (
                        <IntentNav {...nav} document intent={{ name: 'card.open', input: { card_ref: binding.ref } }} title={`Verifier/${binding.ref.name}@${binding.ref.version}`}>
                          Verifier definition
                        </IntentNav>
                      ) : (
                        <span className="text-[var(--muted)]">not an exact Card</span>
                      )}
                    </td>
                  </tr>
                ))}
              </DataTable>
            ) : (
              <EmptyState
                title={`Version ${viewed} declares verifier = []`}
                description="Pull requests start no automatic verification; GitHub access is unaffected."
              />
            )}
          </Section>
          <Section title="Declaration" description="Read-only. Change policy by editing the declaration and running wyrd declare." padded={false}>
            <Tabs
              aria-label="Declaration format"
              tabs={DECLARATIONS.map((tab) => ({ ...tab, disabled: !onaction }))}
              value={declaration}
              onChange={(next) => onaction?.({ name: 'repository.declaration', input: { declaration: next } })}
            />
            <div className="wyrd-verify flex flex-col gap-2 p-4">
              <Code text={data.declaration} language={declaration === 'toml' ? 'toml' : 'yaml'} label="Declaration" />
              {declaration === 'toml' && <p className={NOTE}>Reconstructed from the Card: a projection of its bindings, not the file that was declared.</p>}
            </div>
          </Section>
        </div>
      </div>
    </>
  );
}
