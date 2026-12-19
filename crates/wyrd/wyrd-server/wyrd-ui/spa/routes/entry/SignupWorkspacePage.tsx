/** Complete workspace creation (`/signup/workspace`) using the initiating browser's live proof. */
import { useEffect, useRef, useState, type FormEvent } from 'react';
import { useQuery } from '@tanstack/react-query';
import {
  PROBLEMS,
  PROVIDERS,
  auth,
  emailError,
  passwordError,
  refusal,
  slugError,
  slugify,
  turnstile,
  verifySignup,
  type AuthAnswer,
} from '$lib/onboarding';
import { CheckEmail, Done, Entry, EntryLink, Links, NOTE, WIDE_PRIMARY } from '../../components/EntryLayout';
import { Button, Field, Input, PasswordInput } from '../../components/primitives';
import { SpaHttpError, type ShownProblem } from '../../lib/problems';
import { methodsQueryOptions } from '../../lib/queries';

export default function SignupWorkspacePage() {
  const methodsQuery = useQuery(methodsQueryOptions(null));
  const mail = methodsQuery.data?.local_signup ?? false;
  const challenge = methodsQuery.data?.signup_challenge_site_key ?? null;
  const loadProblem = methodsQuery.error instanceof SpaHttpError ? methodsQuery.error.problem : null;

  const [method, setMethod] = useState<string | null>(null);
  const [issue, setIssue] = useState<ShownProblem | null>(null);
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
  const ended = issue === PROBLEMS.disabled || issue === PROBLEMS.limit || issue === PROBLEMS.expired || issue === PROBLEMS.contactNoMail;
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
    void auth('/auth/signup/proof').then((answer) => {
      if (gone) return;
      if (answer.status === 200 && typeof answer.body?.method === 'string') setMethod(answer.body.method);
      else setIssue(answer.status === 401 ? PROBLEMS.expired : refusal(answer));
    });
    return () => {
      gone = true;
    };
  }, []);

  useEffect(() => {
    const element = challengeBox.current;
    if (!element || !challenge) return;
    let gone = false;
    const clear = () => setChallengeToken('');
    turnstile()
      .then((api) => {
        if (gone) return;
        widget.current = api.render(element, {
          sitekey: challenge,
          action: 'signup',
          callback: setChallengeToken,
          'expired-callback': clear,
          'error-callback': clear,
        });
      })
      .catch(() => {});
    return () => {
      gone = true;
      const rendered = widget.current;
      widget.current = undefined;
      clear();
      if (rendered !== undefined) void turnstile().then((api) => api.remove(rendered));
    };
  }, [challenge, formShown]);

  function completionRefusal(answer: AuthAnswer): ShownProblem {
    const details = (answer.body?.details ?? {}) as { reason?: string; field?: string; tenant?: string };
    if (answer.status === 409) {
      if (details.reason === 'contact_required') return mail ? PROBLEMS.contact : PROBLEMS.contactNoMail;
      if (details.reason === 'workspace_created') return PROBLEMS.created;
      if (details.field === 'slug' && details.tenant) setSlug(details.tenant);
      return PROBLEMS.taken;
    }
    return refusal(answer, {
      WYRD_AUTH_403_SIGNUP_WORKSPACE_LIMIT: PROBLEMS.limit,
      WYRD_AUTH_403_SIGNUP_CHALLENGE: PROBLEMS.challenge,
      WYRD_AUTH_403_METHOD_UNAVAILABLE: PROBLEMS.disabled,
      WYRD_AUTH_401_INVALID_TOKEN: PROBLEMS.disabled,
      WYRD_AUTH_400_INVALID_STATE: PROBLEMS.expired,
    });
  }

  async function create(event: FormEvent) {
    event.preventDefault();
    setChecked(true);
    const first = !name.trim()
      ? 'display-name'
      : slugError(slug)
        ? 'slug'
        : local && !username.trim()
          ? 'username'
          : local && passwordError(password)
            ? 'password'
            : '';
    if (first) return document.getElementById(first)?.focus();
    setIssue(null);
    setPhase('creating');
    const answer = await auth('/auth/signup/complete', {
      slug,
      display_name: name.trim(),
      ...(local ? { local_credentials: { username: username.trim(), password } } : {}),
      ...(challengeToken ? { challenge_token: challengeToken } : {}),
    });
    if (answer.status !== 200) {
      const rendered = widget.current;
      if (rendered !== undefined) {
        setChallengeToken('');
        (await turnstile()).reset(rendered);
      }
      setIssue(completionRefusal(answer));
      setPhase('idle');
      return;
    }
    setPhase('created');
    window.location.assign(`/t/${encodeURIComponent(String(answer.body?.tenant ?? slug))}`);
  }

  async function sendContact(event: FormEvent) {
    event.preventDefault();
    if (emailError(contactEmail)) return document.getElementById('contact-email')?.focus();
    const answer = await auth('/auth/signup', { method: 'email', email: contactEmail.trim() });
    if (answer.status === 202) setContactSent(true);
    else setIssue(refusal(answer));
  }

  async function contactVerified(proof: string) {
    const refused = await verifySignup(proof);
    setIssue(refused);
    if (!refused) setContactProven(true);
  }

  return (
    <Entry heading="Name your workspace" issue={issue ?? loadProblem}>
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
                  <Input
                    className="h-9"
                    type="email"
                    autoComplete="email"
                    value={contactEmail}
                    onChange={(event) => setContactEmail(event.currentTarget.value)}
                  />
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
                  Workspace URL <code className="font-mono text-[var(--text)]">/t/{slug || '<slug>'}</code>. 3–63 characters: lowercase letters, digits and hyphens.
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
                <Field id="password" label="Your password" hint="15 to 128 characters." error={pwError || undefined}>
                  <PasswordInput
                    name="password"
                    required
                    autoComplete="new-password"
                    readOnly={busy}
                    value={password}
                    onChange={(event) => setPassword(event.currentTarget.value)}
                  />
                </Field>
              </>
            )}
            {challenge && <div ref={challengeBox} data-testid="turnstile" />}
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
