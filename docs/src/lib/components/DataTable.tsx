type Role = 'name' | 'type';
type Tone = 'warn' | 'ok' | 'danger';
type Column = { header: string; role?: Role };
type Cell = string | { text: string; badge?: Tone; html?: boolean };

const ROLE_CLASS: Record<Role, string> = { name: 'nm', type: 'ty' };

/**
 * The one reusable doc table. A plain Markdown table already gets the shared
 * frame; reach for this only when a table needs semantic column roles (mono
 * identifier, muted type, a status badge) or is generated from data. A column
 * `role` styles that whole column; a cell may be an object for a badge or
 * inline HTML. An `html` cell must be repo-authored or schema-derived text,
 * never user input. Styling is the `table.ref` recipe in docs.css.
 */
export function DataTable({ columns, rows }: { columns: Column[]; rows: Cell[][] }) {
  return (
    <div className="table-scroll">
      <table className="ref">
        <thead>
          <tr>
            {columns.map((col) => (
              <th key={col.header}>{col.header}</th>
            ))}
          </tr>
        </thead>
        <tbody>
          {rows.map((row, r) => (
            <tr key={r}>
              {row.map((cell, c) => {
                const role = columns[c]?.role;
                const className = role && ROLE_CLASS[role];
                if (typeof cell === 'string') return <td key={c} className={className}>{cell}</td>;
                if (cell.badge) return <td key={c} className={className}><span className={`st ${cell.badge}`}>{cell.text}</span></td>;
                if (cell.html) return <td key={c} className={className} dangerouslySetInnerHTML={{ __html: cell.text }} />;
                return <td key={c} className={className}>{cell.text}</td>;
              })}
            </tr>
          ))}
        </tbody>
      </table>
    </div>
  );
}
