/** The images one Run stored: a page of them at a time, each read only once it scrolls into view. */
import { useEffect, useRef, useState } from 'react';
import { useQuery } from '@tanstack/react-query';
import { Maximize2 } from 'lucide-react';
import { ReadState } from '@spa/components/FacetRail';
import { Button, EmptyState, FOCUS, Modal, cn } from '@spa/components/ui/core';
import type { RunFile } from '@spa/generated/contracts';
import { NOTE, PAD } from '@spa/features/cards/parts';
import { fmtBytes } from '@spa/lib/format';
import { shownProblem } from '@spa/lib/problems';
import { cardFilePreviewQueryOptions, runFilesQueryOptions } from '@spa/lib/queries';
import { useTenantSession } from '@spa/routes/tenant/TenantLayout';
import { RunsLink } from './parts';
import type { RunViewProps } from './RunPage';

/** Images one page lists, so also the most it ever loads. */
const PLOT_PAGE = 24;

const nameOf = (file: RunFile) => file.path.slice(file.path.lastIndexOf('/') + 1);

export function Plots({ run, search, apply }: RunViewProps) {
  const { tenant, principal_id } = useTenantSession();
  const { page } = search;
  const plots = useQuery(
    runFilesQueryOptions(tenant, principal_id, run.run_id, {
      content_type: 'image/',
      limit: PLOT_PAGE,
      ...(page && { cursor: page }),
    }),
  );
  const [enlarged, setEnlarged] = useState<number | null>(null);
  return (
    <ReadState query={plots} loading="Loading plots…">
      {({ items, next_cursor }) => {
        const shown = enlarged === null ? undefined : items[enlarged];
        const move = (by: number) => setEnlarged((at) => (at === null ? at : Math.max(0, Math.min(items.length - 1, at + by))));
        return (
          <>
            {items.length === 0 ? (
              <EmptyState title="No plots" description={`This Run stored no image${run.status === 'running' ? ' yet' : ''}.`} />
            ) : (
              <ul
                aria-label="Plots"
                className={cn(PAD, 'm-0 grid list-none grid-cols-1 gap-5 py-5 min-[600px]:grid-cols-2 min-[1000px]:grid-cols-3')}
              >
                {items.map((file, index) => (
                  <li key={file.path} data-plot={file.path} className="min-w-0">
                    <figure className="m-0 grid gap-2">
                      <RunsLink
                        search={search}
                        change={{ view: 'artifacts', path: file.path, page: undefined }}
                        aria-label={`Open ${nameOf(file)} in Artifacts`}
                        className="block aspect-[4/3] overflow-hidden rounded-md border border-[var(--border)] bg-[var(--surface-2)]"
                      >
                        <Plot file={file} />
                      </RunsLink>
                      <figcaption className="flex items-center gap-2 text-[13px]">
                        <span title={file.path} className="min-w-0 flex-1 truncate font-mono text-[12px]">
                          {nameOf(file)}
                        </span>
                        <span className="shrink-0 text-[12px] text-[var(--muted)]">{fmtBytes(file.size_bytes)}</span>
                        <button
                          type="button"
                          aria-label={`Enlarge ${nameOf(file)}`}
                          onClick={() => setEnlarged(index)}
                          className={cn(
                            'inline-flex h-7 w-7 shrink-0 cursor-pointer items-center justify-center rounded-md border-0 bg-transparent text-[var(--muted)] hover:text-[var(--declare)]',
                            FOCUS,
                          )}
                        >
                          <Maximize2 size={14} aria-hidden="true" />
                        </button>
                      </figcaption>
                    </figure>
                  </li>
                ))}
              </ul>
            )}
            <div className={cn(PAD, 'flex flex-wrap items-center gap-3 border-t border-[var(--border)] py-3')}>
              <span className={NOTE}>{items.length} on this page</span>
              {page && (
                <Button type="button" size="xs" onClick={() => apply({ page: undefined })}>
                  First page
                </Button>
              )}
              {next_cursor && (
                <Button type="button" size="xs" onClick={() => apply({ page: next_cursor })}>
                  Next page
                </Button>
              )}
            </div>
            {shown && (
              <Modal
                open
                onOpenChange={() => setEnlarged(null)}
                title={nameOf(shown)}
                subtitle={shown.path}
                className="w-[min(1100px,calc(100vw-2rem))]"
                footer={
                  <>
                    <span className={cn(NOTE, 'mr-auto')}>
                      {(enlarged ?? 0) + 1} of {items.length} on this page
                    </span>
                    <Button type="button" size="xs" disabled={enlarged === 0} onClick={() => move(-1)}>
                      Previous
                    </Button>
                    <Button type="button" size="xs" disabled={enlarged === items.length - 1} onClick={() => move(1)}>
                      Next
                    </Button>
                    <RunsLink search={search} change={{ view: 'artifacts', path: shown.path, page: undefined }} className="text-[13px]">
                      Open in Artifacts
                    </RunsLink>
                  </>
                }
              >
                <ArrowKeys onMove={move} />
                <div className="h-[60vh]">
                  <Plot key={shown.path} file={shown} />
                </div>
              </Modal>
            )}
          </>
        );
      }}
    </ReadState>
  );
}

/** Left and Right move between plots while the enlarged one is open. */
function ArrowKeys({ onMove }: { readonly onMove: (by: number) => void }) {
  const latest = useRef(onMove);
  useEffect(() => {
    latest.current = onMove;
  });
  useEffect(() => {
    const onKey = ({ key }: KeyboardEvent) => {
      if (key === 'ArrowLeft') latest.current(-1);
      if (key === 'ArrowRight') latest.current(1);
    };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  }, []);
  return null;
}

/** One stored image, read when it first comes near the viewport and reused when enlarged. */
function Plot({ file }: { readonly file: RunFile }) {
  const { tenant, principal_id } = useTenantSession();
  const box = useRef<HTMLSpanElement>(null);
  const [near, setNear] = useState(false);
  const uid = file.artifact.uid;
  const preview = useQuery({
    ...cardFilePreviewQueryOptions(tenant, principal_id, uid ?? '', file.relative_path),
    enabled: near && Boolean(uid),
  });
  useEffect(() => {
    const element = box.current;
    if (!element) return;
    const seen = new IntersectionObserver(([entry]) => entry.isIntersecting && setNear(true), { rootMargin: '200px' });
    seen.observe(element);
    return () => seen.disconnect();
  }, []);
  const media = preview.data?.media;
  return (
    <span ref={box} className="flex h-full w-full items-center justify-center text-center text-[13px] text-[var(--muted)]">
      {media ? (
        <img src={`data:${media.mime_type};base64,${media.data}`} alt={nameOf(file)} className="max-h-full max-w-full object-contain" />
      ) : preview.error ? (
        shownProblem(preview.error).title
      ) : preview.data || !uid ? (
        'No inline picture'
      ) : (
        'Loading…'
      )}
    </span>
  );
}
