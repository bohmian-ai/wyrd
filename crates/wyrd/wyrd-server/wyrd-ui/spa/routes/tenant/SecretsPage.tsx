/**
 * Settings › Secrets (`/t/$tenantKey/settings/secrets`), matching
 * `design/new_style/secrets`. One inventory of the credentials this workspace
 * stores, each changed only through the owner that holds it. Four reads start
 * in one wave and page, refuse and fail on their own, so an owner that cannot
 * be read says so and never looks empty. No read returns a stored value, and a
 * submitted one lives only in its open dialog.
 */
import { useState, type FormEvent, type ReactNode } from 'react';
import { Link, useNavigate, useSearch } from '@tanstack/react-router';
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import { KeyRound, Plus } from 'lucide-react';
import { PasswordInput, ReadFailed, Refused } from '@spa/components/settings/controls';
import { Facts, InspectorHeading, InspectorLayout, InspectorSection, PageBand } from '@spa/components/settings/inspector';
import {
  Button,
  CONTROL,
  Field,
  Input,
  LINK,
  Modal,
  Notice,
  SelectMenu,
  StatusBadge,
  Table,
  TableCell,
  TableHead,
  TableHeaderCell,
  TableRow,
  cn,
} from '@spa/components/ui/core';
import type {
  HumanConnectionView,
  HumanConnectionsResponse,
  OperatorConnectionView,
  ProviderCredentialUse,
  TrustedIssuerView,
  UpdateOperatorConnectionRequest,
} from '@spa/generated/contracts';
import {
  patchOperatorConnection,
  postRenewHumanConnection,
  postRenewOperatorConnection,
  postRenewProviderCredential,
  postRenewTrustedIssuer,
  postRevokeProviderCredential,
  putProviderCredential,
  putTrustedIssuerSecret,
} from '@spa/lib/http';
import { issuerHost } from '@spa/lib/account';
import { shownProblem } from '@spa/lib/problems';
import { currentData } from '@spa/lib/query';
import {
  humanConnectionsQueryOptions,
  operatorConnectionsQueryOptions,
  providerCredentialQueryOptions,
  providerCredentialsQueryOptions,
  queryKeys,
  trustedIssuersQueryOptions,
} from '@spa/lib/queries';
import { changeStep, type Setup } from '@spa/lib/sign-in';
import { useTenantSession } from './TenantLayout';

type Owner = 'provider' | 'operator' | 'sso' | 'issuer';
/** Each paged owner's cursor, beside the selected secret as `owner:key`. */
type Search = { keys?: string; connections?: string; issuers?: string; secret?: string };
type Change = 'replace' | 'renew' | 'revoke';

/** One stored credential as its owner projects it. */
type Secret = {
  readonly owner: Owner;
  /** The owner's own key: credential name, connection id, or issuer URL. */
  readonly key: string;
  readonly name: string;
  readonly kind: string;
  readonly source: string;
  readonly state: 'Active' | 'Revoked' | 'Disabled' | 'Staged';
  /** When the value was last replaced, where the owner records it. */
  readonly rotated?: string | null;
  readonly deployments?: readonly string[];
  readonly clientId?: string;
  /** What a replacement value is called. */
  readonly field: string;
  /** Whether Wyrd holds the value, so it can be replaced or have its encryption renewed. */
  readonly managed: boolean;
  /** Sends a replacement; absent where the value changes elsewhere. */
  readonly replace?: (tenant: string, value: string, username: string) => Promise<unknown>;
  /** Whether a replacement also needs a username. */
  readonly basic?: boolean;
  /** Where Sign-in changes this connection; `null` while another one is staged. */
  readonly setup?: Setup | null;
  readonly renew: (tenant: string) => Promise<unknown>;
};

const GROUPS: Record<Owner, string> = {
  provider: 'Gateway provider keys',
  operator: 'Notification connections',
  sso: 'Company SSO',
  issuer: 'Trusted issuers',
};
const PROVIDERS = [
  { value: 'openai', label: 'OpenAI' },
  { value: 'anthropic', label: 'Anthropic' },
  { value: 'gemini', label: 'Google Gemini' },
  { value: 'vertex', label: 'Google Vertex' },
] as const;
const DAY = new Intl.DateTimeFormat('en-US', { month: 'short', day: '2-digit', year: 'numeric', timeZone: 'UTC' });
const NEVER_SHOWN = 'Wyrd encrypts the value and never shows it again.';

const secretId = (secret: Secret) => `${secret.owner}:${secret.key}`;
const day = (value: string | null | undefined) => (value ? DAY.format(new Date(value)) : '—');

function providerSecret({ credential, deployments }: ProviderCredentialUse): Secret {
  const { name, provider, source, state } = credential;
  const managed = source === 'managed_secret';
  return {
    owner: 'provider',
    key: name,
    name,
    kind: PROVIDERS.find((each) => each.value === provider)?.label ?? provider,
    source: managed ? 'Managed by Wyrd' : 'environment' in source ? 'Environment' : 'External secret',
    state: state === 'active' ? 'Active' : 'Revoked',
    rotated: credential.rotated_at,
    deployments,
    field: 'API key',
    managed,
    replace: (tenant, secret) => putProviderCredential(tenant, { name, provider, source: { managed_secret: { secret } } }),
    renew: (tenant) => postRenewProviderCredential(tenant, name),
  };
}

/** The patch that replaces only this connection's credential, keeping its provider and scheme. */
function operatorPatch(view: OperatorConnectionView, value: string, username: string): UpdateOperatorConnectionRequest {
  if (view.provider === 'slack') return { provider: 'slack', bot_token: value };
  if (view.provider === 'pager_duty') return { provider: 'pager_duty', integration_key: value };
  const { auth } = view;
  if (auth.scheme === 'basic') return { provider: 'http', auth: { scheme: 'basic', username, password: value } };
  if (auth.scheme === 'header') return { provider: 'http', auth: { scheme: 'header', name: auth.name, value } };
  return { provider: 'http', auth: { scheme: 'bearer', token: value } };
}

function operatorSecret(view: OperatorConnectionView): Secret {
  const [kind, field] =
    view.provider === 'slack'
      ? ['Slack', 'Bot token']
      : view.provider === 'pager_duty'
        ? ['PagerDuty', 'Integration key']
        : ['HTTP', { bearer: 'Bearer token', basic: 'Password', header: 'Header value' }[view.auth.scheme]];
  return {
    owner: 'operator',
    key: view.connection_id,
    name: view.name,
    kind,
    source: 'Managed by Wyrd',
    state: view.status === 'active' ? 'Active' : 'Disabled',
    field,
    managed: true,
    basic: view.provider === 'http' && view.auth.scheme === 'basic',
    replace: (tenant, value, username) => patchOperatorConnection(tenant, view.connection_id, operatorPatch(view, value, username)),
    renew: (tenant) => postRenewOperatorConnection(tenant, view.connection_id),
  };
}

function ssoSecret(connections: HumanConnectionsResponse, view: HumanConnectionView): Secret {
  return {
    owner: 'sso',
    key: view.id,
    name: issuerHost(view.issuer),
    kind: 'Sign-in',
    source: 'Managed by Wyrd',
    state: view.state === 'Active' ? 'Active' : 'Staged',
    clientId: view.client_id,
    field: 'Client secret',
    managed: true,
    setup: changeStep(connections, view),
    renew: (tenant) => postRenewHumanConnection(tenant, view.id),
  };
}

function issuerSecret(view: TrustedIssuerView): Secret {
  return {
    owner: 'issuer',
    key: view.issuer,
    name: issuerHost(view.issuer),
    kind: 'Workload sign-in',
    source: 'Managed by Wyrd',
    state: 'Active',
    clientId: view.client_id,
    field: 'Client secret',
    managed: true,
    replace: (tenant, client_secret) => putTrustedIssuerSecret(tenant, view.issuer, { client_secret }),
    renew: (tenant) => postRenewTrustedIssuer(tenant, view.issuer),
  };
}

function SecretStatus({ state }: { state: Secret['state'] }) {
  return <StatusBadge tone={state === 'Active' ? 'ok' : state === 'Staged' ? 'warn' : 'neutral'}>{state}</StatusBadge>;
}

/** Reread every cached page of the owner whose secret changed, and nothing else. */
function useOwnerChanged(): (owner: Owner) => void {
  const { tenant, principal_id: viewer } = useTenantSession();
  const queryClient = useQueryClient();
  return (owner) =>
    void queryClient.invalidateQueries({
      queryKey: owner === 'sso' ? queryKeys.humanConnections(tenant, viewer) : queryKeys.secretsPrefix(tenant, viewer, owner),
    });
}

/** The dialog frame every credential change shares: its problem, its fields, and one submit. */
function ChangeDialog({
  title,
  action,
  danger,
  pending,
  error,
  onSubmit,
  onClose,
  children,
}: {
  title: string;
  action: string;
  danger?: boolean;
  pending: boolean;
  error: unknown;
  onSubmit: (form: FormData) => void;
  onClose: () => void;
  children: ReactNode;
}) {
  function submit(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    if (!pending) onSubmit(new FormData(event.currentTarget));
  }
  return (
    <Modal open onOpenChange={(open) => !open && !pending && onClose()} title={title}>
      <form onSubmit={submit} className="grid gap-4 text-[14px]">
        {error != null && <Refused problem={shownProblem(error)} />}
        {children}
        <div className="flex justify-end gap-2">
          <Button type="button" disabled={pending} onClick={onClose}>
            Cancel
          </Button>
          <Button type="submit" variant={danger ? 'danger' : 'primary'} disabled={pending}>
            {pending ? 'Saving…' : action}
          </Button>
        </div>
      </form>
    </Modal>
  );
}

/** Names every Gateway deployment a change to this key reaches. */
function Impact({ secret, effect }: { secret: Secret; effect: string }) {
  if (!secret.deployments?.length) return null;
  return <Notice tone="warn" title={secret.deployments.join(', ')} detail={effect} />;
}

function SecretChange({ secret, change, onDone, onClose }: { secret: Secret; change: Change; onDone: (said: string) => void; onClose: () => void }) {
  const { tenant } = useTenantSession();
  const changed = useOwnerChanged();
  const run = useMutation({
    // A submitted value is dropped with this dialog rather than kept in the mutation cache.
    gcTime: 0,
    mutationFn: async (form: FormData): Promise<unknown> => {
      if (change === 'revoke') return postRevokeProviderCredential(tenant, secret.key);
      if (change === 'renew') return secret.renew(tenant);
      return secret.replace?.(tenant, String(form.get('value')), String(form.get('username') ?? ''));
    },
    onSuccess: () => {
      changed(secret.owner);
      onDone(
        { replace: `${secret.name} replaced. The new value is in use.`, renew: `Encryption renewed for ${secret.name}. Its value is unchanged.`, revoke: `${secret.name} revoked.` }[
          change
        ],
      );
    },
  });
  const frame = { pending: run.isPending, error: run.error, onSubmit: (form: FormData) => run.mutate(form), onClose };

  if (change === 'revoke') {
    return (
      <ChangeDialog {...frame} title={`Revoke ${secret.name}?`} action="Revoke key" danger>
        <Impact secret={secret} effect="New calls through these deployments will stop." />
        <p className="m-0">Revocation is permanent. You cannot restore or replace this key.</p>
      </ChangeDialog>
    );
  }
  if (change === 'renew') {
    return (
      <ChangeDialog {...frame} title="Renew encryption?" action="Renew encryption">
        <p className="m-0">
          Wyrd will encrypt <b>{secret.name}</b> with a new data key. The stored value stays the same.
        </p>
      </ChangeDialog>
    );
  }
  return (
    <ChangeDialog {...frame} title={`Replace ${secret.name}`} action="Replace">
      <Impact secret={secret} effect="These deployments will use the replacement key." />
      {secret.basic && (
        <Field label="Username">
          <Input name="username" required autoComplete="off" />
        </Field>
      )}
      <Field label={`New ${secret.field.toLowerCase().replace('api', 'API')}`} hint={NEVER_SHOWN}>
        <PasswordInput name="value" required autoComplete="off" />
      </Field>
    </ChangeDialog>
  );
}

function AddProviderKey({ onDone, onClose }: { onDone: (said: string) => void; onClose: () => void }) {
  const { tenant } = useTenantSession();
  const changed = useOwnerChanged();
  const [provider, setProvider] = useState<string>(PROVIDERS[0].value);
  const add = useMutation({
    gcTime: 0,
    mutationFn: (form: FormData) =>
      putProviderCredential(tenant, {
        name: String(form.get('name')).trim(),
        provider,
        source: { managed_secret: { secret: String(form.get('value')) } },
      }),
    onSuccess: ({ name }) => {
      changed('provider');
      onDone(`${name} saved.`);
    },
  });
  return (
    <ChangeDialog title="Add provider key" action="Save key" pending={add.isPending} error={add.error} onSubmit={(form) => add.mutate(form)} onClose={onClose}>
      <Field label="Name" hint="An active managed key with this name is replaced.">
        <Input name="name" required autoComplete="off" />
      </Field>
      <div className="grid justify-items-start gap-1.5">
        <span className="text-[13px] font-medium">Provider</span>
        <SelectMenu ariaLabel="Provider" options={PROVIDERS} value={provider} onChange={setProvider} />
      </div>
      <Field label="API key" hint={NEVER_SHOWN}>
        <PasswordInput name="value" required autoComplete="off" />
      </Field>
    </ChangeDialog>
  );
}

function Action({ hint, separate, children }: { hint: string; separate?: boolean; children: ReactNode }) {
  return (
    <div className={cn('grid justify-items-start gap-1.5', separate && 'border-t border-[var(--border)] pt-4')}>
      {children}
      <p className="m-0 text-[13px] text-[var(--muted)]">{hint}</p>
    </div>
  );
}

function SecretInspector({ secret, onChange, onClose }: { secret: Secret; onChange: (change: Change) => void; onClose: () => void }) {
  const { tenant } = useTenantSession();
  return (
    <>
      <InspectorHeading title={secret.name} icon={KeyRound} onClose={onClose}>
        {GROUPS[secret.owner]}
        <SecretStatus state={secret.state} />
      </InspectorHeading>
      <Facts
        items={[
          [secret.owner === 'provider' ? 'Provider' : 'Used by', secret.kind],
          ['Source', secret.source],
          ...(secret.owner === 'provider' && secret.managed ? [['Last rotated', day(secret.rotated)] as const] : []),
          ...(secret.clientId ? [['Client ID', secret.clientId] as const] : []),
        ]}
      />
      {secret.deployments && (
        <InspectorSection title="Gateway deployments">
          <ul className="m-0 grid list-none gap-2 border-b border-[var(--border)] px-4 py-3 text-[13px]">
            {secret.deployments.length ? secret.deployments.map((name) => <li key={name}>{name}</li>) : <li className="text-[var(--muted)]">No deployment uses this key.</li>}
          </ul>
        </InspectorSection>
      )}
      <InspectorSection title="Credential actions">
        <div className="grid gap-4 p-4">
          {secret.state === 'Revoked' ? (
            <p className="m-0 text-[13px] text-[var(--muted)]">This key cannot be restored or replaced.</p>
          ) : (
            <>
              {!secret.managed && <p className="m-0 text-[13px] text-[var(--muted)]">Update the value at its source. Wyrd holds a reference.</p>}
              {secret.managed && secret.replace && (
                <Action hint={`Use a new ${secret.field.toLowerCase().replace('api', 'API')} immediately.`}>
                  <Button type="button" onClick={() => onChange('replace')}>
                    Replace
                  </Button>
                </Action>
              )}
              {secret.setup && (
                <Action
                  hint={secret.setup === 'candidate' ? 'Edit, test or activate the staged connection.' : 'Stage and test the replacement before it takes over.'}
                >
                  <Link to={`/t/${encodeURIComponent(tenant)}/settings/sign-in`} search={{ setup: secret.setup } as never} className={CONTROL}>
                    {secret.setup === 'candidate' ? 'Continue in Sign-in' : 'Replace in Sign-in'}
                  </Link>
                </Action>
              )}
              {secret.setup === null && (
                <p className="m-0 text-[13px] text-[var(--muted)]">A replacement is already staged. Activate or discard it before replacing this connection.</p>
              )}
              {secret.managed && (
                <Action hint="Change the encryption key. Keep the same value.">
                  <Button type="button" onClick={() => onChange('renew')}>
                    Renew encryption
                  </Button>
                </Action>
              )}
              {secret.owner === 'provider' && (
                <Action separate hint="Permanently stop new calls through this key.">
                  <Button type="button" variant="danger" onClick={() => onChange('revoke')}>
                    Revoke
                  </Button>
                </Action>
              )}
            </>
          )}
        </div>
      </InspectorSection>
    </>
  );
}

export default function SecretsPage() {
  const { tenant, principal_id: viewer } = useTenantSession();
  const navigate = useNavigate();
  const search = useSearch({ strict: false }) as Search;
  const [dialog, setDialog] = useState<Change | 'add' | null>(null);
  const [said, setSaid] = useState<string | null>(null);
  const base = `/t/${encodeURIComponent(tenant)}/settings/secrets`;

  const providers = useQuery(providerCredentialsQueryOptions(tenant, viewer, search.keys ?? null));
  const operators = useQuery(operatorConnectionsQueryOptions(tenant, viewer, search.connections ?? null));
  const connections = useQuery(humanConnectionsQueryOptions(tenant, viewer));
  const issuers = useQuery(trustedIssuersQueryOptions(tenant, viewer, search.issuers ?? null));

  // A link may name a provider key beyond the listed page; only then is that one key read.
  const linked = search.secret?.startsWith('provider:') ? search.secret.slice('provider:'.length) : '';
  const isBeyond = linked !== '' && providers.isSuccess && !providers.data.credentials.some(({ credential }) => credential.name === linked);
  const lookup = useQuery({ ...providerCredentialQueryOptions(tenant, viewer, linked), enabled: isBeyond });
  // A lookup that no longer applies still holds its cached answer, which must not stand in for the listed page.
  const beyond = isBeyond ? lookup : null;

  // A failed reread leaves no row, inspector or dialog acting on what was read before it.
  const company = currentData(connections);
  const groups = [
    { owner: 'provider', read: providers, rows: currentData(providers)?.credentials.map(providerSecret), page: 'keys', next: currentData(providers)?.next },
    { owner: 'operator', read: operators, rows: currentData(operators)?.connections.map(operatorSecret), page: 'connections', next: currentData(operators)?.next },
    {
      owner: 'sso',
      read: connections,
      // A public client stores no secret.
      rows: company && [company.active, company.candidate].flatMap((view) => (view && view.client_auth !== 'Public' ? [ssoSecret(company, view)] : [])),
    },
    { owner: 'issuer', read: issuers, rows: currentData(issuers)?.issuers.map(issuerSecret), page: 'issuers', next: currentData(issuers)?.next },
  ] as const;
  const selected = [...groups.flatMap(({ rows }) => rows ?? []), ...((beyond && currentData(beyond)?.credentials.map(providerSecret)) ?? [])].find(
    (secret) => secretId(secret) === search.secret,
  );

  // A confirmation closes with the secret it was opened for, and does not reopen by itself.
  if (dialog && dialog !== 'add' && !selected) setDialog(null);

  const select = (secret?: string) => {
    setSaid(null);
    void navigate({ to: base, search: { ...search, secret } as never, replace: true, resetScroll: false });
  };
  const close = () => setDialog(null);
  const done = (message: string) => {
    setSaid(message);
    close();
  };

  const inspector = selected ? (
    <SecretInspector secret={selected} onChange={setDialog} onClose={() => select()} />
  ) : (
    beyond?.error && (
      <>
        <InspectorHeading title={linked} icon={KeyRound} onClose={() => select()}>
          {GROUPS.provider}
        </InspectorHeading>
        <div className="p-4">
          <ReadFailed read={beyond} title="This key could not be read" />
        </div>
      </>
    )
  );

  return (
    <div className="flex min-h-full flex-col">
      <PageBand title="Secrets" detail="Stored values are never shown.">
        {providers.isSuccess && (
          <Button type="button" variant="primary" onClick={() => setDialog('add')}>
            <Plus size={14} aria-hidden="true" />
            Add provider key
          </Button>
        )}
      </PageBand>
      {said && (
        <div className="p-4">
          <Notice tone="ok" title={said} />
        </div>
      )}
      <InspectorLayout label="Secret details" inspector={inspector}>
        <Table aria-label="Secrets" className="min-w-[640px]">
          <TableHead>
            <tr>
              {['Name', 'Provider or use', 'Last rotated', 'Status'].map((column) => (
                <TableHeaderCell key={column}>{column}</TableHeaderCell>
              ))}
            </tr>
          </TableHead>
          {groups.map(({ owner, read, rows, ...paging }) => {
            const page = 'page' in paging ? paging : null;
            const paged = page && (search[page.page] || page.next);
            return (
              <tbody key={owner} aria-label={GROUPS[owner]}>
                <tr className="border-b border-[var(--border)] bg-[var(--declare-soft)]/50">
                  <th scope="rowgroup" colSpan={4} className="px-3 py-1.5 text-left text-[13px] font-semibold text-[var(--declare)]">
                    {GROUPS[owner]}
                  </th>
                </tr>
                {read.error && (
                  <tr>
                    <td colSpan={4} className="p-3">
                      <ReadFailed read={read} title={`${GROUPS[owner]} unavailable`} />
                    </td>
                  </tr>
                )}
                {!read.error && !rows?.length && (
                  <tr className="border-b border-[var(--border)]">
                    <TableCell colSpan={4} className="text-[13px] text-[var(--muted)]">
                      {rows ? 'None stored' : 'Reading…'}
                    </TableCell>
                  </tr>
                )}
                {!read.error &&
                  rows?.map((secret) => (
                    <TableRow key={secret.key} selected={secret === selected} onClick={() => select(secretId(secret))} className="h-[45px] cursor-pointer">
                      <TableCell>
                        <button type="button" className={cn(LINK, 'inline-flex items-center gap-2 font-semibold text-[var(--text)]')}>
                          <KeyRound size={15} aria-hidden="true" className="shrink-0 text-[var(--muted)]" />
                          {secret.name}
                        </button>
                      </TableCell>
                      <TableCell>{secret.kind}</TableCell>
                      <TableCell className="whitespace-nowrap">{day(secret.rotated)}</TableCell>
                      <TableCell>
                        <SecretStatus state={secret.state} />
                      </TableCell>
                    </TableRow>
                  ))}
                {paged && (
                  <tr className="border-b border-[var(--border)]">
                    <TableCell colSpan={4}>
                      <span className="flex gap-4">
                        {search[page.page] && (
                          <Link to={base} search={{ ...search, [page.page]: undefined } as never} resetScroll={false} className={LINK}>
                            First page
                          </Link>
                        )}
                        {page.next && (
                          <Link to={base} search={{ ...search, [page.page]: page.next } as never} resetScroll={false} className={LINK}>
                            {`More ${GROUPS[owner].toLowerCase()}`}
                          </Link>
                        )}
                      </span>
                    </TableCell>
                  </tr>
                )}
              </tbody>
            );
          })}
        </Table>
      </InspectorLayout>
      {dialog === 'add' && <AddProviderKey onDone={done} onClose={close} />}
      {dialog && dialog !== 'add' && selected && <SecretChange secret={selected} change={dialog} onDone={done} onClose={close} />}
    </div>
  );
}
