/** Save `rows`, the heading first, as one CSV file with every cell quoted. */
export function downloadCsv(filename: string, rows: readonly (readonly string[])[]) {
  const quote = (value: string) => `"${value.replaceAll('"', '""')}"`;
  const text = rows.map((row) => row.map(quote).join(',')).join('\n');
  const url = URL.createObjectURL(new Blob([text], { type: 'text/csv;charset=utf-8' }));
  const anchor = document.createElement('a');
  anchor.href = url;
  anchor.download = filename;
  anchor.click();
  URL.revokeObjectURL(url);
}
