/**
 * The list both platform directories share: search, status filter, one bounded
 * page and an inspector drawn from the row already loaded. Everything a return
 * must restore (filters, cursor and selection) lives in the URL, and a filter
 * change starts again from the first page with nothing selected.
 */
import { useEffect, useState, type FormEvent, type ReactNode } from 'react';
import { Link, useNavigate, useSearch } from '@tanstack/react-router';
import { ChevronRight, CircleCheck, CircleX, Clock, Pause, Search, X, type LucideIcon } from 'lucide-react';
import {
  Button,
  EmptyState,
  FOCUS,
  Input,
  LINK,
  Modal,
  ProblemNotice,
  SelectMenu,
  Table,
  TableCell,
  TableHead,
  TableHeaderCell,
  TableRow,
  cn,
} from '@spa/components/ui/core';
import { shownProblem, type ShownProblem } from '@spa/lib/problems';
import { useSend, type Change } from './confirm';
import { parseDirectorySearch, type DirectorySearch } from './directory-search';
import { ReadProblem, type Read } from './PlatformShell';

/** The directory URL and how to change part of it in place. */
export function useDirectorySearch(): [DirectorySearch, (patch: DirectorySearch, replace?: boolean) => void] {
  const search = parseDirectorySearch(useSearch({ strict: false }));
  const navigate = useNavigate();
  return [
    search,
    (patch, replace = false) => void navigate({ to: '.', search: { ...search, ...patch } as never, replace, resetScroll: false }),
  ];
}

export type DirectoryRow = {
  readonly id: string;
  readonly name: string;
  readonly emblem: ReactNode;
  /** A short remark after the name, such as "You". */
  readonly mark?: string;
  /** A second line under the name. */
  readonly note?: string;
  readonly secondary: ReactNode;
  readonly status: string;
};

const STATUS: Readonly<Record<string, { Icon: LucideIcon; ink: string; label: string }>> = {
  active: { Icon: CircleCheck, ink: 'text-[var(--ok-text)]', label: 'Active' },
  suspended: { Icon: Pause, ink: 'text-[var(--muted)]', label: 'Suspended' },
  provisioning: { Icon: Clock, ink: 'text-[var(--declare)]', label: 'Provisioning' },
  failed: { Icon: CircleX, ink: 'text-[var(--danger-text)]', label: 'Failed' },
};

/** A lifecycle state as a glyph and a word. */
export function Lifecycle({ status }: { status: string }) {
  const { Icon, ink, label } = STATUS[status] ?? { Icon: Clock, ink: 'text-[var(--muted)]', label: status };
  return (
    <span className={cn('inline-flex items-center gap-1.5 text-[13px] font-medium whitespace-nowrap', ink)}>
      <Icon size={14} aria-hidden="true" />
      {label}
    </span>
  );
}

/** The square or round tile before a name. */
export function Emblem({ round, children }: { round?: boolean; children: ReactNode }) {
  return (
    <span
      aria-hidden="true"
      className={cn(
        'flex h-[29px] w-[29px] shrink-0 items-center justify-center border border-[var(--border)] bg-[var(--declare-soft)] text-[12px] font-semibold text-[var(--declare)]',
        round ? 'rounded-full' : 'rounded-md',
      )}
    >
      {children}
    </span>
  );
}

/** Milliseconds of quiet before typed search text is sent. */
const SEARCH_PAUSE_MS = 250;

export function Directory({
  noun,
  headings,
  statuses,
  rows,
  next,
  read,
  inspector,
}: {
  /** The plural the page is about, lowercase. */
  noun: string;
  headings: readonly [string, string];
  statuses: readonly string[];
  rows: readonly DirectoryRow[] | undefined;
  /** The cursor of the following page. */
  next: string | null | undefined;
  /** The page's own read. */
  read: Read;
  /** What to show about the selected row. */
  inspector: (row: DirectoryRow) => ReactNode;
}) {
  const [search, setSearch] = useDirectorySearch();
  const [term, setTerm] = useState(search.q ?? '');
  const selected = rows?.find((row) => row.id === search.selected);

  // A return to an earlier URL shows that URL's text, not what was typed since.
  const [shown, setShown] = useState(search.q);
  if (search.q !== shown) {
    setShown(search.q);
    if ((search.q ?? '') !== term.trim()) setTerm(search.q ?? '');
  }

  useEffect(() => {
    const q = term.trim() || undefined;
    if (q === search.q) return;
    const pause = setTimeout(() => setSearch({ q, after: undefined, selected: undefined }, true), SEARCH_PAUSE_MS);
    return () => clearTimeout(pause);
  }, [term, search.q]);

  const filtered = Boolean(search.q || search.status);
  return (
    <>
      <div className="mb-3.5 flex flex-wrap gap-2.5">
        <label className="relative flex min-w-0 flex-1 basis-[180px] items-center sm:max-w-[315px]">
          <Search size={15} aria-hidden="true" className="pointer-events-none absolute left-3 text-[var(--muted)]" />
          <Input
            type="search"
            maxLength={128}
            aria-label={`Search ${noun}`}
            placeholder={`Search ${noun}…`}
            className="pl-9"
            value={term}
            onChange={(event) => setTerm(event.currentTarget.value)}
          />
        </label>
        <SelectMenu
          ariaLabel="Status"
          value={search.status ?? ''}
          options={[{ value: '', label: 'All statuses' }, ...statuses.map((status) => ({ value: status, label: STATUS[status]?.label ?? status }))]}
          onChange={(status) => setSearch({ status: status || undefined, after: undefined, selected: undefined })}
        />
      </div>
      <ReadProblem read={read} />
      {!rows && read.isFetching && (
        <p role="status" className="m-0 text-[14px] text-[var(--muted)]">
          Loading {noun}…
        </p>
      )}
      {rows && (
        <div className={cn('grid items-start gap-[18px]', selected && 'lg:grid-cols-[minmax(0,1fr)_324px]')}>
          <section
            aria-label={noun}
            aria-busy={read.isFetching || undefined}
            className={cn('overflow-hidden rounded-[10px] border border-[var(--border)]', selected && 'hidden lg:block')}
          >
            {rows.length === 0 ? (
              <EmptyState title={filtered ? 'No matching entries' : `No ${noun} yet`} description={filtered ? 'Change the search or status.' : undefined} />
            ) : (
              <Table>
                <TableHead className="static">
                  <tr>
                    <TableHeaderCell className="pl-4">{headings[0]}</TableHeaderCell>
                    <TableHeaderCell className="hidden md:table-cell">{headings[1]}</TableHeaderCell>
                    <TableHeaderCell>Status</TableHeaderCell>
                    <TableHeaderCell className="w-10">
                      <span className="sr-only">Details</span>
                    </TableHeaderCell>
                  </tr>
                </TableHead>
                <tbody>
                  {rows.map((row) => {
                    const chosen = row.id === selected?.id;
                    return (
                      <TableRow
                        key={row.id}
                        selected={chosen}
                        onClick={() => setSearch({ selected: chosen ? undefined : row.id })}
                        className={cn('cursor-pointer last:border-b-0', chosen && '[&>:first-child]:shadow-[inset_3px_0_0_var(--declare)]')}
                      >
                        <TableCell className="h-[53px] pl-4">
                          <span className="flex min-w-0 items-center gap-2.5">
                            {row.emblem}
                            <span className="min-w-0">
                              <b className="font-semibold [overflow-wrap:anywhere]">{row.name}</b>
                              {row.mark && <span className="ml-1.5 text-[12px] text-[var(--muted)]">{row.mark}</span>}
                              {row.note && <span className="block text-[12px] text-[var(--muted)]">{row.note}</span>}
                            </span>
                          </span>
                        </TableCell>
                        <TableCell className="hidden text-[13px] text-[var(--muted)] md:table-cell">{row.secondary}</TableCell>
                        <TableCell>
                          <Lifecycle status={row.status} />
                        </TableCell>
                        <TableCell>
                          <button
                            type="button"
                            aria-label={`Inspect ${row.name}`}
                            aria-expanded={chosen}
                            className={cn('flex h-7 w-7 cursor-pointer items-center justify-center rounded-md border-0 bg-transparent text-[var(--text)]', FOCUS)}
                          >
                            <ChevronRight size={15} aria-hidden="true" />
                          </button>
                        </TableCell>
                      </TableRow>
                    );
                  })}
                </tbody>
              </Table>
            )}
            <footer className="flex min-h-[42px] items-center gap-4 border-t border-[var(--border)] px-4 py-2 text-[13px] text-[var(--muted)]">
              <span className="flex-1">{rows.length} shown</span>
              {search.after && (
                <Link to="." search={{ ...search, after: undefined, selected: undefined } as never} className={cn(LINK, 'text-[13px]')}>
                  Newest
                </Link>
              )}
              {next && (
                <Link to="." search={{ ...search, after: next, selected: undefined } as never} className={cn(LINK, 'text-[13px]')}>
                  Older
                </Link>
              )}
              <span>Newest first</span>
            </footer>
          </section>
          {selected && (
            <aside aria-label={`${selected.name} details`} className="overflow-hidden rounded-[10px] border border-[var(--border)]">
              <header className="flex min-h-[65px] items-center gap-2.5 border-b border-[var(--border)] px-[18px] py-3">
                {selected.emblem}
                <h2 className="m-0 min-w-0 flex-1 text-[16px] font-semibold tracking-[-0.02em] [overflow-wrap:anywhere]">{selected.name}</h2>
                <Button
                  type="button"
                  variant="ghost"
                  size="xs"
                  className="w-7 px-0"
                  aria-label="Close details"
                  onClick={() => setSearch({ selected: undefined })}
                >
                  <X size={16} aria-hidden="true" />
                </Button>
              </header>
              {inspector(selected)}
            </aside>
          )}
        </div>
      )}
    </>
  );
}

/** The inspector's label and value pairs. */
export function Facts({ facts }: { facts: readonly (readonly [string, ReactNode])[] }) {
  return (
    <dl className="m-0 grid gap-3 border-b border-[var(--border)] px-[18px] py-4 text-[13px]">
      {facts.map(([label, value]) => (
        <div key={label} className="flex items-center justify-between gap-4">
          <dt className="text-[var(--muted)]">{label}</dt>
          <dd className="m-0 min-w-0 text-right [overflow-wrap:anywhere]">{value}</dd>
        </div>
      ))}
    </dl>
  );
}

/** What the administrator may do about the inspected row. */
export function Access({ title, text, children }: { title: string; text: string; children?: ReactNode }) {
  return (
    <div className="px-[18px] py-[18px]">
      <h3 className="m-0 text-[14px] font-semibold">{title}</h3>
      <p className="m-0 mt-2 text-[13px] leading-[20px] text-[var(--muted)]">{text}</p>
      {children && <div className="mt-3.5 flex flex-wrap gap-2 empty:hidden">{children}</div>}
    </div>
  );
}

/** An action to agree to before it is sent. */
export type Decision = Change & {
  readonly action: string;
  readonly danger?: boolean;
  readonly run: () => Promise<unknown>;
  /** What a conflict means here, in place of the server's general wording. */
  readonly conflict?: ShownProblem;
};

/** Ask, send, and stay open with the reason when the server refuses. */
export function DecisionDialog({ decision, onClose, onDone }: { decision: Decision; onClose: () => void; onDone: () => void }) {
  const send = useSend();
  const [busy, setBusy] = useState(false);
  const [problem, setProblem] = useState<ShownProblem | null>(null);

  async function agree(event: FormEvent) {
    event.preventDefault();
    setBusy(true);
    setProblem(null);
    try {
      if (await send(decision, decision.run)) onDone();
    } catch (cause) {
      const refused = shownProblem(cause);
      setProblem(refused.status === 409 && decision.conflict ? decision.conflict : refused);
    } finally {
      setBusy(false);
    }
  }

  return (
    <Modal open onOpenChange={(open) => !open && !busy && onClose()} title={decision.title}>
      <form onSubmit={agree} className="grid gap-4">
        <p className="m-0 text-[14px]">{decision.effect}</p>
        {problem && <ProblemNotice problem={problem} />}
        <div className="flex justify-end gap-2">
          <Button type="button" onClick={onClose} disabled={busy}>
            Cancel
          </Button>
          <Button type="submit" variant={decision.danger ? 'danger' : 'primary'} disabled={busy}>
            {busy ? 'Saving…' : decision.action}
          </Button>
        </div>
      </form>
    </Modal>
  );
}
