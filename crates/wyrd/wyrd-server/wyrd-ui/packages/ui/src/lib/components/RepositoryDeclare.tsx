/**
 * One reachable GitHub repository that has no Repository Card: what is and is
 * not true of it, and the file and command that declare it. Nothing here
 * registers anything.
 */
import type { ReactNode } from 'react';
import { ACCESS_WORDS, READINESS_WORDS, type RepositoryDeclareProps } from '../repositories.js';
import Code from './Code.js';
import CopyButton from './CopyButton.js';
import EmptyState from './EmptyState.js';
import RepositorySheet from './RepositorySheet.js';

const COMMAND = 'wyrd declare wyrd.toml';
const access = ACCESS_WORDS.granted;
const readiness = READINESS_WORDS.undeclared;

export default function RepositoryDeclare({ result }: RepositoryDeclareProps) {
  let body: ReactNode = null;
  if (result.state === 'populated') {
    const data = result.data;
    body = (
      <>
        <div className="xhead">
          <div className="xtitle">
            <div className="xname">
              <span className="tag">no Repository Card</span>
              <h1 className="mono">{data.fullName}</h1>
            </div>
            <div className="xmeta">
              github · {data.host} · repository_id {data.repositoryId}
            </div>
            <p className="desc">GitHub access is granted, but nothing is registered. Access alone never creates a Card, binds a Verifier or starts verification.</p>
          </div>
          <div className="xactions">
            <a className="btn btn-sm" href={`https://${data.host}/${data.fullName}`} target="_blank" rel="noopener noreferrer">
              {data.fullName} ↗
            </a>
          </div>
        </div>
        <dl className="facts">
          <div>
            <dt>Card</dt>
            <dd>
              <span className="st c-muted">
                <span aria-hidden="true">○</span>Not registered
              </span>
            </dd>
          </div>
          <div>
            <dt>GitHub access</dt>
            <dd>
              <span className={`st c-${access.tone}`}>
                <span aria-hidden="true">{access.glyph}</span>
                {access.word}
              </span>
            </dd>
          </div>
          <div>
            <dt>Automatic verification</dt>
            <dd>
              <span className={`st c-${readiness.tone}`}>
                <span aria-hidden="true">{readiness.glyph}</span>
                {readiness.word}
              </span>
            </dd>
          </div>
        </dl>
        <section className="section" aria-labelledby="declare-heading">
          <div className="section-head">
            <h2 className="h" id="declare-heading">
              Declare it
            </h2>
            <CopyButton label="Copy wyrd.toml" text={data.toml} />
          </div>
          <p className="prose">Add this file at the repository root, point verifier at your own Verifier definitions, then run:</p>
          <Code text={data.toml} language="toml" />
          <div className="ident">
            <code className="mono">{COMMAND}</code>
            <CopyButton label="Copy command" text={COMMAND} />
          </div>
          <p className="note">The server infers the Repository Card name, provider, host and repository_id, verifies them against this connection, registers the Card and selects that exact version.</p>
        </section>
      </>
    );
  } else if (result.state === 'loading') {
    body = <EmptyState state="loading" title="Loading the repository" />;
  } else if (result.state !== 'empty') {
    body = <EmptyState state={result.state} problem={result.problem} />;
  }
  return <RepositorySheet>{body}</RepositorySheet>;
}
