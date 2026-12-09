/**
 * The files registration recorded for one exact Card version, as stored:
 * relative path, size, SHA-256 digest and content type.
 */
import type { ArtifactTableProps } from '../cards.js';
import { fmtBytes } from '../format.js';
import EmptyState from './EmptyState.js';
import Panel from './Panel.js';

export default function ArtifactTable({ input, result }: ArtifactTableProps) {
  return (
    <Panel title="Files" note="recorded at registration">
      {result.state === 'populated' ? (
        <table>
          <thead>
            <tr>
              <th>Path</th>
              <th>Size</th>
              <th>SHA-256</th>
              <th>Content type</th>
            </tr>
          </thead>
          <tbody>
            {result.data.map((file) => (
              <tr key={file.relative_path}>
                <td>{file.relative_path}</td>
                <td title={`${file.size_bytes} bytes`}>{fmtBytes(file.size_bytes)}</td>
                <td className="muted">{file.sha256}</td>
                <td>{file.content_type ?? '—'}</td>
              </tr>
            ))}
          </tbody>
        </table>
      ) : result.state === 'empty' ? (
        <EmptyState state="empty" title={result.reason} />
      ) : result.state === 'loading' ? (
        <EmptyState state="loading" title={`Loading files of ${input.cardRef.name}@${input.cardRef.version}`} />
      ) : (
        <EmptyState state={result.state} problem={result.problem} />
      )}
    </Panel>
  );
}
