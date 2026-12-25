/**
 * Getting started (`/t/$tenantKey/getting-started`): three independent guides
 * in Python, TypeScript or Rust. The URL holds the selection, so a link,
 * sign-in or Recent reopens the same guide. The page reads nothing.
 */
import { useEffect, useMemo, useState, type ReactNode } from 'react';
import { Link, useNavigate, useSearch } from '@tanstack/react-router';
import { ArrowRight, Copy, Download, FileCode } from 'lucide-react';
import { Segmented } from '@spa/components/library';
import { CodeBlock } from '@spa/components/ui/CodeBlock';
import { Button, CopyButton, LINK, Modal, SelectMenu, StatusBadge, Tabs, cn } from '@spa/components/ui/core';
import { downloadBlob } from '@spa/lib/download';
import type { Language } from '@spa/lib/highlight';
import { TopBarActions, useRecordRecent, useTenantSession } from '@spa/routes/tenant/TenantLayout';
import { GUIDES, GUIDE_LANGUAGES, type Guide, type GuideLanguage, type GuideSearch } from './guide-search';
import { commands, programPath, starterFiles, steps, zip, type Program } from './starter';

const SUMMARY = cn(LINK, 'w-fit py-0.5 text-[13.5px]');
const TEXT = 'm-0 text-[13.5px] text-[var(--muted)]';
const CODE = 'font-mono text-[12.5px] text-[var(--declare)]';

/** One copyable block; `shell` draws it as a command to run. */
function Code({ code, language = 'text', shell = false }: { code: string; language?: Language; shell?: boolean }) {
  return (
    <div className="relative">
      <CodeBlock code={code} language={language} maxHeight="" className={cn('[&_pre]:pr-10', shell && 'border-l-2 border-l-[var(--declare)]')} />
      <CopyButton
        text={code}
        label={
          <>
            <Copy size={14} aria-hidden="true" />
            <span className="sr-only">Copy code</span>
          </>
        }
        className={cn(LINK, 'absolute top-1.5 right-1.5 p-1 bg-[var(--code-bg)] text-[12px] text-[var(--muted)]')}
      />
    </div>
  );
}

function StepSection({ number, title, aside, children }: { number: number; title: string; aside?: ReactNode; children: ReactNode }) {
  return (
    <section className="grid grid-cols-[minmax(0,1fr)] gap-2.5">
      <div className="flex min-h-8 items-center justify-between gap-3">
        <h2 className="m-0 flex items-center gap-2.5 text-[15.5px] font-semibold tracking-[-0.02em]">
          <span className="grid h-[22px] w-[22px] shrink-0 place-items-center rounded-full bg-[var(--declare-soft)] text-[12px] text-[var(--declare)]">
            {number}
          </span>
          {title}
        </h2>
        {aside}
      </div>
      {children}
    </section>
  );
}

const PROGRAM: Record<Exclude<Guide, 'verification'>, Program> = { bifrost: 'table', opentelemetry: 'telemetry' };

export default function GuidesPage() {
  const { tenant } = useTenantSession();
  const { guide, lang, authoring } = useSearch({ strict: false }) as GuideSearch;
  const navigate = useNavigate();
  const recordRecent = useRecordRecent();
  const [viewing, setViewing] = useState(false);
  const base = `/t/${encodeURIComponent(tenant)}`;
  const files = useMemo(() => starterFiles({ origin: window.location.origin, tenant }), [tenant]);

  useEffect(() => {
    const query = new URLSearchParams({ guide, lang, ...(authoring && { authoring }) });
    recordRecent({ key: 'getting-started', href: `${base}/getting-started?${query}`, label: 'Getting started' });
  }, [authoring, base, guide, lang, recordRecent]);

  const show = (next: Partial<GuideSearch>) =>
    void navigate({ to: `${base}/getting-started` as never, search: { guide, lang, authoring, ...next } as never });

  const yaml = guide === 'verification' && authoring === 'yaml';
  const program = guide === 'verification' ? (yaml ? 'verify' : 'native') : PROGRAM[guide];
  const file = programPath(lang, program);
  const source = files[`${lang}/${file}`]!;
  const readme = files[`${lang}/README.md`]!;
  const heading = guide === 'verification' ? (yaml ? 'YAML verification' : 'Native verification') : GUIDES[guide];
  const published = commands(readme, heading);
  const run = published.filter((line) => !line.startsWith('export ')).join('\n');
  const settings = published.filter((line) => line.startsWith('export ')).join('\n');
  const parts = steps(source);
  const service = yaml ? 'support-reply' : 'reply-demo';

  return (
    <>
      <TopBarActions>
        <Link to={base as never} className={cn(LINK, 'inline-flex items-center gap-1.5 text-[13px]')}>
          Open Home
          <ArrowRight size={14} aria-hidden="true" />
        </Link>
      </TopBarActions>

      <div className="px-[18px] pt-6 pb-11 min-[800px]:px-8">
        <div className="mx-auto grid max-w-[850px] grid-cols-[minmax(0,1fr)] gap-5">
          <header className="flex flex-wrap items-center gap-2.5">
            <h1 className="m-0 mr-auto text-[22px] font-semibold tracking-[-0.03em]">Get started with Wyrd</h1>
            <SelectMenu<GuideLanguage>
              ariaLabel="Language"
              options={(Object.keys(GUIDE_LANGUAGES) as GuideLanguage[]).map((value) => ({ value, label: GUIDE_LANGUAGES[value] }))}
              value={lang}
              onChange={(value) => show({ lang: value })}
            />
            <Button
              type="button"
              variant="primary"
              onClick={() => downloadBlob('wyrd-starter.zip', new Blob([zip(files)], { type: 'application/zip' }))}
            >
              <Download size={15} aria-hidden="true" />
              Download starter
            </Button>
          </header>

          <Tabs<Guide>
            aria-label="Guides"
            tabs={(Object.keys(GUIDES) as Guide[]).map((id) => ({ id, label: GUIDES[id] }))}
            value={guide}
            onChange={(id) => show({ guide: id })}
          />

          <details>
            <summary className={SUMMARY}>Install and sign in</summary>
            <div className="mt-2.5 grid grid-cols-[minmax(0,1fr)] gap-2.5">
              <p className={TEXT}>
                Download the starter, unzip it and open <code className={CODE}>wyrd-starter/{lang}/</code>. Use a workspace where you can write
                development data. Run every command in the same terminal.
              </p>
              <Code shell code={commands(readme, 'Install and sign in').join('\n')} />
            </div>
          </details>

          {settings && (
            <StepSection number={1} title="Set the environment">
              <p className={TEXT}>Your saved login supplies the credentials. Label this run as development.</p>
              <Code shell code={settings} />
            </StepSection>
          )}
          {/* One keyed list: both authoring forms share the `Create a Verifier` step, so its switch keeps focus. */}
          {[
            yaml && (
              <StepSection key="Create a Verifier" number={1} title="Create a Verifier" aside={<Authoring lang={lang} yaml onChange={show} />}>
                <VerifierIntro />
                <Code language="yaml" code={files[`${lang}/no-refund-promise.yaml`]!.trimEnd()} />
                <details>
                  <summary className={SUMMARY}>See how support-reply.yaml attaches this Verifier</summary>
                  <div className="mt-2.5">
                    <Code language="yaml" code={files[`${lang}/support-reply.yaml`]!.trimEnd()} />
                  </div>
                </details>
              </StepSection>
            ),
            ...parts.map((step, index) => {
              const number = index + (yaml || settings ? 2 : 1);
              return (
                <StepSection
                  key={step.title}
                  number={number}
                  title={step.title}
                  aside={program === 'native' && index === 0 && <Authoring lang={lang} yaml={false} onChange={show} />}
                >
                  {program === 'native' && index === 0 && <VerifierIntro />}
                  <Code language={lang} code={step.code} />
                  {index === parts.length - 1 && <Code shell code={run} />}
                </StepSection>
              );
            }),
          ]}

          <div className="grid gap-1.5 text-[13.5px]">
            {guide === 'verification' && (
              <p className="m-0 flex flex-wrap items-center gap-x-2.5 gap-y-1">
                <StatusBadge tone="danger" className="font-semibold">
                  Expected: failed
                </StatusBadge>
                <span>
                  Change the reply to <code className={CODE}>I'll check your request.</code> and run again for <code className={CODE}>passed</code>.
                </span>
                <Link to={`${base}/verify` as never} search={{ subject: [service] } as never} className={cn(LINK, 'text-[13.5px]')}>
                  Open results in Verify
                </Link>
              </p>
            )}
            {guide === 'bifrost' && (
              <p className="m-0 flex flex-wrap items-center gap-x-2.5 gap-y-1">
                <StatusBadge tone="ok" className="font-semibold">
                  Expected: your new ticket
                </StatusBadge>
                <span>Its ID is new on every run, and each run adds a row.</span>
              </p>
            )}
            {guide === 'opentelemetry' && (
              <p className="m-0 flex flex-wrap items-center gap-x-2.5 gap-y-1">
                <StatusBadge tone="ok" className="font-semibold">
                  Expected: one new span
                </StatusBadge>
                <span>
                  Find <code className={CODE}>hello</code> under <code className={CODE}>hello-wyrd</code>.
                </span>
                <Link
                  to={`${base}/observe` as never}
                  search={{ tab: 'traces', service: ['hello-wyrd'] } as never}
                  className={cn(LINK, 'text-[13.5px]')}
                >
                  Open Traces
                </Link>
              </p>
            )}
          </div>

          <footer className="flex items-center justify-between gap-3 border-t border-[var(--border)] pt-4">
            <button type="button" className={cn(LINK, 'inline-flex items-center gap-1.5 text-[13.5px]')} onClick={() => setViewing(true)}>
              <FileCode size={15} aria-hidden="true" />
              View full file
            </button>
            <CopyButton text={source} label="Copy full file" className={cn(LINK, 'text-[13.5px]')} />
          </footer>
        </div>
      </div>

      <Modal open={viewing} onOpenChange={setViewing} title={file} className="w-[820px]">
        <Code language={lang} code={source.trimEnd()} />
      </Modal>
    </>
  );
}

/** What the example Verifier refuses, said the same way for both authoring forms. */
function VerifierIntro() {
  return (
    <p className={TEXT}>
      Flag replies that contain the words <code className={CODE}>guaranteed refund</code>.
    </p>
  );
}

/** Switch the Verifier between the SDK of the chosen language and Card files. */
function Authoring({ lang, yaml, onChange }: { lang: GuideLanguage; yaml: boolean; onChange: (next: Partial<GuideSearch>) => void }) {
  return (
    <Segmented
      label="Authoring"
      options={[
        { value: 'native', label: GUIDE_LANGUAGES[lang] },
        { value: 'yaml', label: 'YAML' },
      ]}
      value={yaml ? 'yaml' : 'native'}
      onChange={(value) => onChange({ authoring: value === 'yaml' ? 'yaml' : undefined })}
    />
  );
}
