/**
 * One reachable GitHub repository that has no Repository Card: what is and is
 * not true of it, and the file and command that declare it. Nothing here
 * registers anything.
 */
import { ACCESS_WORDS, READINESS_WORDS, type RepositoryDeclareProps } from 'wyrd-ai-ui/loaders';
import { EmptyState, KeyValueList, PageHeader, Section } from '~/components/ui/primitives';
import { Code, CopyButton } from '~/components/verify/parts';
import { BODY, CONTROL, Fact, MONO, NOTE, ProblemNotice } from './parts';

const COMMAND = 'wyrd declare wyrd.toml';

export function RepositoryDeclare({ result }: RepositoryDeclareProps) {
  if (result.state === 'loading') return <EmptyState title="Loading the repository" />;
  if (result.state === 'denied' || result.state === 'error') {
    return (
      <div className={BODY}>
        <ProblemNotice problem={result.problem} />
      </div>
    );
  }
  if (result.state !== 'populated') return null;
  const data = result.data;
  return (
    <>
      <PageHeader
        eyebrow="No Repository Card"
        title={<span className="font-mono">{data.fullName}</span>}
        description={
          <>
            <span className="font-mono text-[12px]">
              github · {data.host} · repository_id {data.repositoryId}
            </span>
            <br />
            GitHub access is granted, but nothing is registered. Access alone never creates a Card, binds a Verifier or starts verification.
          </>
        }
        actions={
          <a className={CONTROL} href={`https://${data.host}/${data.fullName}`} target="_blank" rel="noopener noreferrer">
            {data.fullName} ↗
          </a>
        }
      />
      <div className={BODY}>
        <Section>
          <KeyValueList
            layout="grid"
            items={[
              { label: 'Card', value: <Fact glyph="○" word="Not registered" tone="muted" /> },
              { label: 'GitHub access', value: <Fact {...ACCESS_WORDS.granted} /> },
              { label: 'Automatic verification', value: <Fact {...READINESS_WORDS.undeclared} /> },
            ]}
          />
        </Section>
        <Section
          title="Declare it"
          description="Add this file at the repository root, point verifier at your own Verifier definitions, then run the command."
          actions={<CopyButton className={CONTROL} label="Copy wyrd.toml" text={data.toml} />}
        >
          <div className="wyrd-verify flex flex-col gap-3">
            <Code text={data.toml} language="toml" label="wyrd.toml" />
            <div className="flex flex-wrap items-center gap-3">
              <code className={MONO}>{COMMAND}</code>
              <CopyButton className={CONTROL} label="Copy command" text={COMMAND} />
            </div>
            <p className={NOTE}>
              The server infers the Repository Card name, provider, host and repository_id, verifies them against this connection, registers the Card and selects
              that exact version.
            </p>
          </div>
        </Section>
      </div>
    </>
  );
}
