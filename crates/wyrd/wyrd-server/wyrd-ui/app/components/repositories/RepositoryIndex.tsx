/**
 * The Repositories index: one row per Repository Card family or reachable
 * GitHub repository without a Card. Registration, GitHub access and automatic
 * verification are separate columns; the search and Show choice are intents.
 */
import type { ActionProps } from 'wyrd-ai-ui/contract';
import { ACCESS_WORDS, READINESS_WORDS, readinessWhy, type RepositoryIndexInput, type RepositoryIndexProps } from 'wyrd-ai-ui/loaders';
import { Badge, Button, EmptyState, Input, Notice, PageHeader, Section, Tabs } from '~/components/ui/primitives';
import { ActionNotice, BODY, DataTable, Fact, LINK, MONO, NOTE, ProblemNotice, SUB, TD } from './parts';

const SHOWS = [
  { id: 'all', label: 'All' },
  { id: 'ready', label: 'Ready' },
  { id: 'inactive', label: 'Not verifying' },
  { id: 'undeclared', label: 'No Card' },
] as const;

export function RepositoryIndex({ input, result, actions = {}, onaction }: RepositoryIndexProps & ActionProps) {
  const show = input.show ?? 'all';
  const disabled = !onaction;
  const filter = (next: RepositoryIndexInput) =>
    onaction?.({
      name: 'repository.filter',
      input: { ...(next.query ? { query: next.query } : {}), ...(next.show && next.show !== 'all' ? { show: next.show } : {}), ...(next.cursor ? { cursor: next.cursor } : {}) },
    });
  const connect = () => onaction?.({ name: 'connection.open', input: {} });
  const data = result.state === 'populated' ? result.data : undefined;

  return (
    <>
      <PageHeader
        title="Repositories"
        description="Repository Cards and the GitHub repositories this tenant can reach. Registration, GitHub access and automatic verification are separate facts."
        actions={
          <Button disabled={disabled} onClick={connect}>
            GitHub connection
          </Button>
        }
      />
      <div className={BODY}>
        {result.state === 'loading' && <EmptyState title="Loading repositories" />}
        {(result.state === 'denied' || result.state === 'error') && <ProblemNotice problem={result.problem} />}
        {data && (
          <>
            {data.connection.state !== 'populated' ? (
              <Notice
                tone="warn"
                title="GitHub connection unavailable"
                code={data.connection.problem.code}
                detail={`${data.connection.problem.title}. Access reads as each Repository Card reports it.`}
              />
            ) : (
              data.connection.data.state !== 'active' && (
                <Notice
                  tone="warn"
                  title={data.connection.data.state === 'suspended' ? 'GitHub installation access is lost.' : 'GitHub is not connected.'}
                  detail="Registered Repository Cards stay readable; no new verification starts."
                >
                  <button type="button" className={LINK} disabled={disabled} onClick={connect}>
                    Connection settings
                  </button>
                </Notice>
              )
            )}
            <ActionNotice state={actions['repository.filter'] ?? actions['card.open'] ?? actions['repository.declare'] ?? actions['connection.open']} />
            <Section padded={false}>
              <Tabs aria-label="Show" tabs={SHOWS} value={show} onChange={(next) => filter({ query: input.query, show: next })} />
              <div className="flex flex-wrap items-center gap-3 border-b border-[var(--border-soft)] px-4 py-2.5">
                <form
                  role="search"
                  className="min-w-[240px] flex-1 basis-[320px]"
                  onSubmit={(event) => {
                    event.preventDefault();
                    filter({ query: String(new FormData(event.currentTarget).get('query') ?? '').trim(), show });
                  }}
                >
                  <Input
                    key={input.query ?? ''}
                    type="search"
                    name="query"
                    placeholder="Filter by Card or GitHub repository"
                    aria-label="Filter repositories"
                    defaultValue={input.query ?? ''}
                    disabled={disabled}
                  />
                </form>
                <span className="font-mono text-[12px] text-[var(--muted)]" aria-live="polite">
                  {data.rows.length} of {data.total} shown
                </span>
                {data.next && (
                  <Button size="xs" disabled={disabled} onClick={() => filter({ query: input.query, show, cursor: data.next })}>
                    Next page
                  </Button>
                )}
              </div>
              {data.rows.length === 0 ? (
                <EmptyState
                  title={input.query || show !== 'all' ? 'No repositories match this filter.' : 'No repositories yet'}
                  description={input.query || show !== 'all' ? undefined : 'No Repository Card is registered and the GitHub connection reaches no repository.'}
                />
              ) : (
                <DataTable label="Repositories" columns={['Repository', 'Card version', 'GitHub access', 'Automatic verification']}>
                  {data.rows.map((row) => {
                    const card = row.card;
                    return (
                      <tr key={card?.name ?? `github:${row.repositoryId}`} className="hover:bg-[var(--surface-hover)]">
                        <td className={TD}>
                          {card ? (
                            <>
                              <button
                                type="button"
                                className={`${LINK} ${MONO}`}
                                disabled={disabled}
                                onClick={() => onaction?.({ name: 'card.open', input: { card_ref: { kind: 'Repository', name: card.name, version: card.opens } } })}
                              >
                                {card.name}
                              </button>
                              <span className={SUB}>Repository Card{row.fullName ? ` · ${row.fullName}` : ''}</span>
                            </>
                          ) : (
                            <>
                              <button
                                type="button"
                                className={`${LINK} ${MONO}`}
                                disabled={disabled}
                                onClick={() => onaction?.({ name: 'repository.declare', input: { repository_id: row.repositoryId } })}
                              >
                                {row.fullName}
                              </button>
                              <span className={`${SUB} mt-0.5`}>
                                <Badge>no Card</Badge> GitHub repository only
                              </span>
                            </>
                          )}
                        </td>
                        <td className={TD}>
                          {card?.selected ? (
                            <>
                              <span className={MONO}>{card.selected}</span>
                              <span className={SUB}>selected of {card.versions}</span>
                            </>
                          ) : card ? (
                            <>
                              <span className={`${MONO} text-[var(--muted)]`}>none selected</span>
                              <span className={SUB}>
                                {card.versions} version{card.versions === 1 ? '' : 's'}
                              </span>
                            </>
                          ) : (
                            <span className={`${MONO} text-[var(--muted)]`}>—</span>
                          )}
                        </td>
                        <td className={TD}>
                          <Fact {...ACCESS_WORDS[row.access]} />
                        </td>
                        <td className={TD}>
                          <Fact {...READINESS_WORDS[row.readiness]} />
                          <span className={`${SUB} mt-0.5`}>{readinessWhy(row.readiness, row.bindings, card?.selected)}</span>
                        </td>
                      </tr>
                    );
                  })}
                </DataTable>
              )}
            </Section>
            <p className={NOTE}>Granting GitHub access never registers a Repository Card or binds Verifiers. Declare a wyrd.toml to register one.</p>
          </>
        )}
      </div>
    </>
  );
}
