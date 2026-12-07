/**
 * One page of the exact Agents whose spec references an exact Prompt, and the
 * next page. Each Agent is a real link where the host routes it.
 */
import { navigation, type ActionProps, type ActionState, type IntentLink } from '../contract.js';
import type { UsedByProps } from '../cards.js';
import { fmtCardRef } from '../format.js';
import ActionNote from './ActionNote.js';
import Nav from './Nav.js';
import EmptyState from './EmptyState.js';
import Panel from './Panel.js';
import './UsedBy.css';

const busy = (each: ActionState | undefined) => each?.state === 'pending' || each?.state === 'unavailable';

/** `link` is the URL a routing host gives an intent: each navigation is then a real link. Without one, it is a button. */
export default function UsedBy({ input, result, actions = {}, onaction, link }: UsedByProps & ActionProps & { link?: IntentLink }) {
  const state = actions['card.open'];
  const more = actions['related.more'];

  return (
    <Panel title="Used by" note="Agents whose spec.prompt references this Card">
      {result.state === 'populated' ? (
        <>
          <table>
            <thead>
              <tr>
                <th>Agent</th>
              </tr>
            </thead>
            <tbody>
              {result.data.users.map((user) => (
                <tr key={fmtCardRef(user)}>
                  <td>
                    <Nav to={navigation({ name: 'card.open', input: { card_ref: user } }, link, onaction, busy(state))} className="open" title={fmtCardRef(user)}>
                      {`${user.name}@${user.version}`}
                    </Nav>
                  </td>
                </tr>
              ))}
            </tbody>
          </table>
          <ActionNote state={state} />
          {result.data.next && (
            <>
              <ActionNote state={more} />
              <Nav to={navigation({ name: 'related.more', input: { cursor: result.data.next } }, link, onaction, more?.state === 'pending')} className="open wyrd-used-by-next">
                Next page
              </Nav>
            </>
          )}
        </>
      ) : result.state === 'empty' ? (
        <EmptyState state="empty" title={result.reason} />
      ) : result.state === 'loading' ? (
        <EmptyState state="loading" title={`Loading Agents using ${input.cardRef.name}`} />
      ) : (
        <EmptyState state={result.state} problem={result.problem} />
      )}
    </Panel>
  );
}
