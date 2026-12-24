/**
 * Where the platform identity provider returns. A return this window asked for
 * finishes a sign-in; any other belongs to a confirmation another window is
 * waiting on, which is told the outcome and re-reads its own session before it
 * resumes anything.
 */
import { useEffect, useRef, useState } from 'react';
import { postPlatformOidcCallback } from '@spa/lib/http';
import { PLATFORM_HOME, PLATFORM_LOGIN, announcePlatform, isPlatformLogin } from '@spa/lib/platform';

export default function CallbackPage() {
  const finished = useRef(false);
  const [outcome, setOutcome] = useState<string>();

  useEffect(() => {
    // A return works once, so a development double-mount must not post it twice.
    if (finished.current) return;
    finished.current = true;
    const back = new URLSearchParams(window.location.search);
    // The code leaves the address bar before anything else can read it.
    window.history.replaceState(window.history.state, '', window.location.pathname);
    void finish(back);
  }, []);

  async function finish(back: URLSearchParams) {
    const code = back.get('code');
    const state = back.get('state') ?? '';
    const accepted =
      code !== null &&
      (await postPlatformOidcCallback({ code, state, iss: back.get('iss') ?? undefined }).then(
        () => true,
        () => false,
      ));
    if (isPlatformLogin(state)) {
      if (accepted) announcePlatform({ kind: 'session-changed' });
      window.location.replace(accepted ? PLATFORM_HOME : `${PLATFORM_LOGIN}?refused=true`);
      return;
    }
    announcePlatform({ kind: 'proof', state, accepted });
    setOutcome(accepted ? 'Confirmed. Return to Wyrd to continue.' : 'That sign-in was not accepted. Return to Wyrd and try again.');
    window.close();
  }

  return (
    <main className="grid min-h-dvh place-items-center bg-[var(--bg)] px-6 text-[14px] text-[var(--text)]">
      <p role="status" className="m-0">
        {outcome ?? 'Finishing sign-in…'}
      </p>
    </main>
  );
}
