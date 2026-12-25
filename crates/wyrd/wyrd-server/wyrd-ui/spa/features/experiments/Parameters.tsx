/** Every parameter one Run recorded, exactly as recorded. */
import { useState } from 'react';
import { CELL, SearchInput } from '@spa/components/library';
import { EmptyState, FOCUS, TableHead, TableRow, cn } from '@spa/components/ui/core';
import type { RunSummary } from '@spa/generated/contracts';
import { NOTE, PAD } from '@spa/features/cards/parts';
import { exactJson, parameterText, parameterType } from '@spa/lib/experiment';

export function Parameters({ run }: { readonly run: RunSummary }) {
  const [find, setFind] = useState('');
  const recorded = Object.entries(run.parameters).sort(([a], [b]) => (a < b ? -1 : 1));
  if (recorded.length === 0) return <EmptyState title="No parameters" description="This Run recorded no parameter." />;
  const wanted = find.trim().toLowerCase();
  const shown = recorded.filter(([name, value]) => `${name}\n${parameterText(value)}`.toLowerCase().includes(wanted));
  return (
    <>
      <div className={cn(PAD, 'flex flex-wrap items-center gap-3 border-b border-[var(--border)] py-2.5')}>
        <SearchInput label="Filter keys or values" value={find} onChange={setFind} className="max-w-[360px] min-w-[200px] flex-1" />
        <span className={NOTE}>
          {shown.length} of {recorded.length}
        </span>
        <span className={cn(NOTE, 'ml-auto')}>Read-only · Parameters are fixed when first recorded.</span>
      </div>
      {shown.length === 0 ? (
        <EmptyState title="No matching parameters" />
      ) : (
        <table aria-label="Parameters" className="w-full table-fixed border-collapse text-left">
          <TableHead>
            <tr>
              <th scope="col" className={cn(CELL, 'h-9 w-[34%]')}>Key</th>
              <th scope="col" className={cn(CELL, 'w-[90px]')}>Type</th>
              <th scope="col" className={CELL}>Value</th>
            </tr>
          </TableHead>
          <tbody>
            {shown.map(([name, value]) => {
              const text = parameterText(value);
              const nested = value.type === 'json' && typeof value.value === 'object' && value.value !== null;
              return (
                <TableRow key={name} className="border-[var(--border-soft)]">
                  <th scope="row" className={cn(CELL, 'py-2 align-top font-mono text-[12px] font-normal whitespace-normal [overflow-wrap:anywhere]')}>
                    {name}
                  </th>
                  <td className={cn(CELL, 'py-2 align-top text-[var(--muted)]')}>{parameterType(value)}</td>
                  <td className={cn(CELL, 'py-2 align-top font-mono text-[12px] whitespace-normal [overflow-wrap:anywhere]')}>
                    {nested ? (
                      // A match inside a nested value is shown, not hidden behind its summary.
                      <details key={String(wanted !== '')} open={wanted !== '' && text.toLowerCase().includes(wanted)}>
                        <summary className={cn('cursor-pointer truncate rounded-sm', FOCUS)}>{text}</summary>
                        <pre className="m-0 mt-2 overflow-x-auto rounded-md bg-[var(--code-bg)] p-3">{exactJson(value.value, '\n')}</pre>
                      </details>
                    ) : (
                      text
                    )}
                  </td>
                </TableRow>
              );
            })}
          </tbody>
        </table>
      )}
    </>
  );
}
