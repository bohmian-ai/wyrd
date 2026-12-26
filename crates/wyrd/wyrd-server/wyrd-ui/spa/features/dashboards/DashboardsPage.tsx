/**
 * Saved dashboards (`/t/$tenantKey/dashboards`), most recently saved first.
 * Rows come from the list alone: no definition is read and no panel runs.
 */
import { useId, useState, type FormEvent } from 'react';
import { Link, useNavigate } from '@tanstack/react-router';
import { useMutation, useQueryClient } from '@tanstack/react-query';
import { ArrowDown, ArrowRight, Check, Layers, LayoutGrid, Plus, Server } from 'lucide-react';
import {
  Access,
  CELL,
  Family,
  HEADING,
  NextPageButton,
  PagedRead,
  SearchInput,
  Segmented,
  SidebarRow,
  WIDE,
  familyOf,
  useAssetLibrary,
} from '@spa/components/library';
import {
  Badge,
  Button,
  FOCUS,
  Field,
  Modal,
  ProblemNotice,
  SelectMenu,
  TableHead,
  TableRow,
  TextInput,
  Textarea,
  cn,
} from '@spa/components/ui/core';
import type { AnalyticsAssetSummary } from '@spa/generated/contracts';
import { fmtAgo } from '@spa/lib/format';
import { postCreateAnalyticsAsset } from '@spa/lib/http';
import { shownProblem } from '@spa/lib/problems';
import { publishSavedAsset } from '@spa/lib/queries';
import { fmtTimestamp, readTimeZoneMode } from '@spa/lib/time';
import { SidebarExtra, TopBarActions, useSidebarVisible, useTenantSession } from '@spa/routes/tenant/TenantLayout';

const LIFECYCLES = [
  { value: 'active', label: 'Active' },
  { value: 'archived', label: 'With archived' },
] as const;

export default function DashboardsPage() {
  const sidebar = useSidebarVisible();
  const [search, setSearch] = useState('');
  const [serviceSearch, setServiceSearch] = useState('');
  const [family, setFamily] = useState<string | null>(null);
  const [lifecycle, setLifecycle] = useState<(typeof LIFECYCLES)[number]['value']>('active');
  const [creating, setCreating] = useState(false);

  const { library, families } = useAssetLibrary('dashboard', family, lifecycle === 'archived');
  const needle = search.trim().toLowerCase();
  const serviceNeedle = serviceSearch.trim().toLowerCase();
  const shownFamilies = families.filter((name) => name.toLowerCase().includes(serviceNeedle));

  return (
    <div className="flex h-full min-h-0 flex-col">
      <h1 className="sr-only">Saved dashboards</h1>
      <TopBarActions>
        <Button type="button" variant="primary" onClick={() => setCreating(true)}>
          <Plus size={15} aria-hidden="true" />
          New dashboard
        </Button>
      </TopBarActions>
      <SidebarExtra>
        <section aria-label="Service family" className="grid min-w-0 grid-cols-[minmax(0,1fr)] pt-1">
          <h2 className={HEADING}>Service family</h2>
          <SearchInput label="Find a service" value={serviceSearch} onChange={setServiceSearch} className="mb-1.5" />
          <SidebarRow
            active={family === null}
            icon={<Layers size={15} aria-hidden="true" className="shrink-0" />}
            trailing={family === null && <Check size={14} aria-hidden="true" className="shrink-0" />}
            onClick={() => setFamily(null)}
          >
            All dashboards
          </SidebarRow>
          {shownFamilies.map((name) => (
            <SidebarRow
              key={name}
              active={family === name}
              icon={<Server size={15} aria-hidden="true" className="shrink-0" />}
              trailing={family === name && <Check size={14} aria-hidden="true" className="shrink-0" />}
              onClick={() => setFamily(name)}
            >
              {name}
            </SidebarRow>
          ))}
          {serviceNeedle !== '' && shownFamilies.length === 0 && (
            <p className="m-0 px-[9px] py-1 text-[13px] text-[var(--muted)]">No matching services</p>
          )}
        </section>
      </SidebarExtra>

      <div className="flex shrink-0 flex-wrap items-center gap-2.5 border-b border-[var(--border)] px-5 py-2.5 max-[740px]:px-3">
        <SearchInput
          label="Search dashboards by name"
          value={search}
          onChange={setSearch}
          className="min-w-[180px] flex-1 max-[740px]:basis-full"
        />
        {!sidebar && (
          <SelectMenu
            ariaLabel="Service family"
            value={family ?? ''}
            options={[{ value: '', label: 'All dashboards' }, ...families.map((name) => ({ value: name, label: name }))]}
            onChange={(name) => setFamily(name || null)}
            triggerClassName="max-w-[180px] px-2.5 text-[13px]"
          />
        )}
        <Segmented
          label="Lifecycle"
          options={LIFECYCLES}
          value={lifecycle}
          onChange={setLifecycle}
          className="max-[740px]:ml-auto"
        />
      </div>

      <div className="min-h-0 flex-1 overflow-y-auto">
        <PagedRead query={library} loading="Loading dashboards…">
          {(pages) => {
            const loaded = pages.flatMap(({ assets }) => assets);
            const shown = loaded.filter(({ title }) => title.toLowerCase().includes(needle));
            return (
              <>
                <div className="flex min-h-[46px] items-center gap-x-3 px-5 text-[13px] text-[var(--muted)] max-[740px]:px-3">
                  <h2 className="m-0 min-w-0 truncate text-[14px] font-semibold text-[var(--text)]">
                    {needle !== '' ? 'Search results' : (family ?? 'Dashboards')}
                  </h2>
                  <span role="status" className="min-w-0 truncate">
                    {shown.length} shown
                    {needle !== '' && library.hasNextPage && ` · searched the ${loaded.length} loaded so far`}
                  </span>
                  <span className="ml-auto shrink-0">
                    <NextPageButton query={library} variant="ghost">
                      Older
                      <ArrowRight size={14} aria-hidden="true" />
                    </NextPageButton>
                  </span>
                </div>
                {shown.length > 0 ? (
                  <DashboardTable dashboards={shown} />
                ) : (
                  <div className="border-t border-[var(--border)] px-5 py-6 text-[13px] text-[var(--muted)] max-[740px]:px-3">
                    {needle !== '' || family !== null ? (
                      <>
                        No matching dashboards.{' '}
                        <Button
                          type="button"
                          size="xs"
                          variant="ghost"
                          onClick={() => {
                            setSearch('');
                            setFamily(null);
                          }}
                        >
                          Clear filters
                        </Button>
                      </>
                    ) : library.hasNextPage ? (
                      'No dashboards you can read on this page.'
                    ) : (
                      'No saved dashboards.'
                    )}
                  </div>
                )}
              </>
            );
          }}
        </PagedRead>
      </div>

      {creating && <NewDashboard onClose={() => setCreating(false)} />}
    </div>
  );
}

function DashboardTable({ dashboards }: { readonly dashboards: readonly AnalyticsAssetSummary[] }) {
  const { tenant } = useTenantSession();
  const timeZone = readTimeZoneMode();
  return (
    <table aria-label="Saved dashboards" className="w-full table-fixed border-collapse text-left">
      <TableHead className="border-b-0 shadow-[inset_0_1px_0_var(--border),inset_0_-1px_0_var(--border)]">
        <tr>
          <th scope="col" className={CELL}>
            Name
          </th>
          <th scope="col" className={cn(CELL, 'w-[16%] max-[740px]:w-[29%]')}>
            Association
          </th>
          <th scope="col" className={cn(CELL, WIDE, 'w-[9%]')}>
            Revision
          </th>
          <th scope="col" aria-sort="descending" className={cn(CELL, WIDE, 'w-[13%]')}>
            <span className="inline-flex items-center gap-1">
              Last saved
              <ArrowDown size={13} aria-hidden="true" className="text-[var(--declare)]" />
            </span>
          </th>
          <th scope="col" className={cn(CELL, 'w-[12%] max-[1000px]:w-[15%] max-[740px]:w-[27%]')}>
            Your access
          </th>
        </tr>
      </TableHead>
      <tbody>
        {dashboards.map((dashboard) => (
          <TableRow key={dashboard.id} className="border-[var(--border-soft)]">
            <td className={CELL}>
              <span className="flex min-w-0 items-center gap-2">
                <LayoutGrid size={14} aria-hidden="true" className={cn('shrink-0 text-[var(--declare)]', WIDE)} />
                <Link
                  to={`/t/${encodeURIComponent(tenant)}/dashboards/${encodeURIComponent(dashboard.id)}` as never}
                  title={dashboard.title}
                  className={cn(
                    'min-w-0 truncate rounded-sm font-semibold text-[var(--text)] no-underline hover:text-[var(--declare)] hover:underline',
                    FOCUS,
                    'focus-visible:-outline-offset-2',
                  )}
                >
                  {dashboard.title}
                </Link>
                {dashboard.archived_at && <Badge>Archived</Badge>}
                {dashboard.description && (
                  <span title={dashboard.description} className="min-w-0 flex-1 truncate text-[var(--muted)] max-[1150px]:hidden">
                    · {dashboard.description}
                  </span>
                )}
              </span>
            </td>
            <td className={cn(CELL, 'text-[var(--text)]')}>
              <Family name={familyOf(dashboard)} none="Library" />
            </td>
            <td className={cn(CELL, WIDE, 'font-mono text-[12px] text-[var(--muted)]')}>r{dashboard.revision}</td>
            <td title={fmtTimestamp(dashboard.updated_at, timeZone)} className={cn(CELL, WIDE, 'text-[var(--muted)]')}>
              {fmtAgo(Date.parse(dashboard.updated_at))}
            </td>
            <td className={cn(CELL, 'text-[var(--text)]')}>
              <Access access={dashboard.access} />
            </td>
          </TableRow>
        ))}
      </tbody>
    </table>
  );
}

/** Creates an empty dashboard and opens it. */
function NewDashboard({ onClose }: { readonly onClose: () => void }) {
  const { tenant, principal_id } = useTenantSession();
  const client = useQueryClient();
  const navigate = useNavigate();
  const formId = useId();
  const [name, setName] = useState('');
  const [description, setDescription] = useState('');
  const create = useMutation({
    mutationFn: async () => {
      const created = await postCreateAnalyticsAsset(tenant, {
        title: name.trim(),
        description: description.trim() || null,
        definition: { kind: 'dashboard', spec: { default_range: { last: '6h' }, variables: [], panels: [] } },
      });
      publishSavedAsset(client, tenant, principal_id, created);
      return created;
    },
    retry: false,
  });

  function submit(event: FormEvent) {
    event.preventDefault();
    if (!name.trim() || create.isPending) return;
    create.mutate(undefined, {
      onSuccess: ({ summary }) =>
        void navigate({ to: `/t/${encodeURIComponent(tenant)}/dashboards/${encodeURIComponent(summary.id)}` as never }),
    });
  }

  return (
    <Modal
      open
      onOpenChange={(open) => {
        if (!open && !create.isPending) onClose();
      }}
      title="New dashboard"
      subtitle="Private to you until you share it."
      footer={
        <>
          <Button type="button" disabled={create.isPending} onClick={onClose}>
            Cancel
          </Button>
          <Button type="submit" form={formId} variant="primary" disabled={!name.trim() || create.isPending}>
            {create.isPending ? 'Creating…' : 'Create'}
          </Button>
        </>
      }
    >
      <form id={formId} onSubmit={submit} className="grid gap-3">
        {create.isError && <ProblemNotice problem={shownProblem(create.error)} />}
        <TextInput
          label="Name"
          required
          maxLength={200}
          value={name}
          onChange={(event) => setName(event.currentTarget.value)}
        />
        <Field label="Description (optional)">
          <Textarea maxLength={2000} value={description} onChange={(event) => setDescription(event.currentTarget.value)} />
        </Field>
      </form>
    </Modal>
  );
}
