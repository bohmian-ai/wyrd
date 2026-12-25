/**
 * Manage storage: the stored objects this member may see, and the deletion of
 * a standalone File.
 *
 * The server decides what is listed and what may be deleted; a Card's objects
 * go only with their Card. A deletion the server confirmed lowers capacity
 * only at a later measurement, so capacity is never subtracted here, and one
 * that was interrupted reads as unknown until deleting again settles it.
 */
import { useState } from 'react';
import { useInfiniteQuery, useMutation, useQueryClient } from '@tanstack/react-query';
import { CardLink } from '@spa/components/CardLink';
import { NextPageButton, PagedRead } from '@spa/components/library';
import { Refused } from '@spa/components/settings/controls';
import { Button, Modal, Notice, Table, TableCell, TableHead, TableHeaderCell, TableRow, cn } from '@spa/components/ui/core';
import type { StoredObject } from '@spa/generated/contracts';
import { fmtBytes, fmtCardRef, fmtInstant, fmtNumber } from '@spa/lib/format';
import { deleteStoredFile } from '@spa/lib/http';
import { shownProblem, SpaHttpError } from '@spa/lib/problems';
import { queryKeys, storedObjectsQueryOptions } from '@spa/lib/queries';
import { useTenantSession } from './TenantLayout';

const KINDS: Record<StoredObject['kind'], string> = {
  file: 'File',
  card_file: 'Card file',
  card_definition: 'Card definition',
};
const NOTE = 'm-0 text-[13px] text-[var(--muted)]';
const WIDE = 'hidden sm:table-cell';

type StoredFile = Extract<StoredObject, { kind: 'file' }>;

const ownerOf = (object: StoredObject) => (object.kind !== 'file' && object.owner ? fmtCardRef({ ...object.owner, uid: null }) : null);
function nameOf(object: StoredObject): string {
  switch (object.kind) {
    case 'file':
      return `sha256:${object.sha256.slice(0, 12)}…`;
    case 'card_file':
      return object.path;
    case 'card_definition':
      return ownerOf(object) ?? KINDS.card_definition;
  }
}

/** The object's identity across refreshes, so focus stays with its own row; one no Card names has no control to keep. */
function keyOf(object: StoredObject, row: number): string {
  if (object.kind === 'file') return object.upload_id;
  return [object.kind, object.owner?.uid ?? row, object.recorded_at, object.kind === 'card_file' ? object.path : ''].join(' ');
}

/** Whether the server answered `cause` with a refusal; any other failure leaves the deletion's outcome unknown. */
const isRefusal = (cause: unknown): cause is SpaHttpError => cause instanceof SpaHttpError && cause.status >= 400 && cause.status < 500;

export function ManageStorage({ measuredAt }: { readonly measuredAt: string | undefined }) {
  const { tenant, principal_id: viewer } = useTenantSession();
  const client = useQueryClient();
  const [open, setOpen] = useState(false);
  const [target, setTarget] = useState<StoredFile | null>(null);
  const [outcomes, setOutcomes] = useState<ReadonlyMap<string, 'deleted' | 'unknown'>>(new Map());

  const query = useInfiniteQuery({ ...storedObjectsQueryOptions(tenant, viewer), enabled: open });
  const pages = query.data?.pages ?? [];
  const settle = (id: string, outcome: 'deleted' | 'unknown') => setOutcomes((known) => new Map(known).set(id, outcome));
  const remove = useMutation({
    mutationFn: (id: string) => deleteStoredFile(tenant, id),
    onSuccess: (_, id) => settle(id, 'deleted'),
    onError: (cause, id) => {
      if (!isRefusal(cause)) settle(id, 'unknown');
      // Nothing is left to delete: an earlier attempt or another member removed it.
      else if (cause.status === 404) settle(id, 'deleted');
      // The File is bound to a Card now, so its row is out of date.
      else if (cause.status === 409) void query.refetch();
    },
    onSettled: () => setTarget(null),
  });

  // A deleted File still listed is not recorded yet; the server says until when a measurement may miss a recorded one.
  const listed = pages.flatMap(({ items }) => items);
  const pendingUntil = Math.max(0, ...pages.map(({ capacity_pending_until: at }) => (at ? Date.parse(at) : 0)));
  const pending =
    listed.some((object) => object.kind === 'file' && outcomes.get(object.upload_id) === 'deleted') ||
    (pendingUntil > 0 && (measuredAt === undefined || pendingUntil >= Date.parse(measuredAt)));
  const refused = isRefusal(remove.error) && remove.error.status !== 404;

  function refresh() {
    void query.refetch();
    void client.invalidateQueries({ queryKey: queryKeys.usagePrefix(tenant, viewer) });
  }

  return (
    <>
      {pending && (
        <p role="status" className="m-0 text-[13px] font-medium text-[var(--text)]">
          Deleted · capacity refresh pending
        </p>
      )}
      <Button type="button" size="xs" className="justify-self-start" onClick={() => setOpen(true)}>
        Manage storage
      </Button>
      <Modal
        open={open}
        onOpenChange={(next) => {
          setOpen(next);
          setTarget(null);
          remove.reset();
        }}
        title={target ? 'Delete this File?' : 'Manage storage'}
        subtitle={target ? undefined : 'Stored objects you may see, newest first. Deleting a File frees its bytes at the next hourly measurement.'}
        className={target ? undefined : 'w-[820px]'}
        footer={
          target && (
            <>
              <Button type="button" autoFocus disabled={remove.isPending} onClick={() => setTarget(null)}>
                Cancel
              </Button>
              <Button type="button" variant="danger" disabled={remove.isPending} onClick={() => remove.mutate(target.upload_id)}>
                {remove.isPending ? 'Deleting…' : 'Delete File'}
              </Button>
            </>
          )
        }
      >
        {target ? (
          <div className="grid gap-3">
            <p className="m-0 text-[14px] [overflow-wrap:anywhere]">
              <strong>{nameOf(target)}</strong> · {fmtBytes(target.size_bytes)} · stored {fmtInstant(Date.parse(target.recorded_at))}
            </p>
            <p className={cn(NOTE, '[overflow-wrap:anywhere]')}>Upload {target.upload_id}</p>
            <p className="m-0 text-[14px]">
              This cannot be undone. Verifications that still need this File can no longer read it. Accepted usage and past charges do not change.
            </p>
          </div>
        ) : (
          <div className="grid grid-cols-1 gap-3">
            {refused && <Refused problem={shownProblem(remove.error)} />}
            {pending && (
              <Notice tone="info" title="Deleted · capacity refresh pending" detail="Storage now still counts deleted objects until it is measured again.">
                <Button type="button" size="xs" disabled={query.isFetching} onClick={refresh}>
                  {query.isFetching ? 'Checking…' : 'Check again'}
                </Button>
              </Notice>
            )}
            <PagedRead query={query} loading="Loading stored objects…">
              {(read) => (
                <>
                  {!read[0].files_included && <p className={NOTE}>Files are listed only for a role that names storage:delete.</p>}
                  {listed.length > 0 && (
                    <Table aria-label="Stored objects" className="text-[13px]">
                      <TableHead>
                        <tr>
                          <TableHeaderCell>Object</TableHeaderCell>
                          <TableHeaderCell className={WIDE}>Owner</TableHeaderCell>
                          <TableHeaderCell className={WIDE}>Stored</TableHeaderCell>
                          <TableHeaderCell className="text-right">Size</TableHeaderCell>
                          <TableHeaderCell>Action</TableHeaderCell>
                        </tr>
                      </TableHead>
                      <tbody>
                        {listed.map((object, row) => (
                          <TableRow key={keyOf(object, row)}>
                            <TableCell className="text-[13px] [overflow-wrap:anywhere]">
                              {nameOf(object)}
                              <span className="block text-[var(--muted)]">
                                {KINDS[object.kind]}
                                {object.content_type && ` · ${object.content_type}`}
                              </span>
                              {object.kind === 'card_file' && <span className="block text-[var(--muted)] sm:hidden">{ownerOf(object)}</span>}
                            </TableCell>
                            <TableCell className={cn('text-[13px] [overflow-wrap:anywhere]', WIDE)}>
                              {ownerOf(object) ?? '—'}
                            </TableCell>
                            <TableCell className={cn('text-[13px]', WIDE)}>{fmtInstant(Date.parse(object.recorded_at))}</TableCell>
                            <TableCell className="text-right text-[13px] whitespace-nowrap tabular-nums" title={`${fmtNumber(object.size_bytes)} bytes`}>
                              {fmtBytes(object.size_bytes)}
                            </TableCell>
                            <TableCell className="text-[13px]">
                              {object.kind === 'file' ? (
                                <DeleteFile file={object} outcome={outcomes.get(object.upload_id)} onDelete={() => setTarget(object)} />
                              ) : (
                                <span className="grid justify-items-start gap-1">
                                  {object.owner && <CardLink card={object.owner}>Open Card</CardLink>}
                                  <span className="text-[var(--muted)]">Deleted with its Card</span>
                                </span>
                              )}
                            </TableCell>
                          </TableRow>
                        ))}
                      </tbody>
                    </Table>
                  )}
                  <p className={NOTE}>
                    {query.hasNextPage
                      ? `${listed.length ? 'Shows' : 'Nothing found among'} objects stored since ${fmtInstant(Date.parse(read[read.length - 1].searched_from))}.`
                      : listed.length
                        ? 'Every stored object you may see is shown.'
                        : 'No stored objects you may see.'}
                  </p>
                  <div>
                    <NextPageButton query={query}>Older objects</NextPageButton>
                  </div>
                </>
              )}
            </PagedRead>
          </div>
        )}
      </Modal>
    </>
  );
}

/** Deletes one File, or says what became of its deletion. */
function DeleteFile({ file, outcome, onDelete }: { readonly file: StoredFile; readonly outcome?: 'deleted' | 'unknown'; readonly onDelete: () => void }) {
  if (outcome === 'deleted') return <span>Deleted</span>;
  return (
    <span className="grid justify-items-start gap-1">
      {outcome === 'unknown' && <span role="alert">Outcome unknown. Deleting again is safe.</span>}
      <Button type="button" size="xs" variant="danger" aria-label={`Delete ${nameOf(file)}, ${fmtBytes(file.size_bytes)}`} onClick={onDelete}>
        {outcome === 'unknown' ? 'Delete again' : 'Delete'}
      </Button>
    </span>
  );
}
