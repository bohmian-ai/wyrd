/**
 * An exact Card's server-managed facts, or, with `yaml`, the whole Card as
 * the server returned it. Nothing here is editable.
 */
import { Fragment } from 'react';
import type { CardFactsProps } from '../cards.js';
import { fmtInstant, fmtShortId, fmtYaml, parseInstant } from '../format.js';
import Code from './Code.js';
import EmptyState from './EmptyState.js';
import Panel from './Panel.js';
import './CardFacts.css';

interface Props {
  /**
   * Declared facts the host shows first, such as a Model's interface; an
   * undefined value reads "none", and a `true` third entry shows the value as
   * a shortened hash with a copy button.
   */
  extra?: readonly (readonly [string, string | undefined, boolean?])[];
  /** The server-managed rows to show after `extra`, by term, for a page whose design names them; every one by default. */
  only?: readonly string[];
}

export default function CardFacts({ input, result, extra = [], only }: CardFactsProps & Props) {
  const card = result.state === 'populated' ? result.data : undefined;

  if (!card) {
    if (result.state === 'loading') return <EmptyState state="loading" title={`Loading ${input.cardRef.name}@${input.cardRef.version}`} />;
    if (result.state === 'denied' || result.state === 'error') return <EmptyState state={result.state} problem={result.problem} />;
    return null;
  }
  if (input.yaml) {
    return (
      <Panel title="YAML" note="the Card as the server returned it">
        <Code text={fmtYaml(card)} language="yaml" />
      </Panel>
    );
  }

  const metadata = card.metadata;
  const labels = Object.entries(metadata.labels ?? {}).map(([key, value]) => `${key}=${value}`);
  // The header already carries the uid and lifecycle phase.
  const rows: [string, string | undefined, boolean?][] = [
    ...extra.map(([term, value, hash]): [string, string | undefined, boolean?] => [term, value, hash]),
    ['labels', labels.length > 0 ? labels.join(', ') : undefined],
    ...Object.entries(metadata.annotations ?? {}).map(([key, value]): [string, string] => [`annotations.${key}`, typeof value === 'string' ? value : JSON.stringify(value)]),
    ['spec hash', metadata.spec_hash ?? undefined, true],
    ['artifact hash', metadata.artifact_hash ?? undefined, true],
    ['message', card.status?.message ?? undefined],
    ['updated', card.status?.updated_at ? fmtInstant(parseInstant(card.status.updated_at)) : undefined],
    ['origin', metadata.origin ? JSON.stringify(metadata.origin) : undefined]
  ];
  const kept = new Set(['labels', ...extra.map(([term]) => term)]);
  const declared = new Set(extra.map(([term]) => term));
  const facts = rows.filter(([term, value]) => (kept.has(term) || value !== undefined) && (!only || declared.has(term) || only.includes(term)));

  return (
    <Panel title="Metadata" note="server-managed">
      <dl className="wyrd-card-facts">
        {facts.map((fact) => {
          const [term, value, hash] = fact;
          return (
          <Fragment key={term}>
            <dt className="wyrd-card-facts-term">{term}</dt>
            {value === undefined ? (
              <dd className="wyrd-card-facts-value muted">none</dd>
            ) : hash ? (
              <dd className="wyrd-card-facts-value" title={value}>
                {fmtShortId(value)}{' '}
                <button type="button" className="wyrd-card-facts-copy" aria-label={`Copy ${term}`} onClick={() => navigator.clipboard.writeText(value).catch(() => {})}>
                  ⧉
                </button>
              </dd>
            ) : (
              <dd className="wyrd-card-facts-value" title={value}>
                {value}
              </dd>
            )}
          </Fragment>
          );
        })}
      </dl>
    </Panel>
  );
}
