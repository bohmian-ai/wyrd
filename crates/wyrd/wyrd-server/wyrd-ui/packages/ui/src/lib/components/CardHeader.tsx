/**
 * One exact Card version: name, kind, lifecycle status, copyable identity,
 * host tabs and Open in Observe. The version chooser reads nothing until the
 * reader opens it; then it shows one page of the family's versions, highest
 * SemVer precedence first, with its own state, so a failed page never hides
 * the Card itself. The shown version stays shown whatever page is open.
 */
import { useState, type ReactNode } from 'react';
import { navigation, type ActionIntent, type ActionProps, type ActionState, type CardRef, type IntentLink } from '../contract.js';
import type { CardHeaderProps } from '../loaders.js';
import { fmtAgo, fmtCardRef, fmtInstant, fmtShortId, parseInstant } from '../format.js';
import ActionButton from './ActionButton.js';
import ActionNote from './ActionNote.js';
import EmptyState from './EmptyState.js';
import Nav from './Nav.js';
import StatusPill, { CARD_TONES } from './StatusPill.js';
import './CardHeader.css';

const unavailable = { state: 'unavailable', reason: 'This host offers no navigation' } as const;
/** A pending or unavailable action takes no further input, so an intent is never sent twice. */
const blocked = (state: ActionState | undefined) => state?.state === 'pending' || state?.state === 'unavailable';

/**
 * `primary` replaces the header's primary action. A Prompt or Data Card
 * runs no workload, so it never offers Open in Observe; its host may offer
 * another action here, such as opening an Agent that uses it. `link` is
 * the URL a routing host gives an intent: each navigation is then a real
 * link. Without one, it is a button.
 */
export default function CardHeader({ input, result, actions = {}, onaction, primary, link }: CardHeaderProps & ActionProps & { primary?: ReactNode; link?: IntentLink }) {
  /** Local clipboard feedback; copying is not a host action. */
  const [copied, setCopied] = useState<'Copied' | 'Copy failed' | undefined>();

  if (result.state === 'loading') return <EmptyState state="loading" title={`Loading ${input.cardRef.name}@${input.cardRef.version}`} />;
  if (result.state === 'denied' || result.state === 'error') return <EmptyState state={result.state} problem={result.problem} />;
  if (result.state !== 'populated') return null;

  const { card, versions, registered } = result.data;
  /** The description the Card's spec declares, when it declares one; a Verifier's definition panel shows its own. */
  const declared = card.kind === 'Verifier' ? undefined : (card.spec as { description?: unknown } | undefined)?.description;
  const description = typeof declared === 'string' && declared.trim() ? declared : undefined;
  const ref: CardRef = { kind: card.kind, name: card.metadata.name, version: input.cardRef.version };
  const uid = card.metadata.uid;
  const phase = card.status?.phase;
  const tab = input.tab ?? input.tabs?.[0]?.id;
  const versionState = actions['card.version'] ?? actions['card.versions'];
  const tabState = actions['card.tab'];
  const busy = (state: ActionState | undefined) => (state?.state === 'pending' ? ('true' as const) : undefined);
  const go = (intent: ActionIntent, state?: ActionState) => navigation(intent, link, onaction, blocked(state));

  async function copy(text: string) {
    try {
      await navigator.clipboard.writeText(text);
      setCopied('Copied');
    } catch {
      setCopied('Copy failed');
    }
  }

  return (
    <header className="wyrd-card-header">
      <div className="wyrd-card-header-top">
        <div className="wyrd-card-header-identity">
          <div className="wyrd-card-header-title">
            <h2 className="wyrd-card-header-name">{card.metadata.name}</h2>
            <span className="wyrd-card-header-kind">
              <span aria-hidden="true">●</span> {card.kind}
            </span>
            <span className="wyrd-card-header-version">
              {versions ? (
                <Nav to={go({ name: 'card.tab', input: { tab } }, tabState)} className="wyrd-card-header-chooser" aria-label={`Close the versions of ${ref.name}`} aria-busy={busy(tabState)}>
                  {`v${ref.version} ▴`}
                </Nav>
              ) : (
                <Nav
                  to={go({ name: 'card.versions', input: {} }, versionState)}
                  className="wyrd-card-header-chooser"
                  aria-label={`Choose another version of ${ref.name}`}
                  aria-busy={busy(versionState)}
                >
                  {`v${ref.version} ▾`}
                </Nav>
              )}
            </span>
            <ActionNote state={versionState} />
            {phase && (
              <span className="wyrd-card-header-status">
                <StatusPill tone={CARD_TONES[phase]} label={phase} />
              </span>
            )}
          </div>
          {versions && (
            <nav className="wyrd-card-header-versions" aria-label={`Versions of ${ref.name}`}>
              {versions.state === 'populated' ? (
                <>
                  <ul>
                    {!versions.data.items.some((item) => item.version === ref.version) && (
                      <li aria-current="page">
                        <span className="shown">v{ref.version}</span>
                        <span className="wyrd-card-header-muted">shown</span>
                      </li>
                    )}
                    {versions.data.items.map((item) => (
                      <li key={item.card_uid} aria-current={item.version === ref.version ? 'page' : undefined}>
                        <Nav to={go({ name: 'card.version', input: { card_ref: { ...ref, version: item.version } } }, versionState)} aria-busy={busy(versionState)}>
                          {`v${item.version}`}
                        </Nav>
                        <span className="wyrd-card-header-muted">{item.status}</span>
                      </li>
                    ))}
                  </ul>
                  {versions.data.next && (
                    <Nav to={go({ name: 'card.versions', input: { cursor: versions.data.next } }, versionState)} className="more" aria-busy={busy(versionState)}>
                      More versions
                    </Nav>
                  )}
                </>
              ) : versions.state === 'denied' || versions.state === 'error' ? (
                <p className="wyrd-card-header-problem" role="note">
                  versions unavailable: {versions.problem.title} ({versions.problem.code})
                </p>
              ) : null}
            </nav>
          )}
          {description && <p className="wyrd-card-header-description">{description}</p>}
          <p className="wyrd-card-header-meta">
            <span>
              {ref.kind} / {ref.name}@{ref.version}
            </span>
            {uid && (
              <span title={uid}>
                uid {fmtShortId(uid)}{' '}
                <button type="button" className="wyrd-card-header-icon" aria-label="Copy uid" onClick={() => copy(uid)}>
                  ⧉
                </button>
              </span>
            )}
            {registered && (
              <span>
                registered{' '}
                <time dateTime={registered} title={fmtInstant(parseInstant(registered))}>
                  {fmtAgo(parseInstant(registered))}
                </time>
              </span>
            )}
            {copied && <span role="status">{copied}</span>}
          </p>
        </div>
        <div className="wyrd-card-header-actions">
          <ActionButton label="Copy ref" lead="⧉" onclick={() => copy(fmtCardRef(ref))} />
          {primary ??
            (ref.kind !== 'Prompt' && ref.kind !== 'Data' && (
              <ActionButton
                variant="primary"
                label="Open in Observe"
                icon="↗"
                state={onaction ? actions['card.open_in_observe'] : unavailable}
                onclick={() => onaction?.({ name: 'card.open_in_observe', input: { card_ref: ref } })}
              />
            ))}
        </div>
      </div>

      {input.tabs?.length ? (
        <nav className="wyrd-card-header-tabs" aria-label={`${card.metadata.name} sections`}>
          {input.tabs.map((each) => (
            <Nav key={each.id} to={go({ name: 'card.tab', input: { tab: each.id } }, tabState)} aria-current={each.id === tab ? 'page' : undefined} aria-busy={busy(tabState)}>
              {each.label}
            </Nav>
          ))}
          <ActionNote state={tabState} />
        </nav>
      ) : null}
    </header>
  );
}
