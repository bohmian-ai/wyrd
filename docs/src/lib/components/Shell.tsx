import type { BaseLayoutProps } from 'fumadocs-ui/layouts/shared';
import { CoverScene } from '@/lib/components/CoverScene';
import { WyrdMark } from '@/lib/components/WyrdMark';
import { firstPage, navGroups } from '@/lib/derived-nav';
import { GITHUB_URL, withBase } from '@/lib/site';

// Shell pieces shared by the landing, the doc pages, and the not-found page.
// Every internal link resolves through published content, so a link appears
// only once its page exists.

const AGENT_PATH = '/get-started/use-with-your-coding-agent/';

/**
 * Header options for both Fumadocs layouts: the Wyrd lockup with the version,
 * then the agent guide, Reference, and GitHub.
 */
export function layoutOptions(): BaseLayoutProps {
  const reference = firstPage('Reference');
  const agent = navGroups()
    .flatMap((group) => group.items)
    .find((item) => item.path === AGENT_PATH);
  return {
    nav: {
      title: (
        <span className="lockup">
          <WyrdMark size={24} label={null} />
          <span className="word">Wyrd</span>
          <span className="tag">docs</span>
          <span className="tag">v{__WYRD_VERSION__}</span>
        </span>
      ),
      url: '/'
    },
    githubUrl: GITHUB_URL,
    links: [
      ...(agent ? [{ text: 'Use with your coding agent', url: agent.path }] : []),
      ...(reference ? [{ text: 'Reference', url: reference.path }] : [])
    ]
  };
}

/** The footer destinations: start, reference, the agent index, and source. */
export function FooterNav() {
  const start = firstPage('Get started');
  const reference = firstPage('Reference');
  return (
    <nav className="foot-nav" aria-label="Footer">
      {start && <a href={withBase(start.path)}>Get started</a>}
      {reference && <a href={withBase(reference.path)}>Reference</a>}
      <a href={withBase('/llms.txt')}>llms.txt</a>
      <a href={GITHUB_URL} rel="noreferrer" target="_blank">GitHub</a>
    </nav>
  );
}

// Footer horizon grid: rows tighten toward the horizon; rays converge on the sun.
const FLOOR_ROWS = [43, 47, 53];
const FLOOR_RAYS = Array.from({ length: 16 }, (_, i) => 1120 + (i - 12) * 110);

/**
 * Full-width footer for the landing and not-found pages. `horizon` draws the
 * cover's horizon in miniature; the not-found page omits it because the full
 * cover scene already sits above.
 */
export function SiteFooter({ horizon = true }: { horizon?: boolean }) {
  return (
    <footer className="site-foot wyrd-ua">
      {horizon && (
        <svg className="foot-horizon" viewBox="0 0 1440 56" preserveAspectRatio="xMaxYMax slice" aria-hidden="true">
          <path className="sun" d="M1078 40a42 42 0 0 1 84 0z" />
          <rect className="band" x="1076" y="22" width="88" height="2" />
          <rect className="band" x="1076" y="29" width="88" height="3" />
          <rect className="band" x="1076" y="35" width="88" height="4" />
          {FLOOR_ROWS.map((y) => (
            <line key={y} className="grid" x1="0" y1={y} x2="1440" y2={y} />
          ))}
          {FLOOR_RAYS.map((x) => (
            <line key={x} className="grid" x1={1120 + (x - 1120) * 0.04} y1="40" x2={x} y2="56" />
          ))}
          <line className="horizon" x1="0" y1="40" x2="1440" y2="40" />
        </svg>
      )}
      <FooterNav />
    </footer>
  );
}

/**
 * The page shown for a URL with no published page, and for a render failure.
 * It reuses the landing cover, and its recovery links resolve through
 * published content, so they exist even while a section is still empty.
 */
export function NotFound({ status = 404, message = 'The page could not be loaded.' }: { status?: number; message?: string }) {
  const start = firstPage('Get started');
  const reference = firstPage('Reference');
  return (
    <>
      <main id="content" className="wyrd-ua">
        <section className="nf dark-field">
          <CoverScene />
          <div className="nf-body">
            <p className="code-status">{status}</p>
            <h1>{status === 404 ? 'This page does not exist' : 'Something went wrong'}</h1>
            <p>{message}</p>
            <div className="start">
              <a className="button primary" href={withBase('/')}>Docs home</a>
              {start && <a className="button" href={withBase(start.path)}>Get started</a>}
              {reference && <a className="button" href={withBase(reference.path)}>Reference</a>}
            </div>
          </div>
        </section>
      </main>
      <SiteFooter horizon={false} />
    </>
  );
}
