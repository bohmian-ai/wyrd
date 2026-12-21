/** Complete workspace creation (`/signup/workspace`) using the initiating browser's live proof. */
import { useEffect, useRef, useState, type FormEvent } from 'react';
import { useQuery } from '@tanstack/react-query';
import {
  PROBLEMS,
  PROVIDERS,
  completeWorkspaceSignup,
  emailError,
  isProblem,
  passwordError,
  slugError,
  slugify,
  startEmailSignup,
  turnstile,
  verifySignup,
} from '@spa/lib/onboarding';
import { CheckEmail, Done, Entry, EntryLink, Links, NOTE, WIDE_PRIMARY } from '@spa/components/onboarding';
import { PasswordInput } from '@spa/components/settings/controls';
import { Button, Field, Input } from '@spa/components/ui/core';
import { SpaHttpError, type ShownProblem } from '@spa/lib/problems';
import { methodsQueryOptions, signupProofQueryOptions } from '@spa/lib/queries';

export default function SignupWorkspacePage() {
  const methodsQuery = useQuery(methodsQueryOptions(null));
  const proofQuery = useQuery(signupProofQueryOptions());
  const mail = methodsQuery.data?.local_signup ?? false;
  const challenge = methodsQuery.data?.signup_challenge_site_key ?? null;
  const loadProblem =
    methodsQuery.error instanceof SpaHttpError
      ? methodsQuery.error.problem
      : proofQuery.error instanceof SpaHttpError
        ? proofQuery.error.problem
        : null;

  const method = proofQuery.data?.method ?? null;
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
  const takenSlug = isProblem(issue, PROBLEMS.taken);
  const signIn = isProblem(issue, PROBLEMS.disabled) || isProblem(issue, PROBLEMS.limit);
  const nameError = checked && !name.trim() ? 'Enter a workspace name.' : '';
  const slugProblem = checked ? slugError(slug) : '';
  const userError = local && checked && !username.trim() ? 'Enter a username.' : '';
  const pwError = local && checked ? passwordError(password) : '';
  const contactError = contactSent || !contactEmail ? '' : emailError(contactEmail);
  const busy = phase !== 'idle';
  const effectiveIssue = issue ?? loadProblem;
  const ended =
    isProblem(effectiveIssue, PROBLEMS.disabled) ||
    isProblem(effectiveIssue, PROBLEMS.limit) ||
    isProblem(effectiveIssue, PROBLEMS.expired) ||
    isProblem(effectiveIssue, PROBLEMS.contactNoMail) ||
    (proofQuery.error instanceof SpaHttpError && proofQuery.error.status === 401);
  const formShown = !ended && method !== null;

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
    const result = await completeWorkspaceSignup(
      {
        slug,
        displayName: name,
        localCredentials: local ? { username, password } : undefined,
        challengeToken: challengeToken || undefined,
      },
      mail,
    );
    if ('problem' in result) {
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
    window.location.assign(`/t/${encodeURIComponent(result.tenant)}`);
  }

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
    <Entry
      heading="Name your workspace"
      issue={effectiveIssue}
      recovery={
        !ended && (methodsQuery.isError || proofQuery.isError) ? (
          <Button
            type="button"
            size="md"
            className="w-full"
            onClick={() => {
              if (methodsQuery.isError) void methodsQuery.refetch();
              if (proofQuery.isError) void proofQuery.refetch();
            }}
          >
            Retry
          </Button>
        ) : undefined
      }
    >
      {ended ? (
        <a className={WIDE_PRIMARY} href={signIn ? '/' : '/signup'}>
          {signIn ? 'Sign in to an existing workspace' : 'Start again'}
        </a>
      ) : methodsQuery.isError || proofQuery.isError ? null : !method ? (
        <p role="status" aria-busy="true" className={NOTE}>
          Checking this browser’s sign-in…
        </p>
      ) : (
        <>
          {isProblem(issue, PROBLEMS.contact) &&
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
