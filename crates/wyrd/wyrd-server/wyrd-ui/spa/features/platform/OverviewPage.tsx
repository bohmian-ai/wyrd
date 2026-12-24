/** Deployment-wide access at a glance, from one read, and the login settings that decide it. */
import { useState, type FormEvent, type ReactNode } from 'react';
import { Link } from '@tanstack/react-router';
import { useQuery, useQueryClient } from '@tanstack/react-query';
import { ArrowRight, AtSign, Building2, ChevronRight, Fingerprint, SlidersHorizontal, type LucideIcon } from 'lucide-react';
import type { LoginSettings, LoginSettingsInput, PlatformOverview } from '@spa/generated/contracts';
import { Pill } from '@spa/components/settings/controls';
import { Button, Drawer, Field, Input, LINK, Notice, ProblemNotice, StatusBadge, cn } from '@spa/components/ui/core';
import { putLoginSettings } from '@spa/lib/http';
import { PLATFORM_HOME, platformKeys, platformOverviewOptions } from '@spa/lib/platform';
import { shownProblem, type ShownProblem } from '@spa/lib/problems';
import { useSend } from './confirm';
import { Card, PlatformPage } from './PlatformShell';

const SETTINGS = {
  signup: ['Allow new workspaces', 'People can create a workspace from the sign-in page.'],
  cap: ['Workspaces per person', 'Failed sign-ups count toward this limit. Admin-created workspaces are excluded.'],
  password: ['Password sign-in', 'Offer username and password on every workspace’s sign-in page.'],
  challenge: ['Human challenge', 'Require Cloudflare Turnstile when creating a workspace in a browser.'],
} as const;

export default function OverviewPage() {
  const overview = useQuery(platformOverviewOptions);
  const [editing, setEditing] = useState(false);
  const [saved, setSaved] = useState(false);
  const data = overview.data;

  return (
    <PlatformPage title="Overview" description="Deployment-wide access and configuration">
      {overview.error && <ProblemNotice problem={shownProblem(overview.error)} />}
      {overview.isPending && (
        <p role="status" className="m-0 text-[14px] text-[var(--muted)]">
          Loading overview…
        </p>
      )}
      {data && (
        <div className="grid gap-[26px]">
          <div className="grid rounded-[10px] border border-[var(--border)] py-4 sm:grid-cols-3 sm:divide-x sm:divide-[var(--border)]">
            <Stat icon={Building2} label="Active workspaces" to="/tenants">
              {data.active_workspaces.toLocaleString('en-US')}
            </Stat>
            <Stat icon={Fingerprint} label="Sign-in providers" to="/providers">
              {data.providers_enabled}{' '}
              <span className="text-[14px] font-normal tracking-normal text-[var(--muted)]">of {data.providers_total} enabled</span>
            </Stat>
            <Stat icon={AtSign} label="Mail relay" to="/mail">
              <StatusBadge tone={data.mail_relay_configured ? 'ok' : 'warn'} className="text-[18px]">
                {data.mail_relay_configured ? 'Configured' : 'Not configured'}
              </StatusBadge>
            </Stat>
          </div>
          {!data.mail_relay_configured && (
            <Notice tone="warn" title="No mail relay configured" detail="Wyrd cannot send email.">
              <Link to={`${PLATFORM_HOME}/mail`} className={LINK}>
                Configure mail
              </Link>
            </Notice>
          )}
          {saved && <Notice tone="ok" title="Settings saved" />}
          <div className="grid gap-[22px] xl:grid-cols-[minmax(0,1fr)_315px]">
            <Card
              title="Sign-in and sign-up"
              aside={
                <Button
                  type="button"
                  onClick={() => {
                    setSaved(false);
                    setEditing(true);
                  }}
                >
                  <SlidersHorizontal size={14} aria-hidden="true" />
                  Edit settings
                </Button>
              }
            >
              <Setting name="signup">
                <OnOff on={data.login_settings.signup_enabled} />
              </Setting>
              <Setting name="cap">
                <b className="pr-3 text-[14px]">{data.login_settings.signup_workspace_cap}</b>
              </Setting>
              <Setting name="password">
                <OnOff on={data.login_settings.password_enabled} />
              </Setting>
              <Setting name="challenge">
                <OnOff on={data.login_settings.signup_challenge !== null} />
              </Setting>
            </Card>
            <Creation overview={data} />
          </div>
          {editing && (
            <SettingsDrawer
              stored={data.login_settings}
              onClose={() => setEditing(false)}
              onSaved={() => {
                setEditing(false);
                setSaved(true);
              }}
            />
          )}
        </div>
      )}
    </PlatformPage>
  );
}

function Stat({ icon: Icon, label, to, children }: { icon: LucideIcon; label: string; to: string; children: ReactNode }) {
  return (
    <Link to={`${PLATFORM_HOME}${to}`} className="group block px-5 py-1 text-[var(--text)] no-underline">
      <span className="flex items-center gap-2 text-[14px] text-[var(--muted)] group-hover:text-[var(--declare)]">
        <Icon size={17} aria-hidden="true" />
        <span className="flex-1">{label}</span>
        <ChevronRight size={16} aria-hidden="true" />
      </span>
      <span className="mt-2 block text-[24px] leading-[30px] font-semibold tracking-[-0.03em]">{children}</span>
    </Link>
  );
}

const OnOff = ({ on }: { on: boolean }) => <Pill tone={on ? 'ok' : 'off'} label={on ? 'On' : 'Off'} />;

function Setting({ name, htmlFor, children }: { name: keyof typeof SETTINGS; htmlFor?: string; children: ReactNode }) {
  const [title, detail] = SETTINGS[name];
  const Title = htmlFor ? 'label' : 'p';
  return (
    <div className="flex min-h-[78px] items-center justify-between gap-6 border-b border-[var(--border)] px-5 py-3.5 last:border-b-0">
      <div className="min-w-0">
        <Title {...(htmlFor && { htmlFor })} className="m-0 block text-[14px] font-semibold">
          {title}
        </Title>
        <p className="m-0 mt-1 text-[13px] text-[var(--muted)]">{detail}</p>
      </div>
      {children}
    </div>
  );
}

/** Which ways a visitor can create a workspace now, and what each one still needs. */
function Creation({ overview }: { overview: PlatformOverview }) {
  const { signup_enabled: signup, password_enabled: password } = overview.login_settings;
  const enabled = overview.providers_enabled;
  const email = signup && password && overview.mail_relay_configured;
  const off = 'Self-service sign-up is off.';
  return (
    <Card title="Workspace creation">
      <Way
        icon={AtSign}
        name="Email"
        on={email}
        reason={
          !signup
            ? off
            : !overview.mail_relay_configured
              ? 'Configure a mail relay to send verification emails.'
              : !password
                ? 'Requires password sign-in.'
                : 'Password sign-in and mail are configured.'
        }
        to="/mail"
        manage="Manage mail"
      />
      <Way
        icon={Fingerprint}
        name="Sign-in provider"
        on={signup && enabled > 0}
        reason={!signup ? off : enabled === 0 ? 'Enable at least one provider.' : `${enabled} ${enabled === 1 ? 'provider' : 'providers'} enabled.`}
        to="/providers"
        manage="Manage providers"
      />
    </Card>
  );
}

function Way({ icon: Icon, name, on, reason, to, manage }: { icon: LucideIcon; name: string; on: boolean; reason: string; to: string; manage: string }) {
  return (
    <div className="grid gap-2.5 border-b border-[var(--border)] px-5 py-[18px] text-[13px] last:border-b-0">
      <p className="m-0 flex items-center gap-2 text-[14px]">
        <Icon size={16} aria-hidden="true" />
        <b className="flex-1 font-semibold">{name}</b>
        <span className={cn('text-[13px]', on ? 'text-[var(--ok-text)]' : 'text-[var(--muted)]')}>{on ? 'Enabled' : 'Unavailable'}</span>
      </p>
      <p className="m-0 text-[var(--muted)]">{reason}</p>
      <Link to={`${PLATFORM_HOME}${to}`} className={cn(LINK, 'flex items-center gap-1.5 text-[13px]')}>
        {manage}
        <ArrowRight size={14} aria-hidden="true" />
      </Link>
    </div>
  );
}

function Switch({ id, on, onChange }: { id: string; on: boolean; onChange: (on: boolean) => void }) {
  return (
    <button
      id={id}
      type="button"
      role="switch"
      aria-checked={on}
      onClick={() => onChange(!on)}
      className={cn(
        'relative h-[19px] w-[33px] shrink-0 cursor-pointer rounded-full border-0 p-0 focus-visible:outline-2 focus-visible:outline-offset-2 focus-visible:outline-[var(--declare)]',
        on ? 'bg-[var(--declare)]' : 'bg-[var(--muted)]',
      )}
    >
      <span
        aria-hidden="true"
        className={cn('absolute top-[3px] h-[13px] w-[13px] rounded-full bg-[var(--bg)] transition-[left]', on ? 'left-[17px]' : 'left-[3px]')}
      />
    </button>
  );
}

const onOff = (on: boolean) => (on ? 'on' : 'off');

/** The pending settings change, naming every setting that moves. */
function settingsEffect(from: LoginSettings, to: LoginSettingsInput): ReactNode {
  const moves = [
    from.signup_enabled !== to.signup_enabled && `turns new workspaces ${onOff(to.signup_enabled)}`,
    from.signup_workspace_cap !== to.signup_workspace_cap &&
      `changes the workspace limit per person from ${from.signup_workspace_cap} to ${to.signup_workspace_cap}`,
    from.password_enabled !== to.password_enabled && `turns password sign-in ${onOff(to.password_enabled)}`,
    (from.signup_challenge === null) !== !to.signup_challenge && `turns the human challenge ${onOff(Boolean(to.signup_challenge))}`,
    from.signup_challenge !== null && Boolean(to.signup_challenge) &&
      (from.signup_challenge.site_key !== to.signup_challenge?.site_key || Boolean(to.signup_challenge?.secret)) &&
      'replaces the human challenge keys',
  ].filter((move) => move !== false);
  return moves.length === 0
    ? 'This saves the sign-in and sign-up settings across this deployment.'
    : `This ${new Intl.ListFormat('en').format(moves)} across this deployment.`;
}

function SettingsDrawer({ stored, onClose, onSaved }: { stored: LoginSettings; onClose: () => void; onSaved: () => void }) {
  const send = useSend();
  const client = useQueryClient();
  const [signup, setSignup] = useState(stored.signup_enabled);
  const [password, setPassword] = useState(stored.password_enabled);
  const [cap, setCap] = useState(String(stored.signup_workspace_cap));
  const [challenge, setChallenge] = useState(stored.signup_challenge !== null);
  const [siteKey, setSiteKey] = useState(stored.signup_challenge?.site_key ?? '');
  const [secret, setSecret] = useState('');
  const [busy, setBusy] = useState(false);
  const [problem, setProblem] = useState<ShownProblem | null>(null);
  const [checked, setChecked] = useState(false);

  const limit = Number(cap);
  const capError = Number.isInteger(limit) && limit >= 1 && limit <= 65_535 ? '' : 'Use a whole number from 1 to 65535.';
  const siteError = challenge && !siteKey.trim() ? 'Enter the site key.' : '';
  const secretError = challenge && stored.signup_challenge === null && !secret ? 'Enter the secret key.' : '';

  async function save(event: FormEvent) {
    event.preventDefault();
    setChecked(true);
    if (capError || siteError || secretError) return;
    const next: LoginSettingsInput = {
      signup_enabled: signup,
      password_enabled: password,
      signup_workspace_cap: limit,
      signup_challenge: challenge ? { site_key: siteKey.trim(), ...(secret && { secret }) } : null,
    };
    setBusy(true);
    setProblem(null);
    try {
      const done = await send({ title: 'Confirm and save settings', effect: settingsEffect(stored, next) }, () => putLoginSettings(next));
      if (!done) return;
      client.setQueryData(platformKeys.overview, (seen: PlatformOverview | undefined) => seen && { ...seen, login_settings: done.sent });
      onSaved();
    } catch (cause) {
      setProblem(shownProblem(cause));
    } finally {
      setBusy(false);
    }
  }

  return (
    <Drawer open onOpenChange={(open) => !open && !busy && onClose()} title="Sign-in and sign-up" className="w-[496px] [&>div]:p-0">
      <form onSubmit={save} noValidate>
        <Setting name="signup" htmlFor="signup">
          <Switch id="signup" on={signup} onChange={setSignup} />
        </Setting>
        <Setting name="cap" htmlFor="cap">
          <Input
            id="cap"
            type="number"
            min={1}
            max={65_535}
            className="w-[74px]"
            aria-invalid={checked && capError ? true : undefined}
            value={cap}
            onChange={(event) => setCap(event.currentTarget.value)}
          />
        </Setting>
        <Setting name="password" htmlFor="password">
          <Switch id="password" on={password} onChange={setPassword} />
        </Setting>
        <Setting name="challenge" htmlFor="challenge">
          <Switch id="challenge" on={challenge} onChange={setChallenge} />
        </Setting>
        {challenge && (
          <div className="grid gap-3 border-y border-[var(--border)] bg-[var(--surface-2)] px-5 py-4 sm:grid-cols-2">
            <Field label="Site key" error={checked && siteError}>
              <Input value={siteKey} onChange={(event) => setSiteKey(event.currentTarget.value)} />
            </Field>
            <Field label="Secret key" error={checked && secretError}>
              <Input
                type="password"
                autoComplete="off"
                placeholder={stored.signup_challenge ? 'Leave blank to keep stored secret' : 'Required'}
                value={secret}
                onChange={(event) => setSecret(event.currentTarget.value)}
              />
            </Field>
          </div>
        )}
        <div className="grid gap-3 px-5 py-4">
          {checked && capError && (
            <p role="alert" className="m-0 text-[13px] text-[var(--danger-text)]">
              Workspaces per person: {capError}
            </p>
          )}
          {problem && <ProblemNotice problem={problem} />}
          <div className="flex items-center gap-2">
            <p className="m-0 flex-1 text-[13px] text-[var(--muted)]">Changes apply across this deployment.</p>
            <Button type="button" onClick={onClose} disabled={busy}>
              Cancel
            </Button>
            <Button type="submit" variant="primary" disabled={busy}>
              {busy ? 'Saving…' : 'Save settings'}
            </Button>
          </div>
        </div>
      </form>
    </Drawer>
  );
}
