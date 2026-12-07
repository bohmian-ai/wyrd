/**
 * Where an exact Verifier version runs: one page of the Services and Agents
 * that reference it, the subject of each binding and when it runs, and the
 * next page.
 */
import type { ActionProps, CardRef } from '../contract.js';
import type { RunsOnProps } from '../verifier.js';
import { fmtCardRef } from '../format.js';
import ActionNote from './ActionNote.js';
import EmptyState from './EmptyState.js';
import Panel from './Panel.js';
import './RunsOn.css';

export default function RunsOn({ input, result, actions = {}, onaction }: RunsOnProps & ActionProps) {
  const state = actions['card.open'];
  const more = actions['related.more'];
  const disabled = !onaction || state?.state === 'pending' || state?.state === 'unavailable';
  const open = (ref: CardRef) => onaction?.({ name: 'card.open', input: { card_ref: ref } });

  function body() {
    if (result.state === 'empty') return <EmptyState state="empty" title={result.reason} />;
    if (result.state === 'loading') return <EmptyState state="loading" title={`Loading where ${input.cardRef.name}@${input.cardRef.version} runs`} />;
    if (result.state !== 'populated') return <EmptyState state={result.state} problem={result.problem} />;
    const cursor = result.data.next;
    return (
      <>
        <ul className="wyrd-runs-on flush">
          {result.data.owners.map((owner) => (
            <li key={fmtCardRef(owner.ref)} className="wyrd-runs-on-item">
              <span className="wyrd-runs-on-owner">
                <span className="wyrd-runs-on-kind">{owner.ref.kind}</span>
                <button type="button" className="open" disabled={disabled} title={fmtCardRef(owner.ref)} onClick={() => open(owner.ref)}>
                  {owner.ref.name}@{owner.ref.version}
                </button>
              </span>
              {owner.bindings.length > 0 ? (
                owner.bindings.map((binding, index) => (
                  <span key={index} className="muted">
                    {binding.subject ? `component ${binding.subject}` : 'the whole Card'} · {binding.when}
                  </span>
                ))
              ) : (
                <span className="muted">references this version without a binding</span>
              )}
            </li>
          ))}
        </ul>
        <ActionNote state={state} />
        {cursor && (
          <>
            <ActionNote state={more} />
            <button type="button" className="open wyrd-runs-on-next" disabled={!onaction || more?.state === 'pending'} onClick={() => onaction?.({ name: 'related.more', input: { cursor } })}>
              Next page
            </button>
          </>
        )}
      </>
    );
  }

  return (
    <Panel title="Runs on" note="Bindings that pin this exact version">
      {body()}
    </Panel>
  );
}
