import { useEffect, useRef, useState, type FormEvent } from 'react';
import { useFetcher, useLoaderData, useRevalidator, type ActionFunctionArgs, type LoaderFunctionArgs } from 'react-router';
import { Copy } from 'lucide-react';
import { worded } from '$lib/platform-copy';
import { reject } from '$lib/server/auth/session';
import { field } from '$lib/server/form';
import { Crumbs } from '~/components/Crumbs';
import { ConsoleProblem, Outcome, useConsoleChange, type Acted } from '~/components/platform/console';
import { BODY, MONO } from '~/components/repositories/parts';
import { Pill, ROWS, Row } from '~/components/settings/parts';
import { Button, Field, Input, PageHeader, Section } from '~/components/ui/primitives';
import { consoleIntents, consoleRead } from '~/server/platform';

/** A shared provider as `GET /platform/social/providers` reads it, never with its secret. */
type ProviderView = {
  provider: 'google' | 'github';
  client_id: string | null;
  revision: number | null;
  state: 'untested' | 'tested' | 'enabled' | null;
  callback_url: string;
  registration_instructions: string;
};

/** What a provider action answers; a begun test names the provider URL its pop-up opens. */
type ProviderActed = Acted & { test?: { provider: ProviderView['provider']; revision: number; authorization_url: string } };

const NAMES = { google: 'Google', github: 'GitHub' } as const;

/** The provider a form names, refusing any other. */
function provider(form: FormData): keyof typeof NAMES {
  const value = field(form, 'provider', 16);
  if (value !== 'google' && value !== 'github') reject('validation');
  return value;
}

export function loader(args: LoaderFunctionArgs) {
  return consoleRead(args, (session) => session.json<{ providers: ProviderView[] }>('GET', '/social/providers'));
}

export function action(args: ActionFunctionArgs) {
  return consoleIntents<ProviderActed>(args, {
    /** Store a client as the provider's new untested revision; Rust seals the secret and demands fresh proof. */
    async save(form, session) {
      const [name, clientId, secret] = [provider(form), field(form, 'client_id', 512).trim(), field(form, 'client_secret', 2048)];
      const view = await session.json<ProviderView>('PUT', `/social/providers/${name}`, { client_id: clientId, client_secret: secret });
      return { notice: `${NAMES[name]} revision ${view.revision} saved. It is untested and not offered.` };
    },
    /** Begin a real provider sign-in that tests exactly the revision the page showed. */
    async test(form, session) {
      const [name, revision] = [provider(form), Number(field(form, 'revision', 20))];
      const { authorization_url } = await session.json<{ authorization_url: string }>('POST', `/social/providers/${name}/test`, { expected_revision: revision });
      return { test: { provider: name, revision, authorization_url } };
    },
    /** Offer or withdraw the tested revision the page showed; Rust demands fresh proof. */
    async enabled(form, session) {
      const [name, revision, enabled] = [provider(form), Number(field(form, 'revision', 20)), field(form, 'enabled', 8) === 'true'];
      await session.change('PUT', `/social/providers/${name}/enabled`, { enabled, expected_revision: revision });
      return { notice: `${NAMES[name]} is ${enabled ? 'offered on sign-in and signup pages' : 'no longer offered'}.` };
    },
  });
}

const STATES = {
  untested: { tone: 'warn', label: 'Untested' },
  tested: { tone: 'info', label: 'Tested · off' },
  enabled: { tone: 'ok', label: 'On' },
} as const;

/** A test's pop-up, opened by the click, and the revision it tests. */
type Running = { name: ProviderView['provider']; revision: number; popup: Window | null };

/**
 * Console → Sign-in providers: the Google and GitHub clients every workspace
 * shares. A saved client is an untested revision; a real sign-in in a pop-up
 * tests it, and only a tested revision can be offered.
 */
export default function PlatformProviders() {
  const { providers } = useLoaderData<typeof loader>();
  const { fetcher, guard, acted, round, busy } = useConsoleChange<ProviderActed>();
  const test = useFetcher<ProviderActed>();
  const revalidator = useRevalidator();
  /** The provider whose client form is open; an unconfigured provider always shows it. */
  const [replacing, setReplacing] = useState<string | null>(null);
  const [copied, setCopied] = useState<string | null>(null);
  const [testing, setTesting] = useState<string | null>(null);
  const [tested, setTested] = useState('');
  const running = useRef<Running | null>(null);
  const latest = useRef(providers);
  latest.current = providers;
  const mounted = useRef(true);
  useEffect(() => () => void (mounted.current = false), []);

  // A newer form result replaces a finished test's notice; only a saved change closes the replacement form.
  useEffect(() => {
    if (!acted) return;
    setTested('');
    if ('done' in acted && acted.done) setReplacing(null);
  }, [acted]);

  /** Open the test's pop-up while the click still allows it; the action then names where it goes. */
  const begin = (event: FormEvent<HTMLFormElement>) => {
    const form = new FormData(event.currentTarget);
    const name = form.get('provider') as ProviderView['provider'];
    running.current = { name, revision: Number(form.get('revision')), popup: window.open('', `wyrd-provider-test-${name}`, 'popup,width=520,height=680') };
    setTesting(name);
    setTested('');
  };

  /**
   * Once the test has its provider URL, send the pop-up there and re-read
   * the providers until it closes. The result counts only while the provider
   * still shows the revision the test ran against.
   */
  useEffect(() => {
    const run = running.current;
    if (!run || test.state !== 'idle' || !test.data) return;
    running.current = null;
    const target = test.data.test?.authorization_url;
    const { name, revision, popup } = run;
    if (!target || !popup) {
      popup?.close();
      setTesting(null);
      return;
    }
    void (async () => {
      try {
        popup.location.assign(target);
        while (mounted.current) {
          // Read once more after the pop-up closes, so a sign-in that finished as it closed still counts.
          const closed = popup.closed;
          await new Promise((resolve) => setTimeout(resolve, 1000));
          await revalidator.revalidate();
          const view = latest.current.find((each) => each.provider === name);
          if (view?.revision !== revision) break;
          if (view.state !== 'untested') {
            setTested(`Signed in at ${NAMES[name]}. Revision ${revision} is tested${view.state === 'tested' ? '; enable it to offer it' : ''}.`);
            break;
          }
          if (closed) break;
        }
      } finally {
        popup.close();
        setTesting(null);
      }
    })();
  }, [test.state, test.data]);

  async function copy(name: string, url: string) {
    await navigator.clipboard.writeText(url);
    setCopied(name);
  }

  const problem = acted?.problem ? worded(acted.problem, 'conflict', 409) : null;
  const notice = tested || acted?.notice;
  return (
    <>
      <title>Sign-in providers · Platform admin · Wyrd</title>
      <Crumbs items={[{ label: 'Platform', href: '/platform/ui' }, { label: 'Sign-in providers' }]} />
      <PageHeader title="Sign-in providers" description="Google and GitHub sign-in, shared by every workspace on this deployment." />
      <div className={BODY}>
        {test.data?.problem && <ConsoleProblem issue={worded(test.data.problem, 'conflict', 409)} />}
        <Outcome acted={problem ? { problem } : { notice }} />
        {providers.map((p) => {
          const name = NAMES[p.provider];
          const state = p.state ? STATES[p.state] : ({ tone: 'off', label: 'Not set up' } as const);
          return (
            <Section
              key={p.provider}
              aria-label={name}
              data-testid={`provider-${p.provider}`}
              padded={false}
              title={
                <span className="flex items-center gap-2.5">
                  {name}
                  <span data-testid={`state-${p.provider}`}>
                    <Pill tone={state.tone} label={state.label} />
                  </span>
                </span>
              }
              actions={
                p.state && (
                  <>
                    <test.Form method="post" onSubmit={begin}>
                      <input type="hidden" name="intent" value="test" />
                      <input type="hidden" name="provider" value={p.provider} />
                      <input type="hidden" name="revision" value={p.revision ?? ''} />
                      <Button type="submit" disabled={testing !== null} aria-busy={testing === p.provider || undefined}>
                        {testing === p.provider ? `Signing in at ${name}…` : 'Test sign-in'}
                      </Button>
                    </test.Form>
                    <fetcher.Form method="post" onSubmit={guard(`${p.state === 'enabled' ? 'Turning off' : 'Turning on'} ${name}`)}>
                      <input type="hidden" name="intent" value="enabled" />
                      <input type="hidden" name="provider" value={p.provider} />
                      <input type="hidden" name="revision" value={p.revision ?? ''} />
                      <input type="hidden" name="enabled" value={String(p.state !== 'enabled')} />
                      <Button type="submit" variant={p.state === 'tested' ? 'primary' : 'default'} disabled={busy || p.state === 'untested'} aria-describedby={p.state === 'untested' ? `why-${p.provider}` : undefined}>
                        {p.state === 'enabled' ? 'Turn off' : 'Turn on'}
                      </Button>
                    </fetcher.Form>
                  </>
                )
              }
            >
              <div className={ROWS}>
                <Row title="Callback URL" detail={p.registration_instructions}>
                  <Input className="w-[340px] max-w-full font-mono text-[12px]" readOnly value={p.callback_url} aria-label={`${name} callback URL`} />
                  <Button onClick={() => void copy(p.provider, p.callback_url)}>
                    <Copy className="h-3.5 w-3.5" aria-hidden="true" />
                    {copied === p.provider ? 'Copied' : 'Copy'}
                  </Button>
                </Row>
                {p.client_id && replacing !== p.provider ? (
                  <Row title="Client" detail={<span id={`why-${p.provider}`}>{`Revision ${p.revision}${p.state === 'untested' ? `. Test revision ${p.revision} before turning it on.` : '.'}`}</span>}>
                    <span className={MONO}>{p.client_id}</span>
                    <Button onClick={() => setReplacing(p.provider)}>Replace</Button>
                  </Row>
                ) : (
                  // Keyed by the accepted answers, so a saved secret leaves the field.
                  <fetcher.Form key={round} method="post" className="flex flex-wrap items-end justify-between gap-4 px-4 py-3" onSubmit={guard(`Replacing the ${name} client`)}>
                    <input type="hidden" name="intent" value="save" />
                    <input type="hidden" name="provider" value={p.provider} />
                    <div className="grid w-full max-w-[480px] gap-3">
                      <Field label="Client ID">
                        <Input className="font-mono" name="client_id" required autoComplete="off" spellCheck={false} defaultValue={p.client_id ?? ''} />
                      </Field>
                      <Field
                        label="Client secret"
                        hint={p.client_id ? 'The stored secret is never shown. Saving starts a new untested revision.' : 'Stored sealed and never shown again. A saved client stays off until a real sign-in tests it.'}
                      >
                        <Input className="font-mono" name="client_secret" type="password" required autoComplete="off" />
                      </Field>
                    </div>
                    <div className="flex gap-2">
                      {p.client_id && (
                        <Button type="button" onClick={() => setReplacing(null)}>
                          Cancel
                        </Button>
                      )}
                      <Button type="submit" variant="primary" disabled={busy}>
                        Save client
                      </Button>
                    </div>
                  </fetcher.Form>
                )}
              </div>
            </Section>
          );
        })}
      </div>
    </>
  );
}
