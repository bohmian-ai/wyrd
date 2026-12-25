/**
 * The shared Google and GitHub clients workspaces sign in with. A saved client
 * is a new untested revision: it is offered only after a real sign-in proves
 * that exact revision and an administrator turns it on. The page never infers
 * success from the test window: the server's own page signals that a test
 * passed, and the console then re-reads the server's state.
 */
import { useState, type FormEvent } from 'react';
import { useQuery, useQueryClient } from '@tanstack/react-query';
import { ArrowUpRight, Circle, CircleCheck, Lock } from 'lucide-react';
import type { SocialProviderView, SocialProvidersResponse } from '@spa/generated/contracts';
import { Mark, PasswordInput } from '@spa/components/settings/controls';
import { Button, CopyButton, Drawer, Field, Input, Notice, ProblemNotice, StatusBadge, cn } from '@spa/components/ui/core';
import { postSocialProviderTest, putSocialProvider, putSocialProviderEnabled } from '@spa/lib/http';
import { PROVIDERS } from '@spa/lib/onboarding';
import { platformKeys, socialProvidersOptions } from '@spa/lib/platform';
import { shownProblem, type ShownProblem } from '@spa/lib/problems';
import { useSend } from './confirm';
import { DecisionDialog, type Decision } from './directory';
import { Card, Line, PlatformPage, ReadProblem } from './PlatformShell';

const STATE = {
  untested: ['warn', 'Untested'],
  tested: ['neutral', 'Tested · off'],
  enabled: ['ok', 'Enabled'],
  none: ['neutral', 'Not configured'],
} as const;

export default function ProvidersPage() {
  const client = useQueryClient();
  const providers = useQuery(socialProvidersOptions);
  const [picked, setPicked] = useState<SocialProviderView['provider']>();
  const shown = providers.data?.providers.find((each) => each.provider === picked) ?? providers.data?.providers[0];

  /** Show the state one change returned without another read. */
  function apply(view: SocialProviderView) {
    client.setQueryData(platformKeys.providers, (seen: SocialProvidersResponse | undefined) =>
      seen && { ...seen, providers: seen.providers.map((each) => (each.provider === view.provider ? view : each)) },
    );
    void client.invalidateQueries({ queryKey: platformKeys.overview });
  }

  return (
    <PlatformPage title="Sign-in providers" description="Google and GitHub sign-in for workspace users across this deployment.">
      <ReadProblem read={providers} />
      {providers.isPending && (
        <p role="status" className="m-0 text-[14px] text-[var(--muted)]">
          Loading sign-in providers…
        </p>
      )}
      {shown && (
        <>
          <div role="group" aria-label="Provider" className="mb-5 grid gap-[15px] sm:grid-cols-2">
            {providers.data?.providers.map((each) => {
              const [tone, label] = STATE[each.state ?? 'none'];
              const chosen = each.provider === shown.provider;
              return (
                <button
                  key={each.provider}
                  type="button"
                  aria-pressed={chosen}
                  onClick={() => setPicked(each.provider)}
                  className={cn(
                    'flex min-h-[66px] cursor-pointer items-center gap-2.5 rounded-[10px] border border-[var(--border)] bg-transparent px-[18px] text-left text-[var(--text)] hover:bg-[var(--surface-hover)] focus-visible:outline-2 focus-visible:outline-offset-2 focus-visible:outline-[var(--declare)]',
                    chosen && 'border-[var(--declare)] bg-[var(--declare-soft)]',
                  )}
                >
                  <span className="flex h-8 w-8 items-center justify-center rounded-md border border-[var(--border)] bg-[var(--bg)] text-[var(--declare)]">
                    <Mark method={each.provider} size={17} />
                  </span>
                  <b className="flex-1 text-[15px] font-semibold">{PROVIDERS[each.provider]}</b>
                  <StatusBadge tone={tone} className="text-[13px] font-medium">
                    {label}
                  </StatusBadge>
                </button>
              );
            })}
          </div>
          <Provider key={shown.provider} view={shown} apply={apply} />
        </>
      )}
    </PlatformPage>
  );
}

function Provider({ view, apply }: { view: SocialProviderView; apply: (view: SocialProviderView) => void }) {
  const client = useQueryClient();
  const send = useSend();
  const name = PROVIDERS[view.provider];
  const [editing, setEditing] = useState(false);
  const [decision, setDecision] = useState<Decision | null>(null);
  /** The revision last sent to its test window. */
  const [testing, setTesting] = useState<number | null>(null);
  const [problem, setProblem] = useState<ShownProblem | null>(null);
  const { state } = view;
  const revision = view.revision ?? null;
  const tested = state === 'tested' || state === 'enabled';

  /** Open the provider's sign-in in a window of its own; answers whether the browser allowed one. */
  async function begin(expected_revision: number): Promise<boolean> {
    // Opened inside the click, before any await, or the browser blocks it.
    const popup = window.open('', '_blank', 'popup,width=520,height=680');
    if (!popup) return false;
    try {
      popup.location.href = (await postSocialProviderTest(view.provider, { expected_revision })).authorization_url;
      return true;
    } catch (cause) {
      popup.close();
      throw cause;
    }
  }

  async function test() {
    if (revision === null) return;
    setProblem(null);
    try {
      const done = await send(
        { title: 'Confirm and test sign-in', effect: `This opens ${name} in a new window to test revision ${revision}.` },
        () => begin(revision),
      );
      if (!done) return;
      if (done.sent) setTesting(revision);
      else setProblem({ title: 'The sign-in window was blocked', remediation: 'Allow pop-ups for this site and try again.' });
    } catch (cause) {
      setProblem(shownProblem(cause));
      void client.invalidateQueries({ queryKey: platformKeys.providers });
    }
  }

  function turn(on: boolean) {
    if (revision === null) return;
    setProblem(null);
    setDecision({
      title: `Turn ${on ? 'on' : 'off'} ${name}?`,
      effect: on
        ? `Workspaces can offer ${name} sign-in. Workspace sign-in policies still apply.`
        : `This removes ${name} from every workspace's sign-in page.`,
      action: on ? 'Turn on' : 'Turn off',
      danger: !on,
      run: async () => apply(await putSocialProviderEnabled(view.provider, { enabled: on, expected_revision: revision })),
      conflict: {
        title: `The ${name} client changed`,
        remediation: 'Another administrator saved a newer revision. Reload the page and test that revision.',
      },
    });
  }

  return (
    <div className="grid gap-5 lg:grid-cols-[minmax(0,1.75fr)_minmax(0,1fr)]">
      <Card
        title={`${name} OAuth client`}
        aside={
          <Button type="button" onClick={() => setEditing(true)}>
            {revision === null ? 'Set up client' : 'Replace client'}
          </Button>
        }
      >
        {revision !== null && (
          <dl className="m-0 border-b border-[var(--border)]">
            <Line label="Client ID">
              <code>{view.client_id}</code>
            </Line>
            <Line label="Client secret">
              <Stored />
            </Line>
          </dl>
        )}
        <div className="grid gap-2 px-5 py-4">
          <h3 className="m-0 text-[14px] font-semibold">Callback URL</h3>
          <Callback url={view.callback_url} />
          <p className="m-0 text-[13px] text-[var(--muted)]">{view.registration_instructions}</p>
        </div>
      </Card>
      <Card title="Sign-in test" aside={revision !== null && <span className="text-[13px] text-[var(--muted)]">Revision {revision}</span>}>
        <div className="grid gap-4 px-5 py-[18px]">
          {revision !== null && (
            <ul className="m-0 grid list-none gap-3 border-b border-[var(--border)] p-0 pb-4 text-[14px]">
              <Step done>Client saved</Step>
              <Step done={tested}>Sign-in verified</Step>
              <Step done={state === 'enabled'}>Enabled for workspaces</Step>
            </ul>
          )}
          <p className="m-0 text-[14px] text-[var(--muted)]">
            {revision === null
              ? 'Save a client before testing sign-in.'
              : state === 'enabled'
                ? `Workspaces can offer ${name} sign-in.`
                : state === 'tested'
                  ? 'Sign-in succeeded. Turn this revision on when you are ready.'
                  : `Sign in with ${name} in a new window to verify this revision before enabling it.`}
          </p>
          {testing === revision && !tested && (
            <p role="status" className="m-0 text-[13px] text-[var(--muted)]">
              Finish signing in, then return to this window.
            </p>
          )}
          {problem && <ProblemNotice problem={problem} />}
          {revision !== null && (
            <div className="flex flex-wrap gap-2">
              <Button type="button" variant={tested ? 'default' : 'primary'} onClick={() => void test()}>
                <ArrowUpRight size={14} aria-hidden="true" />
                Test sign-in
              </Button>
              {state === 'enabled' ? (
                <Button type="button" onClick={() => turn(false)}>
                  Turn off
                </Button>
              ) : (
                <Button type="button" variant={tested ? 'primary' : 'default'} disabled={!tested} onClick={() => turn(true)}>
                  Turn on
                </Button>
              )}
            </div>
          )}
        </div>
      </Card>
      {decision && <DecisionDialog decision={decision} onClose={() => setDecision(null)} onDone={() => setDecision(null)} />}
      {editing && (
        <ClientDrawer
          view={view}
          onClose={() => setEditing(false)}
          onSaved={(saved) => {
            setEditing(false);
            setProblem(null);
            apply(saved);
          }}
        />
      )}
    </div>
  );
}

/** A secret Wyrd holds and never shows. */
export function Stored() {
  return (
    <span className="inline-flex items-center gap-1.5">
      <Lock size={14} aria-hidden="true" />
      Stored
    </span>
  );
}

function Step({ done, children }: { done: boolean; children: string }) {
  const Icon = done ? CircleCheck : Circle;
  return (
    <li className={cn('flex items-center gap-2.5', done ? 'text-[var(--ok-text)]' : 'text-[var(--muted)]')}>
      <Icon size={16} aria-hidden="true" />
      {children}
      <span className="sr-only">{done ? ', done' : ', not done'}</span>
    </li>
  );
}

function Callback({ url }: { url: string }) {
  return (
    <div className="flex items-center gap-2 rounded-md bg-[var(--surface-2)] py-1.5 pr-1.5 pl-3">
      <code className="min-w-0 flex-1 text-[13px] [overflow-wrap:anywhere]">{url}</code>
      <CopyButton text={url} />
    </div>
  );
}

function ClientDrawer({ view, onClose, onSaved }: { view: SocialProviderView; onClose: () => void; onSaved: (view: SocialProviderView) => void }) {
  const send = useSend();
  const name = PROVIDERS[view.provider];
  const [clientId, setClientId] = useState(view.client_id ?? '');
  const [secret, setSecret] = useState('');
  const [checked, setChecked] = useState(false);
  const [busy, setBusy] = useState(false);
  const [problem, setProblem] = useState<ShownProblem | null>(null);
  const replacing = view.revision != null;

  async function save(event: FormEvent) {
    event.preventDefault();
    setChecked(true);
    if (!clientId.trim() || !secret) return;
    setBusy(true);
    setProblem(null);
    try {
      const done = await send(
        {
          title: 'Confirm and save client',
          effect: replacing
            ? `This replaces the ${name} client and turns off ${name} sign-in across this deployment until the new revision is tested and enabled.`
            : `This stores the ${name} client for this deployment. It is not offered until it is tested and enabled.`,
        },
        () => putSocialProvider(view.provider, { client_id: clientId.trim(), client_secret: secret }),
      );
      if (done) onSaved(done.sent);
    } catch (cause) {
      setProblem(shownProblem(cause));
    } finally {
      setBusy(false);
    }
  }

  return (
    <Drawer open onOpenChange={(open) => !open && !busy && onClose()} title={`${replacing ? 'Replace' : 'Set up'} ${name} client`} className="w-[520px]">
      <form onSubmit={save} noValidate className="grid gap-4">
        {replacing && (
          <Notice
            tone="warn"
            title={`Saving turns off ${name} sign-in`}
            detail="The replacement starts untested. Test and enable the new revision before workspace users can sign in through it again."
          />
        )}
        <div className="grid gap-1.5">
          <p className="m-0 text-[13px] font-medium">Callback URL</p>
          <Callback url={view.callback_url} />
        </div>
        <Field label="Client ID" error={checked && !clientId.trim() && 'Enter the client ID.'}>
          <Input autoComplete="off" spellCheck={false} value={clientId} onChange={(event) => setClientId(event.currentTarget.value)} />
        </Field>
        <Field label="Client secret" hint="Stored securely and never shown again." error={checked && !secret && 'Enter the client secret.'}>
          <PasswordInput autoComplete="off" value={secret} onChange={(event) => setSecret(event.currentTarget.value)} />
        </Field>
        {problem && <ProblemNotice problem={problem} />}
        <div className="flex justify-end gap-2 border-t border-[var(--border)] pt-4">
          <Button type="button" onClick={onClose} disabled={busy}>
            Cancel
          </Button>
          <Button type="submit" variant="primary" disabled={busy}>
            {busy ? 'Saving…' : 'Save client'}
          </Button>
        </div>
      </form>
    </Drawer>
  );
}
