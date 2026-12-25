/** The one SMTP relay behind invitations, sign-up codes and password resets. Tests always use the saved relay. */
import { useState, type FormEvent } from 'react';
import { useQuery, useQueryClient } from '@tanstack/react-query';
import { AtSign } from 'lucide-react';
import type { ConfigureMailRelayRequest, MailRelayView, MailSettings, MailTestResponse } from '@spa/generated/contracts';
import { PasswordInput } from '@spa/components/settings/controls';
import { Button, Checkbox, Drawer, Field, Input, Notice, ProblemNotice, SelectMenu } from '@spa/components/ui/core';
import { postMailTest, putMailSettings } from '@spa/lib/http';
import { emailError } from '@spa/lib/onboarding';
import { mailSettingsOptions, platformKeys } from '@spa/lib/platform';
import { shownProblem, type ShownProblem } from '@spa/lib/problems';
import { useSend } from './confirm';
import { Card, Line, PlatformPage, ReadProblem } from './PlatformShell';
import { Stored } from './ProvidersPage';

const SECURITY = {
  starttls: 'STARTTLS',
  tls: 'TLS from first byte',
  none: 'None · trusted local network only',
} as const;

export default function MailPage() {
  const client = useQueryClient();
  const mail = useQuery(mailSettingsOptions);
  const [editing, setEditing] = useState(false);
  const relay = mail.data?.relay;

  return (
    <PlatformPage title="Mail" description="Application email for invitations, sign-up codes and password resets.">
      <ReadProblem read={mail} />
      {mail.isPending && (
        <p role="status" className="m-0 text-[14px] text-[var(--muted)]">
          Loading mail settings…
        </p>
      )}
      {mail.data && (
        <div className="grid gap-5 lg:grid-cols-[minmax(0,1.75fr)_minmax(0,1fr)]">
          <Card
            title="SMTP relay"
            aside={
              <Button type="button" onClick={() => setEditing(true)}>
                {relay ? 'Replace relay' : 'Set up relay'}
              </Button>
            }
          >
            {relay ? (
              <dl className="m-0">
                <Line label="Host">
                  <code>{relay.host}</code>
                </Line>
                <Line label="Port">
                  <code>{relay.port}</code>
                </Line>
                <Line label="Security">{SECURITY[relay.tls]}</Line>
                <Line label="Sender">{relay.sender}</Line>
                <Line label="Username">{relay.username ? <code>{relay.username}</code> : 'None'}</Line>
                <Line label="Password">{relay.password_set ? <Stored /> : 'None'}</Line>
              </dl>
            ) : (
              <p className="m-0 px-5 py-4 text-[14px] text-[var(--muted)]">No relay configured. Wyrd cannot send email.</p>
            )}
          </Card>
          {relay && <TestCard key={JSON.stringify(relay)} />}
        </div>
      )}
      {editing && mail.data && (
        <RelayDrawer
          stored={mail.data.relay ?? null}
          onClose={() => setEditing(false)}
          onSaved={(saved) => {
            client.setQueryData(platformKeys.mail, saved);
            void client.invalidateQueries({ queryKey: platformKeys.overview });
            setEditing(false);
          }}
        />
      )}
    </PlatformPage>
  );
}

function TestCard() {
  const confirmed = useSend();
  const [recipient, setRecipient] = useState('');
  const [checked, setChecked] = useState(false);
  const [busy, setBusy] = useState(false);
  const [answer, setAnswer] = useState<MailTestResponse | null>(null);
  const [problem, setProblem] = useState<ShownProblem | null>(null);

  async function send(event: FormEvent) {
    event.preventDefault();
    setChecked(true);
    if (emailError(recipient)) return;
    setBusy(true);
    setAnswer(null);
    setProblem(null);
    try {
      const to = recipient.trim();
      const done = await confirmed({ title: 'Confirm and send test email', effect: `This sends a test email to ${to}.` }, () =>
        postMailTest({ recipient: to }),
      );
      if (done) setAnswer(done.sent);
    } catch (cause) {
      setProblem(shownProblem(cause));
    } finally {
      setBusy(false);
    }
  }

  return (
    <Card title="Send test email">
      <form onSubmit={send} noValidate className="grid gap-4 px-5 py-[18px]">
        <p className="m-0 text-[14px] text-[var(--muted)]">Send a message through the saved relay.</p>
        <Field label="Recipient" error={checked && emailError(recipient)}>
          <Input type="email" value={recipient} onChange={(event) => setRecipient(event.currentTarget.value)} />
        </Field>
        <Button type="submit" variant="primary" disabled={busy} className="justify-self-start">
          <AtSign size={14} aria-hidden="true" />
          {busy ? 'Sending…' : 'Send test email'}
        </Button>
        {answer?.accepted && (
          <Notice tone="ok" title="Relay accepted the message" detail="Check the recipient’s inbox to confirm delivery." />
        )}
        {answer && !answer.accepted && (
          <Notice
            tone="warn"
            title="Relay refused the message"
            detail={answer.error}
            remediation="Check the relay configuration and recipient before trying again."
          />
        )}
        {problem && <ProblemNotice problem={problem} />}
      </form>
    </Card>
  );
}

function RelayDrawer({ stored, onClose, onSaved }: { stored: MailRelayView | null; onClose: () => void; onSaved: (saved: MailSettings) => void }) {
  const send = useSend();
  const [host, setHost] = useState(stored?.host ?? '');
  const [port, setPort] = useState(String(stored?.port ?? 587));
  const [tls, setTls] = useState<ConfigureMailRelayRequest['tls']>(stored?.tls ?? 'starttls');
  const [sender, setSender] = useState(stored?.sender ?? '');
  const [username, setUsername] = useState(stored?.username ?? '');
  const [password, setPassword] = useState('');
  const [remove, setRemove] = useState(false);
  const [checked, setChecked] = useState(false);
  const [busy, setBusy] = useState(false);
  const [problem, setProblem] = useState<ShownProblem | null>(null);

  const user = remove ? '' : username.trim();
  const number = Number(port);
  const errors = {
    host: host.trim() ? '' : 'Enter the relay host.',
    port: Number.isInteger(number) && number >= 1 && number <= 65_535 ? '' : 'Use 1 to 65535.',
    sender: emailError(sender),
    username: !remove && !user && stored?.username ? 'To remove the username, check the box below.' : password && !user ? 'Enter the username for this password.' : '',
    password: user && !password && !(stored?.password_set && user === stored.username) ? 'Enter the password for this username.' : '',
  };

  async function save(event: FormEvent) {
    event.preventDefault();
    setChecked(true);
    if (Object.values(errors).some(Boolean)) return;
    const body: ConfigureMailRelayRequest = {
      host: host.trim(),
      port: number,
      tls,
      sender: sender.trim(),
      ...(user && { username: user }),
      ...(user && password && { password }),
    };
    setBusy(true);
    setProblem(null);
    try {
      const done = await send(
        { title: 'Confirm and save relay', effect: `This sends all email from this deployment through ${body.host}.` },
        () => putMailSettings(body),
      );
      if (done) onSaved(done.sent);
    } catch (cause) {
      setProblem(shownProblem(cause));
    } finally {
      setBusy(false);
    }
  }

  return (
    <Drawer open onOpenChange={(open) => !open && !busy && onClose()} title={stored ? 'Replace relay' : 'Set up relay'} className="w-[520px]">
      <form onSubmit={save} noValidate className="grid gap-4">
        <div className="grid grid-cols-[minmax(0,1fr)_100px] gap-2.5">
          <Field label="Host" error={checked && errors.host}>
            <Input autoFocus spellCheck={false} autoCapitalize="none" value={host} onChange={(event) => setHost(event.currentTarget.value)} />
          </Field>
          <Field label="Port" error={checked && errors.port}>
            <Input inputMode="numeric" value={port} onChange={(event) => setPort(event.currentTarget.value)} />
          </Field>
        </div>
        <Field id="relay-security" label="Security">
          <SelectMenu
            id="relay-security"
            ariaLabel="Security"
            triggerClassName="w-full justify-between"
            value={tls}
            options={[
              { value: 'starttls', label: SECURITY.starttls },
              { value: 'tls', label: SECURITY.tls },
              { value: 'none', label: SECURITY.none },
            ]}
            onChange={setTls}
          />
        </Field>
        <Field label="Sender address" error={checked && errors.sender}>
          <Input type="email" value={sender} onChange={(event) => setSender(event.currentTarget.value)} />
        </Field>
        <Field label="Username" error={checked && errors.username}>
          <Input
            autoComplete="off"
            autoCapitalize="none"
            spellCheck={false}
            disabled={remove}
            value={username}
            onChange={(event) => setUsername(event.currentTarget.value)}
          />
        </Field>
        <Field
          label="Password"
          hint={
            stored?.password_set
              ? 'Leave blank to keep the stored password. Changing the username requires a new password.'
              : 'Enter a password when using a username.'
          }
          error={checked && errors.password}
        >
          <PasswordInput autoComplete="new-password" disabled={remove} value={password} onChange={(event) => setPassword(event.currentTarget.value)} />
        </Field>
        {stored?.username && (
          <Checkbox
            label="Remove the stored username and password"
            checked={remove}
            onChange={(event) => {
              setRemove(event.currentTarget.checked);
              setPassword('');
            }}
          />
        )}
        {problem && <ProblemNotice problem={problem} />}
        <div className="flex justify-end gap-2 border-t border-[var(--border)] pt-4">
          <Button type="button" onClick={onClose} disabled={busy}>
            Cancel
          </Button>
          <Button type="submit" variant="primary" disabled={busy}>
            {busy ? 'Saving…' : 'Save relay'}
          </Button>
        </div>
      </form>
    </Drawer>
  );
}
