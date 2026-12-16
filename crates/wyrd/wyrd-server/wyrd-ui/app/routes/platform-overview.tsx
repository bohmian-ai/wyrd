import { useState } from 'react';
import { Link, useLoaderData, type ActionFunctionArgs, type LoaderFunctionArgs } from 'react-router';
import { field } from '$lib/server/form';
import { Crumbs } from '~/components/Crumbs';
import { Outcome, useConsoleChange } from '~/components/platform/console';
import { BODY } from '~/components/repositories/parts';
import { ROWS, Row, STATS } from '~/components/settings/parts';
import { Button, Checkbox, Field, Input, MetricCard, PageHeader, Section } from '~/components/ui/primitives';
import { consoleAction, consoleRead } from '~/server/platform';

/** Rust's deployment login settings; the challenge secret is write-only and never read. */
type LoginSettings = {
  password_enabled: boolean;
  signup_enabled: boolean;
  signup_workspace_cap: number;
  signup_challenge: { site_key: string } | null;
};

/** `GET /platform/overview`: the deployment at a glance, counted by the server. */
type Overview = {
  active_workspaces: number;
  providers_enabled: number;
  providers_total: number;
  mail_relay_configured: boolean;
  login_settings: LoginSettings;
};

/**
 * The deployment at a glance in one read: active workspaces, the shared
 * sign-in providers and the mail relay, plus the login and signup settings
 * this page edits.
 */
export function loader(args: LoaderFunctionArgs) {
  return consoleRead(args, async (session) => {
    const overview = await session.json<Overview>('GET', '/overview');
    return {
      workspaces: overview.active_workspaces,
      providers: { enabled: overview.providers_enabled, total: overview.providers_total },
      relay: overview.mail_relay_configured,
      settings: overview.login_settings,
    };
  });
}

/** Replace the login settings; Rust demands fresh proof. A blank challenge secret keeps the stored one. */
export function action(args: ActionFunctionArgs) {
  return consoleAction(args, async (form, session) => {
    const secret = form.get('secret') ? field(form, 'secret', 1024) : undefined;
    await session.change('PUT', '/login-settings', {
      password_enabled: form.get('password_enabled') === 'on',
      signup_enabled: form.get('signup_enabled') === 'on',
      signup_workspace_cap: Number(field(form, 'signup_workspace_cap', 5)),
      signup_challenge: form.get('challenge') === 'on' ? { site_key: field(form, 'site_key', 512).trim(), ...(secret ? { secret } : {}) } : null,
    });
    return { notice: 'Login and signup settings saved.' };
  });
}

/** A metric tile that opens the page behind its figure. */
const TILE = 'rounded-[2px] no-underline focus-visible:outline-2 focus-visible:outline-offset-1 focus-visible:outline-[var(--declare)] [&>div]:hover:border-[var(--declare)]';

/** Console → Overview: the state of this deployment, and who may sign up and sign in. */
export default function PlatformOverview() {
  const data = useLoaderData<typeof loader>();
  const { fetcher, guard, acted, round, busy } = useConsoleChange();
  // Each switch starts from the stored settings and is the operator's after that.
  const [signup, setSignup] = useState(data.settings.signup_enabled);
  const [password, setPassword] = useState(data.settings.password_enabled);
  const [challenge, setChallenge] = useState(Boolean(data.settings.signup_challenge));
  return (
    <>
      <title>Overview · Platform admin · Wyrd</title>
      <Crumbs items={[{ label: 'Platform' }, { label: 'Overview' }]} />
      <PageHeader title="Overview" description="The state of this Wyrd deployment." />
      <div className={BODY}>
        <Outcome acted={acted} />
        <div className={STATS}>
          <Link className={TILE} to="/platform/ui/workspaces">
            <MetricCard label="Active workspaces" value={data.workspaces} />
          </Link>
          <Link className={TILE} to="/platform/ui/providers">
            <MetricCard label="Sign-in providers on" value={`${data.providers.enabled} of ${data.providers.total}`} />
          </Link>
          <Link className={TILE} to="/platform/ui/mail">
            <MetricCard label="Mail relay" value={data.relay ? '✓ Set' : '! Not set'} tone={data.relay ? 'ok' : 'warn'} detail={data.relay ? undefined : 'Wyrd emails nothing'} />
          </Link>
        </div>

        <Section title="Sign-up" padded={false}>
          <fetcher.Form method="post" className={ROWS} onSubmit={guard('Changing login and signup settings')}>
            <Row title="Allow new workspaces" detail="Anyone can create a workspace from the sign-in page. Email sign-up also needs password sign-in and a mail relay; provider sign-up needs a provider that is on.">
              <Checkbox role="switch" name="signup_enabled" aria-label="Allow new workspaces" checked={signup} onChange={(event) => setSignup(event.target.checked)} label={signup ? 'On' : 'Off'} />
            </Row>
            <Row title="Workspaces per person" detail="How many workspaces one identity can create. Failed sign-ups count; workspaces you create here never do.">
              <Input className="w-20 font-mono" name="signup_workspace_cap" type="number" min={1} required aria-label="Workspaces per person" defaultValue={data.settings.signup_workspace_cap} />
            </Row>
            <Row title="Password sign-in" detail="Offer username and password on every workspace's sign-in page.">
              <Checkbox role="switch" name="password_enabled" aria-label="Password sign-in" checked={password} onChange={(event) => setPassword(event.target.checked)} label={password ? 'On' : 'Off'} />
            </Row>
            <Row title="Human challenge" detail="Require a Cloudflare Turnstile challenge for browser workspace creation.">
              <Checkbox role="switch" name="challenge" aria-label="Human challenge" checked={challenge} onChange={(event) => setChallenge(event.target.checked)} label={challenge ? 'On' : 'Off'} />
            </Row>
            {challenge && (
              <div className="grid max-w-[480px] gap-3 px-4 py-3">
                <Field label="Site key">
                  <Input className="font-mono" name="site_key" required autoComplete="off" defaultValue={data.settings.signup_challenge?.site_key ?? ''} />
                </Field>
                <Field label="Secret key" hint="The stored secret is never shown. Leave it blank to keep it.">
                  {/* Keyed by the accepted answers, so a saved secret leaves the field. */}
                  <Input key={round} className="font-mono" name="secret" type="password" autoComplete="off" />
                </Field>
              </div>
            )}
            <div className="flex justify-end px-4 py-3">
              <Button type="submit" variant="primary" disabled={busy} aria-busy={busy || undefined}>
                Save settings
              </Button>
            </div>
          </fetcher.Form>
        </Section>
      </div>
    </>
  );
}
