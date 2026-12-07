import { useLoaderData, type ActionFunctionArgs, type LoaderFunctionArgs } from 'react-router';
import { reject } from '$lib/server/auth/session';
import { field } from '$lib/server/form';
import { Crumbs } from '~/components/Crumbs';
import { Outcome, useConsoleChange, type Acted } from '~/components/platform/console';
import { BODY, MONO } from '~/components/repositories/parts';
import { Pill, ROWS, Row } from '~/components/settings/parts';
import { Button, Checkbox, Field, Input, Notice, PageHeader, Section, Select } from '~/components/ui/primitives';
import { consoleIntents, consoleRead } from '~/server/platform';

/** The relay as `GET /platform/mail` reads it, never its password. */
type Relay = { host: string; port: number; tls: 'starttls' | 'tls' | 'none'; username: string | null; password_set: boolean; sender: string };

/** What a mail action answers; a test names whether the relay accepted the message. */
type MailActed = Acted & { result?: { accepted: boolean; error: string | null } };

export function loader(args: LoaderFunctionArgs) {
  return consoleRead(args, (session) => session.json<{ relay: Relay | null }>('GET', '/mail'));
}

export function action(args: ActionFunctionArgs) {
  return consoleIntents<MailActed>(args, {
    /**
     * Replace the relay; Rust demands fresh proof. A blank password keeps the
     * stored one; removal omits the username, which drops the password sealed
     * to it.
     */
    async save(form, session) {
      const port = Number(field(form, 'port', 5));
      const tls = field(form, 'tls', 8);
      if (!Number.isInteger(port) || (tls !== 'starttls' && tls !== 'tls' && tls !== 'none')) reject('validation');
      // Username and password are optional: blank is no username, or keep the stored password.
      const optional = (name: string, max: number) => (form.get(name) ? field(form, name, max) : '');
      const remove = form.get('remove') === 'on';
      const username = remove ? '' : optional('username', 256).trim();
      const password = remove ? '' : optional('password', 1024);
      await session.change('PUT', '/mail', {
        host: field(form, 'host', 255).trim(),
        port,
        tls,
        sender: field(form, 'sender', 320).trim(),
        ...(username ? { username } : {}),
        ...(username && password ? { password } : {}),
      });
      return { notice: 'Mail relay saved.' };
    },
    /** Ask the relay to accept one test message; acceptance is not delivery. */
    async test(form, session) {
      return { result: await session.json<{ accepted: boolean; error: string | null }>('POST', '/mail/test', { recipient: field(form, 'recipient', 320).trim() }) };
    },
  });
}

const SECURITY = { starttls: 'STARTTLS', tls: 'TLS (SMTPS)', none: 'None' } as const;

/** Console → Mail: the relay Wyrd sends through, replaced and tested here. Its password is never read back. */
export default function PlatformMail() {
  const { relay } = useLoaderData<typeof loader>();
  const save = useConsoleChange<MailActed>();
  const test = useConsoleChange<MailActed>();
  const result = test.acted?.result;
  return (
    <>
      <title>Mail · Platform admin · Wyrd</title>
      <Crumbs items={[{ label: 'Platform', href: '/platform/ui' }, { label: 'Mail' }]} />
      <PageHeader title="Mail" description="The relay Wyrd uses for invitations, sign-up codes and password resets." />
      <div className={BODY}>
        <Outcome acted={save.acted} />

        <Section title="SMTP relay" padded={false} actions={!relay && <Pill tone="off" label="Not set up" />}>
          {relay ? (
            <div className={ROWS} data-testid="relay">
              <Row title="Host and port">
                <span className={MONO}>{`${relay.host}:${relay.port}`}</span>
              </Row>
              <Row title="Sender">
                <span className={MONO}>{relay.sender}</span>
              </Row>
              <Row title="TLS" detail={relay.tls === 'none' ? 'No TLS is only for a relay on the same host.' : undefined}>
                <Pill tone={relay.tls === 'none' ? 'warn' : 'ok'} label={SECURITY[relay.tls]} />
              </Row>
              <Row title="Username">
                <span className={MONO}>{relay.username ?? '—'}</span>
              </Row>
              <Row title="Password">{relay.password_set ? '✓ stored, never shown' : '– none'}</Row>
            </div>
          ) : (
            <p className="m-0 px-4 py-3 text-[12.5px] text-[var(--muted)]" data-testid="no-relay">
              No relay. Wyrd emails nothing: invitations are copied links, and email signup, finding workspaces by email, recovery email and reset requests are not offered.
            </p>
          )}
        </Section>

        <Section title={relay ? 'Replace the relay' : 'Set up a relay'}>
          {/* Keyed by the accepted answers, so a saved password leaves the field. */}
          <save.fetcher.Form key={save.round} method="post" className="flex flex-wrap items-end justify-between gap-4" onSubmit={save.guard('Replacing the mail relay')}>
            <input type="hidden" name="intent" value="save" />
            <div className="grid w-full max-w-[480px] gap-3">
              <Field label="Host">
                <Input className="font-mono" name="host" required autoComplete="off" defaultValue={relay?.host ?? ''} />
              </Field>
              <Field label="Port">
                <Input className="font-mono" name="port" type="number" min={1} max={65535} required defaultValue={relay?.port ?? 587} />
              </Field>
              <Field label="Security">
                <Select name="tls" defaultValue={relay?.tls ?? 'starttls'}>
                  <option value="starttls">STARTTLS (usually port 587)</option>
                  <option value="tls">TLS from the first byte (usually port 465)</option>
                  <option value="none">None (trusted local network only)</option>
                </Select>
              </Field>
              <Field label="Username">
                <Input className="font-mono" name="username" autoComplete="off" defaultValue={relay?.username ?? ''} />
              </Field>
              <Field label="Password" hint="The stored password is never shown. Leave it blank to keep it; a new username needs its password.">
                <Input className="font-mono" name="password" type="password" autoComplete="off" />
              </Field>
              {relay?.username && <Checkbox name="remove" label="Remove the stored username and password" />}
              <Field label="Sender address">
                <Input name="sender" type="email" required autoComplete="off" defaultValue={relay?.sender ?? ''} />
              </Field>
            </div>
            <Button type="submit" variant="primary" disabled={save.busy} aria-busy={save.busy || undefined}>
              Save relay
            </Button>
          </save.fetcher.Form>
        </Section>

        {relay && (
          <Section title="Send test email">
            <div className="grid gap-3">
              {test.acted?.problem && <Outcome acted={test.acted} />}
              <test.fetcher.Form method="post" className="flex flex-wrap items-end justify-between gap-4" onSubmit={test.guard('Sending a test message')}>
                <input type="hidden" name="intent" value="test" />
                <Field label="Recipient" className="w-full max-w-[480px]">
                  <Input name="recipient" type="email" required />
                </Field>
                <Button type="submit" disabled={test.busy} aria-busy={test.busy || undefined}>
                  {test.busy ? 'Sending…' : 'Send test'}
                </Button>
              </test.fetcher.Form>
              <div role="status" data-testid="test-result">
                {result?.accepted ? (
                  <Notice tone="ok" title="The relay accepted the message." detail="That does not prove it reached the inbox." />
                ) : (
                  result && <Notice tone="danger" title="The relay did not accept the message." detail={result.error && <code className="font-mono text-[12px]">{result.error}</code>} />
                )}
              </div>
            </div>
          </Section>
        )}
      </div>
    </>
  );
}
