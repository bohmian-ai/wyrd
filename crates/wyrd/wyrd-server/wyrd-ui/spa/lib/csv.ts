import { downloadBlob } from './download';

/** Save `rows`, the heading first, as one CSV file with every cell quoted. */
export function downloadCsv(filename: string, rows: readonly (readonly string[])[]) {
  const quote = (value: string) => `"${value.replaceAll('"', '""')}"`;
  const text = rows.map((row) => row.map(quote).join(',')).join('\n');
  downloadBlob(filename, new Blob([text], { type: 'text/csv;charset=utf-8' }));
}
