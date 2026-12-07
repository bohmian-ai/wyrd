/**
 * One page of a Prompt family's versions, highest SemVer precedence first,
 * each one a choice to compare with; once the reader chose one exact
 * counterpart, the authored differences from it to the shown version as a
 * unified diff: each changed field is a section counting its added and
 * removed lines, removed lines above added ones. A large change starts
 * closed. Nothing is compared, and no other version is read, until the
 * reader chooses. Choosing and paging are host navigations.
 */
import { navigation, type ActionIntent, type ActionProps, type IntentLink } from '../contract.js';
import type { VersionDiffProps } from '../cards.js';
import { diffLines, fmtInstant, fmtYaml, parseInstant } from '../format.js';
import ActionNote from './ActionNote.js';
import Nav from './Nav.js';
import EmptyState from './EmptyState.js';
import Panel from './Panel.js';
import './VersionDiff.css';

const show = (value: unknown) => (value === undefined ? undefined : typeof value === 'string' ? value : fmtYaml(value));
/** Changed lines above which a field starts closed. */
const OPEN_LINES = 12;
const MARK = { same: ' ', gap: ' ', removed: '−', added: '+' } as const;

/** `link` is the URL a routing host gives an intent: each navigation is then a real link. Without one, it is a button. */
export default function VersionDiff({ input, result, actions = {}, onaction, link }: VersionDiffProps & ActionProps & { link?: IntentLink }) {
  if (result.state === 'loading') return <EmptyState state="loading" title={`Loading ${input.cardRef.name} versions`} />;
  if (result.state === 'denied' || result.state === 'error') return <EmptyState state={result.state} problem={result.problem} />;
  if (result.state !== 'populated') return null;

  const state = actions['prompt.compare'] ?? actions['card.versions'];
  const disabled = state?.state === 'pending' || state?.state === 'unavailable';
  const { versions, comparison: compared } = result.data;
  const comparison = compared?.state === 'populated' ? compared.data : undefined;
  const fields = (comparison?.changes ?? []).map((change) => {
    const lines = diffLines(show(change.from), show(change.to));
    const count = (kind: string) => lines.filter((line) => line.kind === kind).length;
    return { field: change.field, lines, added: count('added'), removed: count('removed') };
  });
  const nav = (intent: ActionIntent, text: string, label?: string) => (
    <Nav to={navigation(intent, link, onaction, disabled)} className="open" aria-label={label}>
      {text}
    </Nav>
  );

  return (
    <>
      <Panel title="Versions" note={`highest version first; choose one to compare with v${input.cardRef.version}`}>
        {versions.state === 'populated' ? (
          <>
            <table className="wyrd-version-diff-table">
              <thead>
                <tr>
                  <th>Version</th>
                  <th>Status</th>
                  <th>Registered</th>
                  <th>
                    <span className="muted">Compare</span>
                  </th>
                </tr>
              </thead>
              <tbody>
                {versions.data.items.map((item) => (
                  <tr key={item.card_uid} aria-current={item.version === input.cardRef.version ? 'page' : undefined}>
                    <td>v{item.version}</td>
                    <td>{item.status}</td>
                    <td>{fmtInstant(parseInstant(item.created_at))}</td>
                    <td>
                      {item.version === input.cardRef.version ? (
                        <span className="muted">shown</span>
                      ) : item.version === comparison?.other.version ? (
                        <span className="muted">compared</span>
                      ) : (
                        nav({ name: 'prompt.compare', input: { other_version: item.version, other_uid: item.card_uid } }, 'compare', `compare with v${item.version}`)
                      )}
                    </td>
                  </tr>
                ))}
              </tbody>
            </table>
            {versions.data.items.length < 2 && !input.cursor && !versions.data.next && (
              <EmptyState state="empty" title={`Only version ${input.cardRef.version} is registered.`} detail="Registering a new version lists it here to compare with." />
            )}
            <div className="wyrd-version-diff-pages">
              {input.cursor && nav({ name: 'card.versions', input: {} }, 'Highest versions')}
              {versions.data.next && nav({ name: 'card.versions', input: { cursor: versions.data.next } }, 'More versions')}
            </div>
          </>
        ) : (
          <EmptyState state={versions.state} problem={versions.problem} />
        )}
        <ActionNote state={state} />
      </Panel>
      {compared && (
        <Panel title={`Changes from v${input.otherVersion}`} note={`v${input.otherVersion} → v${input.cardRef.version}`}>
          {compared.state !== 'populated' ? (
            <EmptyState state={compared.state} problem={compared.problem} />
          ) : fields.length === 0 ? (
            <EmptyState state="empty" title={`Versions ${input.otherVersion} and ${input.cardRef.version} are authored identically.`} />
          ) : (
            fields.map((each) => (
              <details key={each.field} className="wyrd-version-diff-change" aria-label={each.field} open={each.added + each.removed <= OPEN_LINES}>
                <summary className="wyrd-version-diff-summary">
                  <span className="wyrd-version-diff-field">{each.field}</span>
                  {each.added > 0 && <span data-count="added">+{each.added}</span>}
                  {each.removed > 0 && <span data-count="removed">−{each.removed}</span>}
                </summary>
                <pre>
                  {each.lines.map((line, index) => (
                    <span key={index} data-line={line.kind}>
                      {MARK[line.kind]} {line.text}
                      {'\n'}
                    </span>
                  ))}
                </pre>
              </details>
            ))
          )}
        </Panel>
      )}
    </>
  );
}
