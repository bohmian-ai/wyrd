/**
 * Password reset page (`/t/$tenantKey/reset`).
 * Supports mailed reset codes (generic 202 response) and direct single-use
 * code entry without mail. Never automatically signs the user in.
 */
import { useState, type FormEvent } from 'react';
import { useParams } from '@tanstack/react-router';
import { useQuery } from '@tanstack/react-query';
import { PROBLEMS, passwordError, refusal } from '$lib/onboarding';
import { Done, Entry, EntryLink, Links, Or } from '~/components/onboarding';
import { PasswordInput } from '~/components/settings/controls';
import { Button, Field, Input } from '~/components/ui/core';
import { SpaHttpError, type ShownProblem } from '../../lib/problems';
import { methodsQueryOptions } from '../../lib/queries';
import { isValidTenantKey, sameOriginJson, type SessionController } from '../../lib/session';

export default function ResetPage({ controller }: { controller: SessionController }) {
  const { tenantKey } = useParams({ strict: false }) as { tenantKey: string };
  const validTenant = isValidTenantKey(tenantKey);
  const base = `/t/${encodeURIComponent(tenantKey)}`;
  const methodsQuery = useQuery({ ...methodsQueryOptions(tenantKey), enabled: validTenant });

  const [username, setUsername] = useState('');
  const [sent, setSent] = useState<string | null>(null);
  const [resetCode, setResetCode] = useState('');
  const [password, setPassword] = useState('');
  const [checked, setChecked] = useState(false);
  const [requesting, setRequesting] = useState(false);
  const [setting, setSetting] = useState(false);
  const [issue, setIssue] = useState<ShownProblem | null>(null);

  const methods = methodsQuery.data;
  const loadProblem = methodsQuery.error instanceof SpaHttpError
    ? methodsQuery.error.problem
    : methods && !methods.password
      ? PROBLEMS.resetOff
      : null;
  const pwError = checked ? passwordError(password) : '';

  async function requestCode(event: FormEvent) {
    event.preventDefault();
    const trimmed = username.trim();
    if (!trimmed) return;
    setRequesting(true);
    setIssue(null);
    try {
      await sameOriginJson<unknown>('/auth/browser/password/reset/request', {
        method: 'POST',
        body: { tenant: tenantKey, username: trimmed },
      });
      setSent(trimmed);
    } catch (cause) {
      if (cause instanceof SpaHttpError) {
        setIssue(
          refusal(
            { status: cause.status, body: cause.problem },
            { WYRD_AUTH_403_METHOD_UNAVAILABLE: PROBLEMS.resetOff },
          ),
        );
      } else {
        setIssue(PROBLEMS.unavailable);
      }
    } finally {
      setRequesting(false);
    }
  }

  async function redeemCode(event: FormEvent) {
    event.preventDefault();
    setChecked(true);
    if (passwordError(password)) {
      document.getElementById('new-password')?.focus();
      return;
    }
    setSetting(true);
    setIssue(null);
    try {
      await sameOriginJson<unknown>('/auth/browser/password/reset', {
        method: 'POST',
        body: { tenant: tenantKey, reset_code: resetCode.trim(), new_password: password },
      });
      controller.broadcast(tenantKey, 'password-changed');
      window.location.assign(`${base}/login?reset=done`);
    } catch (cause) {
      setSetting(false);
      if (cause instanceof SpaHttpError) {
        setIssue(
          refusal(
            { status: cause.status, body: cause.problem },
            { WYRD_AUTH_401_ONE_TIME_CODE_INVALID: PROBLEMS.resetCode, WYRD_AUTH_403_METHOD_UNAVAILABLE: PROBLEMS.resetOff },
          ),
        );
      } else {
        setIssue(PROBLEMS.unavailable);
      }
    }
  }

  return (
    <Entry
      heading={`Reset your ${tenantKey} password`}
      eyebrow={`tenant · ${tenantKey}`}
      issue={issue ?? loadProblem}
      recovery={
        methodsQuery.isError ? (
          <Button type="button" size="md" className="w-full" onClick={() => void methodsQuery.refetch()}>
            Retry
          </Button>
        ) : undefined
      }
    >
      {methodsQuery.isPending ? (
        <p role="status" aria-busy="true" className="m-0 text-[12.5px] text-[var(--muted)]">
          Checking available reset methods…
        </p>
      ) : methodsQuery.isError ? null : methods?.password && (
        <>
          {methods.password_reset && (
            <>
              {sent ? (
                <Done>
                  If {tenantKey} has a password account named <b className="text-[var(--text)]">{sent}</b> with a verified recovery email, a code is on its way there. It works once, for fifteen minutes.
                </Done>
              ) : (
                <form onSubmit={requestCode} className="grid gap-3">
                  <Field label="Username" hint="We email a reset code to your verified recovery email.">
                    <Input
                      className="h-9"
                      name="username"
                      required
                      autoComplete="username"
                      value={username}
                      onChange={(event) => setUsername(event.currentTarget.value)}
                    />
                  </Field>
                  <Button type="submit" size="md" className="w-full" disabled={requesting}>
                    {requesting ? 'Requesting…' : 'Email me a code'}
                  </Button>
                </form>
              )}
              <Or>then</Or>
            </>
          )}
          <form onSubmit={redeemCode} className="grid gap-3" noValidate>
            <Field
              label="Reset code"
              hint={
                methods.password_reset
                  ? 'Paste the code from the email, or one an administrator gave you. It works once, for fifteen minutes.'
                  : 'Ask a tenant administrator for a reset code. It works once, for fifteen minutes.'
              }
            >
              <Input
                className="h-9 font-mono"
                type="password"
                name="resetCode"
                required
                autoComplete="off"
                readOnly={setting}
                value={resetCode}
                onChange={(event) => setResetCode(event.currentTarget.value)}
              />
            </Field>
            <Field
              id="new-password"
              label="New password"
              hint="15 to 128 characters. Setting it signs you out everywhere and ends CLI sign-ins; API keys keep working."
              error={pwError || undefined}
            >
              <PasswordInput
                name="newPassword"
                required
                autoComplete="new-password"
                readOnly={setting}
                value={password}
                onChange={(event) => setPassword(event.currentTarget.value)}
              />
            </Field>
            <Button type="submit" variant="primary" size="md" className="w-full" disabled={setting} aria-busy={setting || undefined}>
              {setting ? 'Setting password…' : 'Set password'}
            </Button>
          </form>
        </>
      )}
      <Links>
        <EntryLink href={`${base}/login`}>Back to sign-in</EntryLink>
      </Links>
    </Entry>
  );
}
