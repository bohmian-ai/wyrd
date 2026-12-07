/** The variables the server's Prompt compiler derived from an exact Prompt. */
import type { PromptVariablesProps } from '../cards.js';
import EmptyState from './EmptyState.js';
import Panel from './Panel.js';

export default function PromptVariables({ input, result }: PromptVariablesProps) {
  return (
    <Panel title="Variables" note="derived from the messages">
      {result.state === 'populated' ? (
        <table>
          <thead>
            <tr>
              <th>Name</th>
              <th>Kind</th>
            </tr>
          </thead>
          <tbody>
            {result.data.map((variable) => (
              <tr key={`${variable.kind}:${variable.name}`}>
                <td>{variable.name}</td>
                <td className="muted">{variable.kind}</td>
              </tr>
            ))}
          </tbody>
        </table>
      ) : result.state === 'empty' ? (
        <EmptyState state="empty" title={result.reason} />
      ) : result.state === 'loading' ? (
        <EmptyState state="loading" title={`Loading variables of ${input.cardRef.name}`} />
      ) : (
        <EmptyState state={result.state} problem={result.problem} />
      )}
    </Panel>
  );
}
