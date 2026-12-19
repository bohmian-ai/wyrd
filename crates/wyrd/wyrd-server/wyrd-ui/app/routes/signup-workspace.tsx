import { useEffect, useRef, useState, type FormEvent } from 'react';
import { redirect, useLoaderData, type LoaderFunctionArgs } from 'react-router';
import {
  PROBLEMS,
  PROVIDERS,
  completeWorkspaceSignup,
  emailError,
  passwordError,
  readSignupProof,
  slugError,
  slugify,
  startEmailSignup,
  turnstile,
  verifySignup,
} from '$lib/onboarding';
import { browserSessions } from '$lib/server/auth/browser-sessions';
import { localAuthEnabled } from '$lib/server/development';
import { safeProblem } from '$lib/server/problem';
import { CheckEmail, Done, Entry, EntryLink, Links, NOTE, WIDE_PRIMARY } from '~/components/onboarding';
import type { ShownProblem } from '~/components/observe/Console';
import { PasswordInput } from '~/components/settings/parts';
import { Button, Field, Input } from '~/components/ui/primitives';
import { isHttpError } from '$lib/server/http';

export const meta = () => [{ title: 'Name your workspace · Wyrd' }];

/**
 * Whether the deployment can mail a proof, for the contact branch of a
 * provider signup, and the configured challenge's public site key.
 */
export async function loader({ request }: LoaderFunctionArgs) {
  if (localAuthEnabled()) return redirect('/');
  try {
    const methods = await browserSessions.methods(null, new URL(request.url));
    return { mail: methods.local_signup, challenge: methods.signup_challenge_site_key ?? null, problem: null as ShownProblem | null };
  } catch (cause) {
    if (!isHttpError(cause)) throw cause;
    return { mail: false, challenge: null as string | null, problem: safeProblem(cause) as ShownProblem | null };
  }
}

/**
 * Name the workspace this browser's live proof creates. GET /auth/signup/proof
 * says how the proof was made: a mailbox proof chooses the first
 * administrator's username and password, a provider proof signs in with that
 * provider and sets none. A configured challenge renders Cloudflare's
 * Turnstile widget, whose single-use token completion sends.
 */
export default function SignupWorkspace() {
  const data = useLoaderData<typeof loader>();
  const [method, setMethod] = useState<string | null>(null);
  const [issue, setIssue] = useState<ShownProblem | null>(data.problem);
  const [name, setName] = useState('');
  const [slug, setSlug] = useState('');
  const [suggested, setSuggested] = useState(true);
  const [checked, setChecked] = useState(false);
  const [phase, setPhase] = useState<'idle' | 'creating' | 'created'>('idle');
  const [username, setUsername] = useState('');
  const [password, setPassword] = useState('');
  const [contactEmail, setContactEmail] = useState('');
  const [contactSent, setContactSent] = useState(false);
  const [contactProven, setContactProven] = useState(false);
  const [challengeToken, setChallengeToken] = useState('');
  const challengeBox = useRef<HTMLDivElement>(null);
  const widget = useRef<string | undefined>(undefined);

  const local = method === 'email';
  const takenSlug = issue === PROBLEMS.taken;
  // A refusal that ends this attempt leaves nothing to submit.
  const ended = issue === PROBLEMS.disabled || issue === PROBLEMS.limit || issue === PROBLEMS.expired || issue === PROBLEMS.contactNoMail;
  // Past the limit or with signup off, an existing workspace is the way on; otherwise a fresh proof.
  const signIn = issue === PROBLEMS.disabled || issue === PROBLEMS.limit;
  const nameError = checked && !name.trim() ? 'Enter a workspace name.' : '';
  const slugProblem = checked ? slugError(slug) : '';
  const userError = local && checked && !username.trim() ? 'Enter a username.' : '';
  const pwError = local && checked ? passwordError(password) : '';
  const contactError = contactSent || !contactEmail ? '' : emailError(contactEmail);
  const busy = phase !== 'idle';
  const formShown = !ended && method !== null;

  useEffect(() => {
    let gone = false;
    void readSignupProof().then((result) => {
      if (gone) return;
      if ('method' in result) setMethod(result.method);
      else setIssue(result.problem);
    });
    return () => {
      gone = true;
    };
  }, []);

  // Render the Turnstile widget once the form is on the page; its token is single-use.
  useEffect(() => {
    const element = challengeBox.current;
    if (!element || !data.challenge) return;
    let gone = false;
    const clear = () => setChallengeToken('');
    turnstile()
      .then((api) => {
        if (gone) return;
        widget.current = api.render(element, { sitekey: data.challenge, action: 'signup', callback: setChallengeToken, 'expired-callback': clear, 'error-callback': clear });
      })
      // An unloadable widget leaves no token; Rust refuses the completion as a failed challenge.
      .catch(() => {});
    return () => {
      gone = true;
      const rendered = widget.current;
      widget.current = undefined;
      clear();
      if (rendered !== undefined) void turnstile().then((api) => api.remove(rendered));
    };
  }, [data.challenge, formShown]);

  async function create(event: FormEvent) {
    event.preventDefault();
    setChecked(true);
    const first = !name.trim() ? 'display-name' : slugError(slug) ? 'slug' : local && !username.trim() ? 'username' : local && passwordError(password) ? 'password' : '';
    if (first) return document.getElementById(first)?.focus();
    setIssue(null);
    setPhase('creating');
    const result = await completeWorkspaceSignup(
      {
        slug,
        displayName: name,
        localCredentials: local ? { username, password } : undefined,
        challengeToken: challengeToken || undefined,
      },
      data.mail,
    );
    if ('problem' in result) {
      // Siteverify spent the token; the widget issues a fresh one. It resets before a refusal that ends the attempt removes it.
      const rendered = widget.current;
      if (rendered !== undefined) {
        setChallengeToken('');
        (await turnstile()).reset(rendered);
      }
      if (result.resumeSlug) setSlug(result.resumeSlug);
      setIssue(result.problem);
      setPhase('idle');
      return;
    }
    setPhase('created');
    // A repeated completion answers without a session; the workspace then asks its creator to sign in.
    location.assign(`/t/${encodeURIComponent(result.tenant)}`);
  }

  // The provider attempt's completion cookie binds this mailbox to it.
  async function sendContact(event: FormEvent) {
    event.preventDefault();
    if (emailError(contactEmail)) return document.getElementById('contact-email')?.focus();
    const failed = await startEmailSignup(contactEmail);
    if (!failed) setContactSent(true);
    else setIssue(failed);
  }

  async function contactVerified(proof: string) {
    const refused = await verifySignup(proof);
    setIssue(refused);
    if (!refused) setContactProven(true);
  }

  return (
    <Entry heading="Name your workspace" issue={issue}>
      {ended ? (
        <a className={WIDE_PRIMARY} href={signIn ? '/' : '/signup'}>
          {signIn ? 'Sign in to an existing workspace' : 'Start again'}
        </a>
      ) : !method ? (
        <p role="status" aria-busy="true" className={NOTE}>
          Checking this browser’s sign-in…
        </p>
      ) : (
        <>
          {issue === PROBLEMS.contact &&
            (contactSent ? (
              <CheckEmail address={contactEmail.trim()} onVerify={contactVerified} />
            ) : (
              <form className="grid gap-3" noValidate onSubmit={sendContact}>
                <Field id="contact-email" label="Email to confirm" error={contactError || undefined}>
                  <Input className="h-9" type="email" autoComplete="email" value={contactEmail} onChange={(event) => setContactEmail(event.currentTarget.value)} />
                </Field>
                <Button type="submit" size="md" className="w-full">
                  Send a link
                </Button>
              </form>
            ))}
          {contactProven && <Done>Email confirmed. Create the workspace again.</Done>}
          <p className={NOTE} data-testid="identity">
            {local ? 'Email confirmed in this browser. Choose the username and password you will sign in with.' : `Signed in with ${PROVIDERS[method] ?? method}.`}
          </p>
          <form className="grid gap-3" noValidate onSubmit={create}>
            <Field id="display-name" label="Workspace name" error={nameError || undefined}>
              <Input
                className="h-9"
                name="display_name"
                required
                maxLength={128}
                autoComplete="organization"
                readOnly={busy}
                value={name}
                onChange={(event) => {
                  setName(event.currentTarget.value);
                  if (suggested) setSlug(slugify(event.currentTarget.value));
                }}
              />
            </Field>
            <Field
              id="slug"
              label="URL slug"
              hint={
                <>
                  Workspace URL <code className="font-mono text-[var(--text)]">/t/{slug || '<slug>'}</code>. 3–63 characters: lowercase letters, digits and hyphens, starting and ending with a letter
                  or digit.
                </>
              }
              error={slugProblem || (takenSlug ? `/t/${slug} belongs to another workspace.` : undefined)}
            >
              <Input
                className="h-9 font-mono"
                name="slug"
                required
                minLength={3}
                maxLength={63}
                autoComplete="off"
                autoCapitalize="none"
                spellCheck={false}
                readOnly={busy}
                value={slug}
                onChange={(event) => {
                  setSlug(event.currentTarget.value);
                  setSuggested(false);
                  setChecked(true);
                  if (takenSlug) setIssue(null);
                }}
              />
            </Field>
            {local && (
              <>
                <Field id="username" label="Your username" error={userError || undefined}>
                  <Input
                    className="h-9"
                    name="username"
                    required
                    autoComplete="username"
                    autoCapitalize="none"
                    spellCheck={false}
                    readOnly={busy}
                    value={username}
                    onChange={(event) => setUsername(event.currentTarget.value)}
                  />
                </Field>
                <Field id="password" label="Your password" hint="15 to 128 characters. You sign in to this workspace with this username and password." error={pwError || undefined}>
                  <PasswordInput name="password" required autoComplete="new-password" readOnly={busy} value={password} onChange={(event) => setPassword(event.currentTarget.value)} />
                </Field>
              </>
            )}
            {data.challenge && <div ref={challengeBox} data-testid="turnstile" />}
            <Button type="submit" variant="primary" size="md" className="w-full" disabled={busy} aria-busy={phase === 'creating' || undefined}>
              {phase === 'creating' ? 'Creating workspace…' : 'Create workspace'}
            </Button>
          </form>
          <div aria-live="polite">
            {phase === 'created' && (
              <Done>
                Workspace created. Opening <code className="font-mono text-[var(--text)]">/t/{slug}</code>…
              </Done>
            )}
          </div>
          <Links label="Existing workspace">
            <EntryLink href="/">Already have a workspace? Sign in</EntryLink>
          </Links>
        </>
      )}
    </Entry>
  );
}
