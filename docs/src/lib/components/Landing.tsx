import { CodeSample } from '@/lib/components/CodeSample';
import { CoverScene } from '@/lib/components/CoverScene';
import { FinanceFlow } from '@/lib/components/FinanceFlow';
import { LangTab, LangTabs } from '@/lib/components/LangTabs';
import { Tab, Tabs } from '@/lib/components/Tabs';
import { WorkflowStrip } from '@/lib/components/WorkflowStrip';
import type { Section } from '@/lib/content';
import { firstPage, navGroups } from '@/lib/derived-nav';
import type { LandingData } from '@/lib/landing.server';
import { GITHUB_URL, withBase } from '@/lib/site';
import './Landing.css';

// Landing: the painted cover and value statement, the report-release
// verification figure, the Declare → Observe → Verify strip, the Quickstart, the platform
// summary, the workflow strip, then one door per published section.
// Every internal action resolves through published content, so a section or
// a start page appears here only once its page exists.
const DOORS: Record<Section, { blurb: string; kicker: string }> = {
  'Get started': { blurb: 'Learn what Wyrd verifies and set up a local server.', kicker: 'Start' },
  'Build and verify': { blurb: 'Declare an AI system, observe its behavior, and verify it.', kicker: 'How-to' },
  Connect: { blurb: 'Use the SDKs, CLI, MCP, and the AI Gateway.', kicker: 'How-to' },
  Operate: { blurb: 'Configure how a Wyrd server runs verification.', kicker: 'Operate' },
  Understand: { blurb: 'How Cards, verification, Bifrost, and identity fit together.', kicker: 'Explain' },
  Reference: { blurb: 'The Verifier Card, MCP tools, the HTTP API, errors, and runtime limits.', kicker: 'Look up' }
};

export function Landing({ data }: { data: LandingData }) {
  const groups = navGroups();
  const doors = groups.map((group) => ({ label: group.label, path: group.items[0].path, ...DOORS[group.label] }));
  const startPages = groups.find((group) => group.label === 'Get started')?.items ?? [];
  // "Get started" opens setup, the first step a reader can complete, else the
  // first Get started page; "Verify in real time" opens the Quickstart.
  const start = startPages.find((item) => item.path === '/get-started/setup/') ?? firstPage('Get started', groups);
  const quickstart = startPages.find((item) => item.path === '/get-started/quickstart/');
  const foundation = groups
    .flatMap((group) => group.items)
    .find((item) => item.path === '/understand/how-verification-works/');

  return (
    <div className="landing wyrd-ua">
      <section className="cover dark-field" aria-label="Wyrd">
        <CoverScene />
        <div className="wrap hero">
          <p className="eyebrow">{`Wyrd · Open-source real-time verification for your applications · v${__WYRD_VERSION__}`}</p>
          <h1><span className="d">Declare.</span><br /><span className="o">Observe.</span><br />Verify.</h1>
          <p className="tagline">The only real-time verification system built for your applications.</p>
          <div className="cta">
            {start ? (
              <>
                {quickstart && <a className="button primary" href={withBase(quickstart.path)}>Verify in real time →</a>}
                <a className={quickstart ? 'button' : 'button primary'} href={withBase(start.path)}>Get started</a>
                <a className="button" href={GITHUB_URL} rel="noreferrer" target="_blank">GitHub</a>
              </>
            ) : (
              <a className="button primary" href={GITHUB_URL} rel="noreferrer" target="_blank">Wyrd on GitHub →</a>
            )}
          </div>
        </div>
      </section>

      <section className="flow dark-field" aria-labelledby="flow-h">
        <div className="wrap">
          <h2 id="flow-h">Verify before your application acts.</h2>
          <p className="sub">Your application verifies what it is about to do against your requirements, gets a verdict for each one, and decides what happens next.</p>
          <FinanceFlow code={data.flow} />
        </div>
      </section>

      <div className="wrap">
        <section className="layers" aria-labelledby="layers-h">
          <p className="eyebrow">Core platform</p>
          <h2 id="layers-h">How Wyrd works.</h2>
          <ol className="strip">
            <li><span className="n">01</span><b>Declare</b><p>Write your application's requirements in YAML or using language SDKs and bind the Verifiers that judge them.</p></li>
            <li><span className="n">02</span><b className="o">Observe</b><p>Record what your application does as it runs: its inputs, outputs, and actions.</p></li>
            <li><span className="n">03</span><b>Verify</b><p>Verify that behavior against each requirement, before your application acts or in the background, and get a verdict with its reason.</p></li>
          </ol>
        </section>

        {start && (
          <section className="qs" aria-labelledby="qs-h">
            <div>
              <p className="eyebrow">Get started</p>
              <h2 id="qs-h">Build your own verification.</h2>
              <p className="sub">Declare your requirements, observe real behavior, and verify it before your application acts.</p>
            </div>
            <nav className="links" aria-label="Get started">
              {startPages.map((item) => (
                <a key={item.path} href={withBase(item.path)}>{item.label}</a>
              ))}
              {foundation && <a href={withBase(foundation.path)}>{foundation.label}</a>}
            </nav>
            <div className="loop">
              <Tabs>
                <Tab label="01 Declare">
                  <p className="step">The Verifier declares the release it takes and three requirements: two assertions on records your application supplies, and an Agent that judges the report against the company sharing policy. Code and YAML declare the same Verifier; YAML is recommended in production.</p>
                  <LangTabs langs={['python', 'rust', 'typescript', 'yaml']}>
                    {data.declare.map((o) => (
                      <LangTab key={o.lang} lang={o.lang}><CodeSample lang={o.lang} title={o.title} html={o.html} /></LangTab>
                    ))}
                  </LangTabs>
                </Tab>
                <Tab label="02 Observe">
                  <p className="step">Start a Run and send each release the application is about to make. <code>verify</code> waits for the verdict.</p>
                  <LangTabs langs={['python', 'rust', 'typescript']}>
                    {data.observe.map((o) => (
                      <LangTab key={o.lang} lang={o.lang}><CodeSample lang={o.lang} title={o.title} html={o.html} /></LangTab>
                    ))}
                  </LangTabs>
                </Tab>
                <Tab label="03 Verify">
                  <p className="step">Only the first release passes. Each failed release names the requirement that failed and the reason. A failed verification is a result, not an exception.</p>
                  <CodeSample lang="text" {...data.verify} />
                </Tab>
              </Tabs>
            </div>
          </section>
        )}

        <section className="platform" aria-labelledby="platform-h">
          <p className="eyebrow">Also in the platform</p>
          <h2 id="platform-h">Evidence others can check.</h2>
          <div className="trio">
            <div><b>Identity and access</b><p>Role-based access, OIDC sign-in for people, and API keys for workloads. Delegated tokens (RFC 8693 token exchange) keep calls made on someone's behalf attributed to them. Every access decision is written to the audit log.</p></div>
            <div><b>Gateway</b><p>Route LLM calls through the Wyrd AI Gateway. Each call is authorized for the calling agent, attributed to it, and recorded for end-to-end verification.</p></div>
            <div><b>Interfaces</b><p>Python, TypeScript, and Rust SDKs, OpenTelemetry (OTLP) ingest, HTTP, CLI, and MCP. You run the server yourself, on Postgres and object storage.</p></div>
          </div>
        </section>

        <section className="workflows" aria-labelledby="workflows-h">
          <h2 id="workflows-h">One verification engine. Build your workflow.</h2>
          <p className="sub">The same engine verifies one request, an agent run, a review pipeline, or a whole session.</p>
          <WorkflowStrip />
        </section>

        {doors.length > 0 ? (
          <nav className="doors" aria-label="Documentation sections">
            {doors.map((door) => (
              <a key={door.label} href={withBase(door.path)}><b>{door.label}</b><span>{door.blurb}</span><small>{`${door.kicker} →`}</small></a>
            ))}
          </nav>
        ) : (
          <p className="empty">
            The guides are being rewritten, and each one appears here once it has been checked against the current code.
            Until then, the <a href={GITHUB_URL} rel="noreferrer" target="_blank">repository</a> README and its{' '}
            <code>architecture/</code> documents describe how Wyrd works.
          </p>
        )}
      </div>
    </div>
  );
}
