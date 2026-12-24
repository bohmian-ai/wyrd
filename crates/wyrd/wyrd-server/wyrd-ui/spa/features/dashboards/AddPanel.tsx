/** Choose what a new panel draws: a saved chart at its current revision, or an inline chart to edit. */
import { useState } from 'react';
import { useInfiniteQuery } from '@tanstack/react-query';
import { ChartColumn, ChartLine } from 'lucide-react';
import { PagedRead, SearchInput } from '@spa/components/library';
import { Button, MENU_ROW, Modal } from '@spa/components/ui/core';
import type { PanelChart } from '@spa/generated/contracts';
import { analyticsLibraryQueryOptions } from '@spa/lib/queries';
import { useTenantSession } from '@spa/routes/tenant/TenantLayout';
import { STARTER_CHART } from './panels';

export function AddPanel({
  onAdd,
  onClose,
}: {
  readonly onAdd: (title: string, chart: PanelChart) => void;
  readonly onClose: () => void;
}) {
  const { tenant, principal_id } = useTenantSession();
  const [search, setSearch] = useState('');
  const charts = useInfiniteQuery(analyticsLibraryQueryOptions(tenant, principal_id, { kind: 'chart' }));
  const needle = search.trim().toLowerCase();
  return (
    <Modal
      open
      onOpenChange={(open) => {
        if (!open) onClose();
      }}
      title="Add panel"
      subtitle="Nothing is saved until you save the dashboard."
    >
      <div className="grid grid-cols-[minmax(0,1fr)] gap-4">
        <Button
          type="button"
          onClick={() => onAdd('Spans over time', { inline: STARTER_CHART })}
          className="h-auto justify-start px-3 py-2.5 text-left whitespace-normal"
        >
          <ChartLine size={16} aria-hidden="true" className="shrink-0 text-[var(--declare)]" />
          <span>
            <span className="block text-[13px] font-semibold">New inline chart</span>
            <span className="block text-[12px] font-normal text-[var(--muted)]">Starts with spans over time; edit its SQL here.</span>
          </span>
        </Button>
        <section aria-label="Saved charts" className="grid grid-cols-[minmax(0,1fr)] gap-2">
          <h3 className="m-0 text-[13px] font-semibold text-[var(--text)]">Pin a saved chart</h3>
          <SearchInput label="Search charts" value={search} onChange={setSearch} />
          <div className="max-h-[300px] overflow-y-auto rounded-md border border-[var(--border)] p-1">
            <PagedRead query={charts} loading="Loading saved charts…" more="Older">
              {(pages) => {
                const loaded = pages.flatMap(({ assets }) => assets);
                const shown = loaded.filter(({ title }) => title.toLowerCase().includes(needle));
                if (shown.length === 0) {
                  return (
                    <p className="m-0 px-2 py-2 text-[13px] text-[var(--muted)]">
                      {needle === '' ? 'No saved charts.' : charts.hasNextPage ? `No match in the ${loaded.length} loaded so far.` : 'No matches.'}
                    </p>
                  );
                }
                return shown.map(({ id, title, revision }) => (
                  <button key={id} type="button" title={title} onClick={() => onAdd(title, { saved: { id, revision } })} className={MENU_ROW}>
                    <ChartColumn size={14} aria-hidden="true" className="shrink-0 text-[var(--muted)]" />
                    <span className="min-w-0 flex-1 truncate">{title}</span>
                    <span className="shrink-0 font-mono text-[12px] text-[var(--muted)]">r{revision}</span>
                  </button>
                ));
              }}
            </PagedRead>
          </div>
        </section>
      </div>
    </Modal>
  );
}
