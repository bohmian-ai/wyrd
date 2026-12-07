import { useState, type FormEvent } from 'react';
import { Form, redirect, useActionData, useLoaderData, useNavigation, type ActionFunctionArgs, type LoaderFunctionArgs } from 'react-router';
import { PROBLEMS, passwordError, refusal } from '$lib/onboarding';
import { browserSessions } from '$lib/server/auth/browser-sessions';
import { reject } from '$lib/server/auth/session';
import { localAuthEnabled } from '$lib/server/development';
import { field } from '$lib/server/form';
import { safeProblem, type WyrdProblem } from '$lib/server/problem';
import { Done, Entry, EntryLink, Links, Or } from '~/components/onboarding';
import type { ShownProblem } from '~/components/observe/Console';
import { PasswordInput } from '~/components/settings/parts';
import { Button, Field, Input } from '~/components/ui/primitives';
import { publicAction } from '~/server/session';
import { isHttpError } from '~/server/shims/sveltekit';

export const meta = ({ params }: { params: { tenantKey?: string } }) => [{ title: `Reset password · ${params.tenantKey ?? ''} · Wyrd` }];

/**
 * A password workspace offers reset; with a mail relay it also mails a code
 * to the account's verified recovery email, else only a pasted code works.
 */
export async function loader({ params, request }: LoaderFunctionArgs) {
  if (localAuthEnabled()) return redirect('/');
  const tenantKey = params.tenantKey ?? '';
  try {
    const methods = await browserSessions.methods(tenantKey, new URL(request.url));
    return { tenantKey, password: methods.password, mail: methods.password_reset, problem: (methods.password ? null : PROBLEMS.resetOff) as ShownProblem | null };
  } catch (cause) {
    if (!isHttpError(cause)) throw cause;
    return { tenantKey, password: false, mail: false, problem: safeProblem(cause) as ShownProblem | null };
  }
}

type Acted = { problem?: WyrdProblem; sent?: string };

/**
 * `intent=request` mails a reset code; Rust answers every username the same.
 * Otherwise the code is redeemed: the Rust server consumes it, sets the new
 * password and ends every local session; nobody is signed in.
 */
export async function action({ params, request }: ActionFunctionArgs) {
  const tenantKey = params.tenantKey ?? '';
  return publicAction(request, async (form, url) => {
    if (localAuthEnabled()) reject('denied');
    if (form.get('intent') === 'request') {
      const username = field(form, 'username', 256).trim();
      await browserSessions.requestReset(tenantKey, username, url);
      return { sent: username };
    }
    await browserSessions.resetPassword(tenantKey, field(form, 'resetCode', 256).trim(), field(form, 'newPassword'), url);
    return redirect(`/t/${encodeURIComponent(tenantKey)}/login?reset=done`);
  });
}

/** The reset refusals this page explains in its own words; a throttle keeps its wait. */
const worded = (problem: WyrdProblem) =>
  refusal({ status: problem.status, body: problem }, { WYRD_AUTH_401_ONE_TIME_CODE_INVALID: PROBLEMS.resetCode, WYRD_AUTH_403_METHOD_UNAVAILABLE: PROBLEMS.resetOff });

export default function TenantReset() {
  const data = useLoaderData<typeof loader>();
  const acted = useActionData<typeof action>() as Acted | undefined;
  const navigation = useNavigation();
  const setting = navigation.state !== 'idle' && navigation.formData?.get('intent') === 'reset';
  const [password, setPassword] = useState('');
  const [checked, setChecked] = useState(false);
  const pwError = checked ? passwordError(password) : '';
  const tenant = data.tenantKey;

  /** Check the new password before posting it. */
  function redeem(event: FormEvent) {
    setChecked(true);
    if (!passwordError(password)) return;
    event.preventDefault();
    document.getElementById('new-password')?.focus();
  }

  return (
    <Entry heading={`Reset your ${tenant} password`} eyebrow={`tenant · ${tenant}`} issue={acted?.problem ? worded(acted.problem) : data.problem}>
      {data.password && (
        <>
          {data.mail && (
            <>
              {acted?.sent ? (
                <Done>
                  If {tenant} has a password account named <b className="text-[var(--text)]">{acted.sent}</b> with a verified recovery email, a code is on its way there. It works once, for fifteen
                  minutes.
                </Done>
              ) : (
                <Form method="post" className="grid gap-3">
                  <Field label="Username" hint="We email a reset code to your verified recovery email.">
                    <Input className="h-9" name="username" required autoComplete="username" />
                  </Field>
                  <Button type="submit" name="intent" value="request" size="md" className="w-full" disabled={navigation.state !== 'idle'}>
                    Email me a code
                  </Button>
                </Form>
              )}
              <Or>then</Or>
            </>
          )}
          <Form method="post" className="grid gap-3" onSubmit={redeem}>
            <Field
              label="Reset code"
              hint={`${data.mail ? 'Paste the code from the email, or one an administrator gave you.' : 'Ask a tenant administrator for a reset code.'} It works once, for fifteen minutes.`}
            >
              <Input className="h-9 font-mono" type="password" name="resetCode" required autoComplete="off" readOnly={setting} />
            </Field>
            <Field id="new-password" label="New password" hint="15 to 128 characters. Setting it signs you out everywhere and ends CLI sign-ins; API keys keep working." error={pwError || undefined}>
              <PasswordInput name="newPassword" required autoComplete="new-password" readOnly={setting} value={password} onChange={(event) => setPassword(event.currentTarget.value)} />
            </Field>
            <Button type="submit" name="intent" value="reset" variant="primary" size="md" className="w-full" disabled={setting} aria-busy={setting || undefined}>
              {setting ? 'Setting password…' : 'Set password'}
            </Button>
          </Form>
        </>
      )}
      <Links>
        <EntryLink href={`/t/${encodeURIComponent(tenant)}/login`}>Back to sign-in</EntryLink>
      </Links>
    </Entry>
  );
}
