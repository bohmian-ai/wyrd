/**
 * An exact Card's server-derived relationships: the Cards it references, then
 * one page of the Cards that reference it, each an exact version the host can
 * open, and the next page.
 */
import { Fragment } from 'react';
import { navigation, type ActionProps, type IntentLink } from '../contract.js';
import type { CardRelationship, RelationshipListProps } from '../cards.js';
import { fmtCardRef } from '../format.js';
import ActionNote from './ActionNote.js';
import Nav from './Nav.js';
import EmptyState from './EmptyState.js';
import Panel from './Panel.js';
import './RelationshipList.css';

interface Props {
  /**
   * The host's name for one edge, such as "component of"; undefined keeps
   * the alias or the direction. Only words: the edge itself is the server's.
   */
  label?: (direction: 'references' | 'used by', relationship: CardRelationship) => string | undefined;
  /** The URL a routing host gives an intent: each navigation is then a real link. Without one, it is a button. */
  link?: IntentLink;
}

export default function RelationshipList({ input, result, actions = {}, onaction, label, link }: RelationshipListProps & ActionProps & Props) {
  const state = actions['card.open'];
  const more = actions['related.more'];
  const disabled = state?.state === 'pending' || state?.state === 'unavailable';

  function body() {
    if (result.state === 'empty') return <EmptyState state="empty" title={result.reason} />;
    if (result.state === 'loading') return <EmptyState state="loading" title={`Loading relationships of ${input.cardRef.name}`} />;
    if (result.state !== 'populated') return <EmptyState state={result.state} problem={result.problem} />;
    const groups = [
      ['references', result.data.outbound],
      ['used by', result.data.inbound]
    ] as const;
    const next = result.data.next;
    return (
      <>
        <ul className="wyrd-relationship-list flush">
          {groups.map(([edge, refs]) => (
            <Fragment key={edge}>
              {refs.map((relationship) => {
                const named = label?.(edge, relationship) ?? relationship.alias ?? edge;
                return (
                  <li key={fmtCardRef(relationship.ref)} className="wyrd-relationship-list-item">
                    <Nav
                      to={navigation({ name: 'card.open', input: { card_ref: relationship.ref } }, link, onaction, disabled)}
                      className="wyrd-relationship-list-row"
                      aria-label={`${named} ${fmtCardRef(relationship.ref)}`}
                    >
                      <span className="wyrd-relationship-list-edge">{named}</span>
                      <span className="wyrd-relationship-list-kind">{relationship.ref.kind}</span>
                      <span className="wyrd-relationship-list-ref">
                        {relationship.ref.name}@{relationship.ref.version}
                      </span>
                    </Nav>
                  </li>
                );
              })}
            </Fragment>
          ))}
        </ul>
        <ActionNote state={state} />
        {next && (
          <>
            <ActionNote state={more} />
            <Nav to={navigation({ name: 'related.more', input: { cursor: next } }, link, onaction, more?.state === 'pending')} className="open wyrd-relationship-list-next">
              Next page
            </Nav>
          </>
        )}
      </>
    );
  }

  return (
    <Panel title="Relationships" note="server-derived">
      {body()}
    </Panel>
  );
}
