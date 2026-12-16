/**
 * One exact Repository Card version: the viewed version apart from the
 * selected policy, the three separate facts, its exact Verifier bindings and
 * the read-only declaration. Viewing a version never selects it, and nothing
 * here edits, activates, pauses or rolls back policy.
 */
import type { ReactNode } from 'react';
import { navigation, type ActionIntent, type ActionProps, type IntentLink } from '../contract.js';
import { ACCESS_WORDS, READINESS_WORDS, accessWhy, readinessWhy, type RepositoryPolicyProps } from '../repositories.js';
import ActionNote from './ActionNote.js';
import Code from './Code.js';
import CopyButton from './CopyButton.js';
import EmptyState from './EmptyState.js';
import Nav from './Nav.js';
import RepositorySheet from './RepositorySheet.js';

const BINDING = { active: ['●', 'ok'], 'inactive · no access': ['⊘', 'warn'], 'not selected': ['○', 'muted'] } as const;
const DECLARATIONS = [
  ['yaml', 'Card YAML'],
  ['toml', 'wyrd.toml']
] as const;

/** `link` is the URL a routing host gives an intent: each navigation is then a real link. Without one, it is a button. */
export default function RepositoryPolicy({ input, result, actions = {}, onaction, link }: RepositoryPolicyProps & ActionProps & { link?: IntentLink }) {
  const viewed = input.cardRef.version;
  const identity = `Repository/${input.cardRef.name}@${viewed}`;
  const declaration = input.declaration ?? 'yaml';
  const disabled = !onaction;
  const view = (version: string): ActionIntent => ({ name: 'card.version', input: { card_ref: { ...input.cardRef, version } } });
  const nav = (intent: ActionIntent, text: string, extra = 'link') => (
    <Nav to={navigation(intent, link, onaction, actions[intent.name]?.state === 'pending')} className={extra}>
      {text}
    </Nav>
  );

  let body: ReactNode = null;
  if (result.state === 'populated') {
    const data = result.data;
    const host = (data.card.spec as { host: string }).host;
    const selected = data.selectedVersion;
    body = (
      <>
        <div className="xhead">
          <div className="xtitle">
            <div className="xname">
              <span className="kt">Repository</span>
              <h1 className="mono">{data.card.metadata.name}</h1>
              {data.versions ? nav({ name: 'card.version', input: { card_ref: input.cardRef } }, `${viewed} ▴`, 'vsel') : nav({ name: 'card.versions', input: {} }, `${viewed} ▾`, 'vsel')}
              {data.selected ? <span className="badge c-ok">✓ selected</span> : <span className="tag">not selected · viewing only</span>}
            </div>
            <div className="xmeta">
              <span>{identity}</span>
              {data.card.metadata.uid && (
                <>
                  {' '}
                  <span className="sep">·</span>uid {data.card.metadata.uid}
                </>
              )}
            </div>
            {data.versions && (
              <nav className="choices" aria-label={`Versions of ${data.card.metadata.name}`}>
                {data.versions.state === 'populated' ? (
                  <>
                    {!data.versions.data.items.some((item) => item.version === viewed) && (
                      <span aria-current="page" className="mono">
                        {viewed} · viewing
                      </span>
                    )}
                    {data.versions.data.items.map((item) => (
                      <span key={item.card_uid} aria-current={item.version === viewed ? 'page' : undefined}>
                        {nav(view(item.version), item.version === data.selectedVersion ? `${item.version} · selected` : item.version, 'link mono')}
                      </span>
                    ))}
                    {data.versions.data.next && nav({ name: 'card.versions', input: { cursor: data.versions.data.next } }, 'More versions')}
                  </>
                ) : (
                  <span>
                    versions unavailable: {data.versions.problem.title} ({data.versions.problem.code})
                  </span>
                )}
              </nav>
            )}
          </div>
          <div className="xactions">
            <CopyButton label="Copy identity" text={identity} />
            <CopyButton label="Copy link" text={() => location.href} />
            {data.fullName ? (
              <a className="btn btn-sm" href={`https://${host}/${data.fullName}`} target="_blank" rel="noopener noreferrer">
                {data.fullName} ↗
              </a>
            ) : (
              <span className="tag">repository_id {(data.card.spec as { repository_id: string }).repository_id}</span>
            )}
            <ActionNote state={actions['card.version'] ?? actions['card.open'] ?? actions['repository.declaration'] ?? actions['connection.open']} />
          </div>
        </div>
        {!data.selected && selected && (
          <div className="banner" role="status">
            You are viewing {viewed}. Automatic verification uses the selected version {selected}; viewing does not change it. To select {viewed} again, declare it with wyrd declare.{' '}
            {nav(view(selected), `View ${selected}`)}
          </div>
        )}
        <dl className="facts">
          <div>
            <dt>Card</dt>
            <dd>
              <span className="st c-text">
                <span aria-hidden="true">●</span>Registered
              </span>
              <span className="why">{data.readiness === undefined ? 'selection unavailable' : data.selectedVersion ? `selected ${data.selectedVersion}` : 'none selected'}</span>
            </dd>
          </div>
          <div>
            <dt>GitHub access</dt>
            <dd>
              <span className={`st c-${ACCESS_WORDS[data.access].tone}`}>
                <span aria-hidden="true">{ACCESS_WORDS[data.access].glyph}</span>
                {ACCESS_WORDS[data.access].word}
              </span>
              <span className="why">{accessWhy(data.access, data.fullName)}</span>
              {nav({ name: 'connection.open', input: {} }, 'Manage connection', 'link small')}
            </dd>
          </div>
          <div>
            <dt>Automatic verification</dt>
            <dd>
              {data.readiness ? (
                <>
                  <span className={`st c-${READINESS_WORDS[data.readiness].tone}`}>
                    <span aria-hidden="true">{READINESS_WORDS[data.readiness].glyph}</span>
                    {READINESS_WORDS[data.readiness].word}
                  </span>
                  <span className="why">{readinessWhy(data.readiness, data.selectedBindings ?? 0, data.selectedVersion)}</span>
                </>
              ) : (
                <>
                  <span className="st c-muted">
                    <span aria-hidden="true">○</span>Unavailable
                  </span>
                  <span className="why">This version carries no Repository status.</span>
                </>
              )}
            </dd>
          </div>
        </dl>
        <div className="split">
          <section className="section" aria-labelledby="bindings-heading">
            <div className="section-head">
              <h2 className="h" id="bindings-heading">
                verified_by · {identity}
              </h2>
            </div>
            {data.bindings.length ? (
              <div className="outs-wrap" role="region" aria-label="Verifier bindings" tabIndex={-1}>
                <table className="outs">
                  <thead>
                    <tr>
                      <th scope="col">Verifier</th>
                      <th scope="col">Exact version</th>
                      <th scope="col">Starts on</th>
                      <th scope="col">Binding</th>
                      <th scope="col">Definition</th>
                    </tr>
                  </thead>
                  <tbody>
                    {data.bindings.map((binding, index) => {
                      const ref = binding.ref;
                      return (
                        <tr key={index}>
                          <td>
                            <div className="cellbox">
                              <span className="mono">{binding.name}</span>
                            </div>
                          </td>
                          <td>
                            <div className="cellbox">
                              <span className="mono">{binding.version ?? '—'}</span>
                            </div>
                          </td>
                          <td>
                            <div className="cellbox">
                              <span className="mono">{binding.startsOn}</span>
                            </div>
                          </td>
                          <td>
                            <div className="cellbox">
                              <span className={`st c-${BINDING[binding.state][1]}`}>
                                <span aria-hidden="true">{BINDING[binding.state][0]}</span>
                                {binding.state}
                              </span>
                            </div>
                          </td>
                          <td>
                            <div className="cellbox">
                              {ref ? (
                                <Nav to={navigation({ name: 'card.open', input: { card_ref: ref } }, link, onaction)} className="link" title={`Verifier/${ref.name}@${ref.version}`}>
                                  Verifier definition
                                </Nav>
                              ) : (
                                <span className="muted">not an exact Card</span>
                              )}
                            </div>
                          </td>
                        </tr>
                      );
                    })}
                  </tbody>
                </table>
              </div>
            ) : (
              <p className="note box">Version {viewed} declares verifier = []. Pull requests start no automatic verification; GitHub access is unaffected.</p>
            )}
          </section>
          <section className="panel" aria-label="Declaration (read-only)">
            <div className="tabs" role="tablist">
              {DECLARATIONS.map(([key, label]) => (
                <button
                  key={key}
                  type="button"
                  className="tab"
                  role="tab"
                  aria-selected={declaration === key}
                  disabled={disabled}
                  onClick={() => onaction?.({ name: 'repository.declaration', input: { declaration: key } })}
                >
                  {label}
                </button>
              ))}
            </div>
            <div className="tabpanel" role="tabpanel">
              <Code text={data.declaration} language={declaration === 'toml' ? 'toml' : 'yaml'} />
              {declaration === 'toml' && <p className="note small">Reconstructed from the Card: a projection of its bindings, not the file that was declared.</p>}
              <p className="note small">Read-only. Change policy by editing the declaration and running wyrd declare.</p>
            </div>
          </section>
        </div>
      </>
    );
  } else if (result.state === 'loading') {
    body = <EmptyState state="loading" title={`Loading ${input.cardRef.name}@${viewed}`} />;
  } else if (result.state !== 'empty') {
    body = <EmptyState state={result.state} problem={result.problem} />;
  }
  return <RepositorySheet>{body}</RepositorySheet>;
}
