/**
 * One exact Card version (`/t/$tenantKey/cards/detail`). The URL names the
 * version, so a newer registration never replaces what a link opened. Every
 * tab and kind body draws from the one Card this page loads.
 */
import { useEffect, type ReactNode } from 'react';
import { useNavigate } from '@tanstack/react-router';
import { useInfiniteQuery, useQuery } from '@tanstack/react-query';
import { Check, ChevronDown } from 'lucide-react';
import { CardLink, KIND_ICONS } from '@spa/components/CardLink';
import { CELL, NextPageButton, PagedRead, WIDE } from '@spa/components/library';
import { CodeBlock } from '@spa/components/ui/CodeBlock';
import {
  CopyButton,
  Dropdown,
  KeyValueList,
  MENU_ROW,
  MENU_ROW_ACTIVE,
  Notice,
  ProblemNotice,
  SelectMenu,
  TableHead,
  TableRow,
  Tabs,
  cn,
} from '@spa/components/ui/core';
import type { Card, GetCardResponse } from '@spa/generated/contracts';
import { diffLines, fmtAgo, fmtCardRef, fmtShortId, fmtYaml } from '@spa/lib/format';
import type { CardSearch, CardTab } from '@spa/lib/investigation';
import { shownProblem } from '@spa/lib/problems';
import { cardListQueryOptions, exactCardQueryOptions, inboundCardsQueryOptions } from '@spa/lib/queries';
import { fmtTimestamp, readTimeZoneMode } from '@spa/lib/time';
import { TopBarActions, TopBarTitle, useRecordRecent, useTenantSession } from '@spa/routes/tenant/TenantLayout';
import { Compare } from '@spa/features/experiments/Compare';
import { RunPage } from '@spa/features/experiments/RunPage';
import { Runs } from '@spa/features/experiments/Runs';
import { KindSidebar } from './CardsPage';
import { Files } from './Files';
import { KindBody } from './KindBody';
import { Band, CopyIcon, Lifecycle, NOTE, PAD } from './parts';
import { ServiceCharts } from './ServiceCharts';

const TAB_LABELS: Readonly<Record<CardTab, string>> = {
  runs: 'Runs',
  overview: 'Overview',
  charts: 'Charts',
  versions: 'Versions',
  files: 'Files',
  yaml: 'YAML',
};

/** The exact reference of a registered Card. The server always answers its version. */
const identity = ({ kind, metadata }: Card) => ({
  kind,
  name: metadata.name,
  version: metadata.version ?? '',
  uid: metadata.uid ?? undefined,
});

export default function CardPage({ search }: { readonly search: CardSearch }) {
  const { tenant, principal_id } = useTenantSession();
  const card = useQuery(exactCardQueryOptions(tenant, principal_id, search));

  // A link's name and version are what its reader was told; a UID that names something else is not that Card.
  const found = card.data && identity(card.data.card);
  const contradicted =
    found &&
    ((search.name !== undefined && search.name !== found.name) ||
      (search.version !== undefined && search.version !== found.version));

  let body: ReactNode;
  if (card.error) {
    body = (
      <div className="p-6 max-[740px]:p-3.5">
        <ProblemNotice problem={shownProblem(card.error)} title={`${search.kind} unavailable`} />
      </div>
    );
  } else if (!card.data) {
    body = <p className={cn(NOTE, 'p-6')}>Loading {search.kind}…</p>;
  } else if (contradicted) {
    body = (
      <div className="p-6 max-[740px]:p-3.5">
        <Notice
          tone="warn"
          title="This link contradicts itself"
          detail={`Its UID belongs to ${fmtCardRef({ ...found, uid: undefined })}.`}
        >
          <CardLink card={found}>Open the Card with this UID</CardLink>
        </Notice>
      </div>
    );
  } else {
    body = <Loaded response={card.data} search={search} />;
  }

  return (
    <div className="h-full min-h-0 overflow-y-auto">
      <KindSidebar kind={search.kind} />
      {body}
    </div>
  );
}

function Loaded({ response, search }: { readonly response: GetCardResponse; readonly search: CardSearch }) {
  const { card, created_at } = response;
  const { tenant } = useTenantSession();
  const navigate = useNavigate();
  const recordRecent = useRecordRecent();
  const timeZone = readTimeZoneMode();
  const { kind } = card;
  const { name, version, uid } = identity(card);
  const Icon = KIND_ICONS[kind];
  const cardRef = fmtCardRef({ kind, name, version });

  useEffect(() => {
    const query = new URLSearchParams({ kind, name, version, ...(uid && { uid }) });
    recordRecent({
      key: `card:${tenant}:${kind}:${name}:${version}`,
      href: `/t/${encodeURIComponent(tenant)}/cards/detail?${query}`,
      label: `${name} v${version}`,
    });
  }, [kind, name, recordRecent, tenant, uid, version]);

  const apply = (change: Partial<CardSearch>, replace = false) =>
    void navigate({ to: '.', search: { ...search, ...change } as never, replace, resetScroll: false });
  /** Another version keeps the tab, list and range; a binding, file, Run or comparison belongs to the version it was chosen in. */
  const openVersion = (next: string) =>
    void navigate({
      to: '.',
      search: { kind, name, version: next, tab: search.tab, list: search.list, from: search.from, to: search.to } as never,
    });

  const tabs = (Object.keys(TAB_LABELS) as CardTab[]).filter(
    (each) => (each !== 'charts' || kind === 'Service') && (each !== 'runs' || kind === 'Experiment'),
  );
  /** The first tab, which a link need not name. */
  const [landing] = tabs;
  const tab = search.tab && tabs.includes(search.tab) ? search.tab : landing;
  const runs = kind === 'Experiment' && uid ? { experiment: { kind, name, version, uid }, search, apply } : null;

  return (
    <article aria-label={cardRef} data-card-uid={uid} className="flex min-h-full flex-col">
      <TopBarTitle
        title={name}
        version={
          <span className="flex shrink-0 items-center gap-2.5">
            <VersionMenu card={card} onOpen={openVersion} />
            {card.status && (
              <span className="max-[740px]:hidden">
                <Lifecycle phase={card.status.phase} />
              </span>
            )}
          </span>
        }
      />
      <TopBarActions>
        <CopyButton text={cardRef} label="Copy ref" />
      </TopBarActions>
      {runs && search.run ? (
        <RunPage runId={search.run} {...runs} />
      ) : runs && search.view === 'compare' ? (
        <Compare {...runs} />
      ) : (
        <>
          <div className={cn(PAD, 'flex shrink-0 items-center gap-4 border-b border-[var(--border)] bg-[var(--surface-2)]')}>
            <Tabs
              aria-label="Card views"
              className="min-w-0 flex-1 border-b-0"
              value={tab}
              onChange={(next) => apply({ tab: next === landing ? undefined : next })}
              tabs={tabs.map((id) => ({ id, label: TAB_LABELS[id] }))}
            />
            <p className="m-0 flex shrink-0 items-center gap-4 text-[13px] text-[var(--muted)] max-[1000px]:hidden">
              <span className="inline-flex items-center gap-1.5">
                <Icon size={14} aria-hidden="true" />
                {kind}
              </span>
              {uid && (
                <span className="inline-flex items-center gap-1.5" title={uid}>
                  UID <span className="font-mono text-[12px]">{fmtShortId(uid)}</span>
                  <CopyIcon text={uid} label="Copy UID" />
                </span>
              )}
              <span title={fmtTimestamp(created_at, timeZone)}>Registered {fmtAgo(Date.parse(created_at))}</span>
            </p>
          </div>

          {tab === 'runs' && (runs ? <Runs {...runs} /> : <NoUid />)}
          {tab === 'overview' && (
            <>
              {card.status?.message && (
                <div className={cn(PAD, 'py-3')}>
                  <Notice tone="info" title={card.status.message} />
                </div>
              )}
              <KindBody key={`${name}@${version}`} card={card} search={search} apply={apply} />
              <RelationshipsBand card={card} />
              <MetadataBand response={response} />
            </>
          )}
          {tab === 'charts' &&
            (uid ? <ServiceCharts uid={uid} name={name} version={version} search={search} apply={apply} /> : <NoUid />)}
          {tab === 'versions' && <Versions card={card} compare={search.compare} onCompare={(compare) => apply({ compare })} />}
          {tab === 'files' && (uid ? <Files uid={uid} file={search.file} onSelect={(file) => apply({ file })} /> : <NoUid />)}
          {tab === 'yaml' && (
            <div className={cn(PAD, 'py-4')}>
              <CodeBlock code={fmtYaml(card)} language="yaml" label={cardRef} copyable maxHeight="max-h-none" />
            </div>
          )}
        </>
      )}
    </article>
  );
}

const NoUid = () => <p className={cn(NOTE, PAD, 'py-4')}>This version has no UID to read by.</p>;

/* ── Versions ──────────────────────────────────────────────────────────── */

function useVersions(card: Card) {
  const { tenant, principal_id } = useTenantSession();
  return useInfiniteQuery(
    cardListQueryOptions(tenant, principal_id, {
      kind: card.kind,
      name: card.metadata.name,
      include_prerelease: true,
      order: 'version_desc',
    }),
  );
}

/** Chooses another version of this Card. The list is read when the menu opens. */
function VersionMenu({ card, onOpen }: { readonly card: Card; readonly onOpen: (version: string) => void }) {
  return (
    <Dropdown
      trigger={
        <>
          <span className="font-mono text-[12px]">v{identity(card).version}</span>
          <ChevronDown size={14} aria-hidden="true" />
        </>
      }
      triggerLabel={`Version ${identity(card).version}`}
      triggerClassName="h-7 px-2"
      panelLabel="Versions"
    >
      {(close) => (
        <VersionList
          card={card}
          onOpen={(version) => {
            close();
            if (version !== identity(card).version) onOpen(version);
          }}
        />
      )}
    </Dropdown>
  );
}

function VersionList({ card, onOpen }: { readonly card: Card; readonly onOpen: (version: string) => void }) {
  const versions = useVersions(card);
  return (
    <div className="max-h-[320px] min-w-[200px] overflow-y-auto">
      <PagedRead query={versions} loading="Loading versions…">
        {(pages) => (
          <>
            {pages
              .flatMap(({ items }) => items)
              .map(({ card_uid, version, status }) => {
                const current = version === identity(card).version;
                return (
                  <button
                    key={card_uid}
                    type="button"
                    aria-current={current ? 'true' : undefined}
                    onClick={() => onOpen(version)}
                    className={cn(MENU_ROW, current && MENU_ROW_ACTIVE)}
                  >
                    <span className="font-mono text-[12px]">v{version}</span>
                    {status !== 'active' && <span className="text-[12px] text-[var(--muted)]">{status}</span>}
                    {current && <Check size={14} aria-hidden="true" className="ml-auto" />}
                  </button>
                );
              })}
            <NextPageButton query={versions} variant="ghost">
              More versions
            </NextPageButton>
          </>
        )}
      </PagedRead>
    </div>
  );
}

function Versions({
  card,
  compare,
  onCompare,
}: {
  readonly card: Card;
  readonly compare?: string;
  readonly onCompare: (version: string | undefined) => void;
}) {
  const versions = useVersions(card);
  const { kind } = card;
  const { name, version } = identity(card);
  const timeZone = readTimeZoneMode();
  return (
    <>
      <PagedRead query={versions} loading="Loading versions…">
        {(pages) => {
          const items = pages.flatMap((page) => page.items);
          const others = items.filter((each) => each.version !== version);
          return (
            <>
              <table aria-label="Versions" className="w-full table-fixed border-collapse text-left">
                <TableHead>
                  <tr>
                    <th scope="col" className={cn(CELL, 'w-[26%]')}>
                      Version
                    </th>
                    <th scope="col" className={cn(CELL, 'w-[22%]')}>
                      Status
                    </th>
                    <th scope="col" className={cn(CELL, WIDE)}>
                      UID
                    </th>
                    <th scope="col" className={cn(CELL, 'w-[26%] text-right')}>
                      Registered
                    </th>
                  </tr>
                </TableHead>
                <tbody>
                  {items.map((each) => (
                    <TableRow key={each.card_uid} selected={each.version === version} className="h-9 border-[var(--border-soft)]">
                      <td className={CELL}>
                        <CardLink card={{ kind, name, version: each.version, uid: each.card_uid }} className="font-mono text-[12px]">
                          v{each.version}
                        </CardLink>
                        {each.version === version && <span className="ml-2 text-[12px] text-[var(--muted)]">Open</span>}
                      </td>
                      <td className={CELL}>
                        <Lifecycle phase={each.status} />
                      </td>
                      <td className={cn(CELL, WIDE, 'font-mono text-[12px] text-[var(--muted)]')} title={each.card_uid}>
                        {fmtShortId(each.card_uid)}
                      </td>
                      <td className={cn(CELL, 'text-right text-[var(--muted)]')}>{fmtTimestamp(each.created_at, timeZone)}</td>
                    </TableRow>
                  ))}
                </tbody>
              </table>
              <div className={cn(PAD, 'flex flex-wrap items-center gap-3 border-b border-[var(--border)] py-3 text-[13px]')}>
                <NextPageButton query={versions} variant="ghost">
                  More versions
                </NextPageButton>
                {others.length === 0 ? (
                  <span className="text-[var(--muted)]">This is the only version you can read.</span>
                ) : (
                  <SelectMenu
                    ariaLabel="Compare with"
                    prefix="Compare with"
                    placeholder={compare ? `v${compare}` : 'choose a version'}
                    value={compare ?? ''}
                    options={others.map((each) => ({ value: each.version, label: `v${each.version}` }))}
                    onChange={(next) => onCompare(next || undefined)}
                    triggerClassName="px-2.5 text-[13px]"
                  />
                )}
              </div>
            </>
          );
        }}
      </PagedRead>
      {compare && compare !== version && <Comparison card={card} other={compare} />}
    </>
  );
}

const DIFF = {
  same: { mark: ' ', className: '' },
  removed: { mark: '-', className: 'bg-[var(--danger-soft)] text-[var(--danger-text)]' },
  added: { mark: '+', className: 'bg-[var(--ok-soft)] text-[var(--ok-text)]' },
  gap: { mark: ' ', className: 'text-[var(--muted)] italic' },
} as const;

/** What this version's spec changed from the chosen one's. */
function Comparison({ card, other }: { readonly card: Card; readonly other: string }) {
  const { tenant, principal_id } = useTenantSession();
  const { kind } = card;
  const { name, version } = identity(card);
  const base = useQuery(exactCardQueryOptions(tenant, principal_id, { kind, name, version: other }));
  const lines = base.data ? diffLines(fmtYaml(base.data.card.spec), fmtYaml(card.spec)) : [];
  return (
    <Band title={`Spec changes from v${other} to v${version}`}>
      <div className={cn(PAD, 'pb-4')}>
        {base.error ? (
          <ProblemNotice problem={shownProblem(base.error)} title={`v${other} unavailable`} />
        ) : !base.data ? (
          <p className={NOTE}>Loading v{other}…</p>
        ) : lines.every(({ kind: change }) => change === 'same' || change === 'gap') ? (
          <p className={NOTE}>The specs are identical.</p>
        ) : (
          <pre
            aria-label="Spec changes"
            className="m-0 overflow-x-auto rounded-md border border-[var(--border)] bg-[var(--code-bg)] py-2 font-mono text-[12px] leading-[1.6]"
          >
            {lines.map((line, index) => (
              <div key={index} className={cn('px-3', DIFF[line.kind].className)}>
                {DIFF[line.kind].mark} {line.text}
              </div>
            ))}
          </pre>
        )}
      </div>
    </Band>
  );
}

/* ── Relationships and metadata ────────────────────────────────────────── */

function RelationshipsBand({ card }: { readonly card: Card }) {
  const { tenant, principal_id } = useTenantSession();
  const inbound = useInfiniteQuery(inboundCardsQueryOptions(tenant, principal_id, identity(card)));
  const outbound = card.relationships?.outbound_refs ?? [];
  return (
    <Band title="Relationships">
      <div className={cn(PAD, 'grid gap-x-8 gap-y-5 pb-5 min-[900px]:grid-cols-2')}>
        <section aria-label="Uses" className="min-w-0">
          <h3 className="m-0 mb-2 text-[13px] font-medium text-[var(--muted)]">Uses</h3>
          {outbound.length === 0 ? (
            <p className={NOTE}>No Cards.</p>
          ) : (
            <ul className="m-0 grid list-none gap-2 p-0 text-[13px]">
              {outbound.map(({ alias, ref }, index) => (
                <Related key={index} card={ref} alias={alias} />
              ))}
            </ul>
          )}
        </section>
        <section aria-label="Used by" className="min-w-0">
          <h3 className="m-0 mb-2 text-[13px] font-medium text-[var(--muted)]">Used by</h3>
          <PagedRead query={inbound} loading="Loading Cards that use this…">
            {(pages) => {
              const items = pages.flatMap((page) => page.items);
              if (items.length === 0) return <p className={NOTE}>No Cards you can read.</p>;
              return (
                <>
                  <ul className="m-0 grid list-none gap-2 p-0 text-[13px]">
                    {items.map(({ card: each }) => (
                      <Related key={each.card_uid} card={{ ...each, uid: each.card_uid }} />
                    ))}
                  </ul>
                  <NextPageButton query={inbound} variant="ghost">
                    More Cards
                  </NextPageButton>
                </>
              );
            }}
          </PagedRead>
        </section>
      </div>
    </Band>
  );
}

function Related({ card, alias }: { readonly card: Parameters<typeof CardLink>[0]['card']; readonly alias?: string | null }) {
  const Icon = KIND_ICONS[card.kind];
  return (
    <li className="flex min-w-0 items-center gap-2">
      <Icon size={14} aria-hidden="true" className="shrink-0 text-[var(--declare)]" />
      <span className="w-[76px] shrink-0 text-[var(--muted)]">{card.kind}</span>
      <CardLink card={card} />
      {alias && <span className="truncate font-mono text-[12px] text-[var(--muted)]">{alias}</span>}
    </li>
  );
}

function MetadataBand({ response: { card, created_at, updated_at } }: { readonly response: GetCardResponse }) {
  const { uid, spec_hash, artifact_hash, labels, annotations } = card.metadata;
  const timeZone = readTimeZoneMode();
  const copied = (value: string | null | undefined, label: string) =>
    value && (
      <span className="inline-flex items-center gap-2">
        {value}
        <CopyIcon text={value} label={label} />
      </span>
    );
  const pairs = (values: Readonly<Record<string, unknown>> | undefined) =>
    values && Object.keys(values).length > 0
      ? Object.entries(values).map(([key, value]) => (
          <span key={key} className="block">
            {key} = {typeof value === 'string' ? value : JSON.stringify(value)}
          </span>
        ))
      : undefined;
  return (
    <Band title="Metadata" className="border-b-0">
      <div className={cn(PAD, 'max-w-[900px] pb-6')}>
        <KeyValueList
          className="text-[13px]"
          items={[
            { label: 'UID', value: copied(uid, 'Copy full UID'), mono: true },
            { label: 'Registered', value: fmtTimestamp(created_at, timeZone) },
            { label: 'Updated', value: fmtTimestamp(updated_at, timeZone) },
            { label: 'Spec hash', value: copied(spec_hash, 'Copy spec hash'), mono: true },
            { label: 'Artifact hash', value: copied(artifact_hash, 'Copy artifact hash'), mono: true },
            { label: 'Labels', value: pairs(labels), mono: true },
            { label: 'Annotations', value: pairs(annotations), mono: true },
          ].filter(({ value }) => Boolean(value))}
        />
      </div>
    </Band>
  );
}
