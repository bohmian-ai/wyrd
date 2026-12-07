import { useState } from 'react';
import { Link, useLocation, useNavigate } from 'react-router';
import { Plus } from 'lucide-react';
import type { CardTypes, CredentialList } from 'wyrd-ai';
import { fmtAgo } from 'wyrd-ai-ui/format';
import { scopeLabel } from '$lib/access';
import { UrlDrawer } from '~/components/observe/Console';
import { CONTROL } from '~/components/repositories/parts';
import { Button, Field, Input, KeyValueList, Section } from '~/components/ui/primitives';
import { GrantFields } from './GrantFields';
import { useAccepted, type AccessFetcher } from './Outcome';
import { Mark, Pill, ROWS, Row } from './parts';

/** How a person is labelled: display name, else username or account name, else email. */
export const labelOf = (account: CardTypes.PrincipalSummary) => account.display_name ?? account.name ?? account.email ?? 'Account';

/** Up to two initials of the label. */
export const initialsOf = (account: CardTypes.PrincipalSummary) => {
  const label = labelOf(account).trim();
  return (/\s/.test(label) ? label.split(/\s+/).map((part) => part[0]).join('') : label).slice(0, 2).toUpperCase();
};

export const METHODS = { google: 'Google', github: 'GitHub', password: 'Password', sso: 'Company SSO' } as const;

/** A Service account's runtime family, if restricted to one. */
export const familyOf = (restriction: CardTypes.WorkloadRestriction | null | undefined) => (restriction?.mode === 'family' ? `${restriction.kind}/${restriction.name}` : null);

const keyState = (key: { revoked_at: string | null; expires_at: string | null }) => (key.revoked_at ? 'revoked' : key.expires_at && Date.parse(key.expires_at) <= Date.now() ? 'expired' : 'active');

/**
 * One account's drawer, for People and Service accounts: its status and
 * sign-in method or restriction, one server page of its Roles with scope and
 * source and the next page in the URL's `grants`, its keys, and Suspend in a
 * Danger zone. Every value is the server's; every control posts an access
 * action through the page's `fetcher`, and a successful grant or removal shows
 * the first grant page again. `summary` is the account's directory entry, when
 * it is on the loaded page; `close` is the page without this drawer.
 */
export function AccountDrawer({
  summary,
  selected,
  close,
  fetcher,
}: {
  summary: CardTypes.PrincipalSummary | undefined;
  selected: { access: CardTypes.AccessSummary; keys: CredentialList | null };
  close: string;
  fetcher: AccessFetcher;
}) {
  const [adding, setAdding] = useState(false);
  const location = useLocation();
  const navigate = useNavigate();
  const { access, keys } = selected;
  const name = summary ? labelOf(summary) : 'Account';
  const service = access.kind === 'service';
  const paged = new URLSearchParams(location.search).has('grants');
  /** This page at the grant page after `cursor`, or the first grant page. */
  const grantsAt = (cursor: string | null) => {
    const query = new URLSearchParams(location.search);
    if (cursor) query.set('grants', cursor);
    else query.delete('grants');
    return `${location.pathname}${query.size ? `?${query}` : ''}`;
  };
  const changed = useAccepted(fetcher, () => {
    if (paged) void navigate(grantsAt(null), { replace: true, preventScrollReset: true });
  });
  const principal = (
    <>
      <input type="hidden" name="principalId" value={access.principal_id} />
      <input type="hidden" name="principalKind" value={access.kind} />
    </>
  );

  return (
    <UrlDrawer title={name} close={close}>
      <div className="grid gap-4">
        <KeyValueList
          items={[
            ...(summary?.email ? [{ label: 'Email', value: summary.email }] : []),
            { label: 'Status', value: access.status === 'active' ? <Pill label="Active" /> : <Pill tone="off" label="Suspended" /> },
            ...(service
              ? [{ label: 'Restriction', value: <span data-runtime-family>{familyOf(access.workload_restriction) ? `${familyOf(access.workload_restriction)} · every release` : 'Not restricted to a Service'}</span> }]
              : summary?.authentication
                ? [
                    {
                      label: 'Signs in with',
                      value: (
                        <span className="inline-flex items-center gap-1.5">
                          <Mark method={summary.authentication} />
                          {METHODS[summary.authentication]}
                        </span>
                      ),
                    },
                  ]
                : []),
          ]}
        />

        <Section
          title="Roles"
          padded={false}
          aria-label={`Roles of ${name}`}
          actions={
            <Button type="button" size="xs" aria-expanded={adding} onClick={() => setAdding(!adding)}>
              <Plus className="h-3.5 w-3.5" aria-hidden="true" />
              Add role
            </Button>
          }
        >
          <div className={ROWS}>
            {access.grants.map((grant) => {
              const where = grant.scope === 'all' ? 'Whole workspace' : scopeLabel(grant.scope);
              return (
                <div key={grant.binding_id} data-binding={grant.binding_id}>
                  <Row title={grant.role} detail={`${where}${grant.source.kind === 'group' ? ` · Through group ${grant.source.name}` : grant.source.kind === 'provider' ? ' · from company sign-in' : ''}`}>
                    {grant.source.kind === 'direct' ? (
                      <fetcher.Form method="post" onSubmit={changed}>
                        <input type="hidden" name="intent" value="unbind" />
                        <input type="hidden" name="bindingId" value={grant.binding_id} />
                        <Button type="submit" size="xs" aria-label={`Remove ${grant.role} at ${where} from ${name}`}>
                          Remove
                        </Button>
                      </fetcher.Form>
                    ) : (
                      grant.source.kind === 'provider' && <span className="text-[12px] text-[var(--muted)]">Set at company sign-in</span>
                    )}
                  </Row>
                </div>
              );
            })}
            {!access.grants.length && <Row detail="No roles. This account can sign in but can do nothing." />}
            {(access.next_cursor || paged) && (
              <div data-grant-pages>
                <Row detail="Showing 50 roles at a time.">
                  {paged && (
                    <Link className={CONTROL} to={grantsAt(null)} preventScrollReset>
                      First 50 roles
                    </Link>
                  )}
                  {access.next_cursor && (
                    <Link className={CONTROL} to={grantsAt(access.next_cursor)} preventScrollReset>
                      Next 50 roles
                    </Link>
                  )}
                </Row>
              </div>
            )}
            {adding && (
              <fetcher.Form className="grid gap-3 p-4" method="post" aria-label={`Grant access to ${name}`} onSubmit={changed}>
                <input type="hidden" name="intent" value="grant" />
                {principal}
                <GrantFields />
                <div>
                  <Button type="submit" variant="primary">
                    Save role
                  </Button>
                </div>
              </fetcher.Form>
            )}
          </div>
        </Section>

        {keys && (
          <Section
            title="API keys"
            padded={false}
            aria-label={`Keys of ${name}`}
            actions={
              service &&
              access.status === 'active' && (
                <fetcher.Form method="post">
                  <input type="hidden" name="intent" value="issueKey" />
                  <input type="hidden" name="principalId" value={access.principal_id} />
                  <Button type="submit" size="xs">
                    <Plus className="h-3.5 w-3.5" aria-hidden="true" />
                    Issue key
                  </Button>
                </fetcher.Form>
              )
            }
          >
            <div className={ROWS}>
              {service && access.status !== 'active' && <Row detail="This account is suspended. Its keys are refused." />}
              {keys.credentials.map((key) => {
                const state = keyState(key);
                return (
                  <div key={key.id} data-key={key.id}>
                    <Row
                      title={<span className="font-mono text-[12.5px]">{key.prefix}…</span>}
                      detail={`Created ${fmtAgo(Date.parse(key.created_at))} · ${key.last_used_at ? `used ${fmtAgo(Date.parse(key.last_used_at))}` : 'never used'}${state === 'active' ? '' : ` · ${state}`}`}
                    >
                      {!key.revoked_at && (
                        <fetcher.Form method="post">
                          <input type="hidden" name="intent" value="revokeKey" />
                          <input type="hidden" name="principalId" value={access.principal_id} />
                          <input type="hidden" name="credentialId" value={key.id} />
                          <Button type="submit" size="xs" aria-label={`Revoke key ${key.prefix}`}>
                            Revoke
                          </Button>
                        </fetcher.Form>
                      )}
                    </Row>
                  </div>
                );
              })}
              {!keys.credentials.length && <Row detail={`No keys.${service ? ' To rotate, issue a new key, deploy it, then revoke the old one.' : ''}`} />}
            </div>
          </Section>
        )}

        {access.status === 'active' && (
          <Section title="Danger zone" className="border-[var(--danger)]/40">
            <fetcher.Form className="grid gap-3" method="post" aria-label={`Suspend ${name}`}>
              <input type="hidden" name="intent" value="suspend" />
              {principal}
              <div>
                <p className="m-0 text-[13px] font-medium text-[var(--text)]">Suspend {name}</p>
                <p className="m-0 mt-0.5 text-[12.5px] text-[var(--muted)]">
                  Ends their sessions and keys now and cancels their unfinished Verifier executions. Their roles are kept; a suspended account cannot be resumed here.
                </p>
              </div>
              <Field label="Reason" required>
                <Input name="reason" required maxLength={1024} autoComplete="off" placeholder="Recorded in the audit log; never a credential" />
              </Field>
              <div>
                <Button type="submit" variant="danger">
                  Suspend
                </Button>
              </div>
            </fetcher.Form>
          </Section>
        )}
      </div>
    </UrlDrawer>
  );
}
