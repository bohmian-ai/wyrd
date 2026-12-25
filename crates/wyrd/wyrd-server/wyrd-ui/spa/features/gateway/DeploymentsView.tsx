/** Provider deployments: whether each admits calls, whom it serves, and the rules that name it. */
import { useEffect, useRef } from 'react';
import { useInfiniteQuery } from '@tanstack/react-query';
import { Link } from '@tanstack/react-router';
import { ArrowUpRight, ChevronRight, KeyRound, Lock, Route, Server, X } from 'lucide-react';
import { PagedRead } from '@spa/components/library';
import { Badge, EmptyState, LINK, MONO, StatusBadge, Table, TableCell, TableHead, TableHeaderCell, TableRow, cn } from '@spa/components/ui/core';
import { IconButton } from '@spa/features/observe/shared';
import type { FallbackRule, GatewayDeploymentState, GatewayFallbackPolicy } from '@spa/generated/contracts';
import type { GatewaySearch } from '@spa/lib/investigation';
import { gatewayDeploymentsViewQueryOptions } from '@spa/lib/queries';
import { OPERATION_LABEL, adapterLabel, credentialName, modelAddress } from './policy';
import { useGatewayNavigate, type GatewayPageProps } from './shared';

/** A deployment whose credential is missing or revoked cannot reach its provider at all. */
const refuses = ({ deployment, credential_state }: GatewayDeploymentState): boolean =>
  credentialName(deployment) !== null && credential_state !== 'active';

function DeploymentStatus({ state }: { readonly state: GatewayDeploymentState }) {
  if (refuses(state)) return <StatusBadge tone="danger">Refusing calls</StatusBadge>;
  if (state.cooling_down) return <StatusBadge tone="warn">Cooling down</StatusBadge>;
  return <StatusBadge tone="ok">Admitting calls</StatusBadge>;
}

const rowId = (name: string) => `gateway-deployment-${name}`;

export function DeploymentsView({ tenant, viewer, base, search }: GatewayPageProps) {
  const go = useGatewayNavigate(base);
  const query = useInfiniteQuery(gatewayDeploymentsViewQueryOptions(tenant, viewer));
  const states = query.data?.pages.flatMap(({ deployments }) => deployments) ?? [];
  const selected = states.find(({ deployment }) => deployment.name === search.deployment);

  const inspecting = search.deployment !== undefined && query.data !== undefined;

  const open = (name: string | undefined) => go({ tab: 'deployments', deployment: name });
  const close = () => open(undefined);
  // Closing returns to the row, which a narrow page hides while its deployment is open.
  const opened = useRef<string>(undefined);
  useEffect(() => {
    if (search.deployment === undefined && opened.current !== undefined) document.getElementById(rowId(opened.current))?.focus();
    opened.current = search.deployment;
  }, [search.deployment]);
  useEffect(() => {
    if (search.deployment === undefined) return;
    function onKeyDown(event: KeyboardEvent) {
      if (event.key === 'Escape' && !event.defaultPrevented) close();
    }
    window.addEventListener('keydown', onKeyDown);
    return () => window.removeEventListener('keydown', onKeyDown);
  });

  return (
    <div className={cn('grid h-full grid-rows-[minmax(0,1fr)]', inspecting && 'min-[1000px]:grid-cols-[minmax(0,1fr)_365px]')}>
      <section aria-label="Deployments" className={cn('min-w-0 overflow-y-auto', inspecting && 'max-[999px]:hidden')}>
        <header className="flex min-h-[54px] items-center gap-2 px-5">
          <h1 className="m-0 text-[15px] font-semibold">Deployments</h1>
          {query.data && (
            <Badge>
              {states.length}
              {query.hasNextPage && '+'}
            </Badge>
          )}
          <span className="ml-auto text-[12px] text-[var(--muted)] max-[760px]:hidden">Cooldown applies to this server</span>
        </header>
        <PagedRead query={query} loading="Loading deployments…" more="More deployments">
          {() =>
            states.length === 0 ? (
              <EmptyState title="No deployments" description="Callers can reach a provider once a deployment names it." />
            ) : (
              <Table>
                <TableHead className="border-t">
                  <tr>
                    <TableHeaderCell className="pl-[18px] text-left">Deployment</TableHeaderCell>
                    <TableHeaderCell className="text-left">Status</TableHeaderCell>
                    <TableHeaderCell className="text-left max-[760px]:hidden">Allowed models</TableHeaderCell>
                    <TableHeaderCell className="text-left max-[760px]:hidden">Access</TableHeaderCell>
                    <TableHeaderCell>
                      <span className="sr-only">Open</span>
                    </TableHeaderCell>
                  </tr>
                </TableHead>
                <tbody>
                  {states.map((state) => (
                    <DeploymentRow
                      key={state.deployment.name}
                      state={state}
                      selected={state.deployment.name === search.deployment}
                      onOpen={() => open(state.deployment.name)}
                    />
                  ))}
                </tbody>
              </Table>
            )
          }
        </PagedRead>
      </section>
      {inspecting && query.data && (
        <aside aria-label={`Deployment ${search.deployment}`} className="min-w-0 overflow-y-auto border-l border-[var(--border)] max-[999px]:border-l-0">
          <header className="flex min-h-[54px] items-center gap-2 border-b border-[var(--border)] px-5">
            <Server size={16} aria-hidden="true" className="text-[var(--declare)]" />
            <h2 className="m-0 min-w-0 flex-1 truncate text-[15px] font-semibold">{search.deployment}</h2>
            <IconButton label="Close deployment" onClick={close}>
              <X size={16} aria-hidden="true" />
            </IconButton>
          </header>
          {selected ? (
            <Inspector state={selected} fallback={query.data.pages[0].fallback} base={base} />
          ) : (
            <p className="m-0 px-5 py-4 text-[13px] text-[var(--muted)]">
              {query.hasNextPage ? 'This deployment is not among those loaded so far. Load more deployments to find it.' : 'This deployment no longer exists.'}
            </p>
          )}
        </aside>
      )}
    </div>
  );
}

function DeploymentRow({
  state,
  selected,
  onOpen,
}: {
  readonly state: GatewayDeploymentState;
  readonly selected: boolean;
  readonly onOpen: () => void;
}) {
  const { name, adapter, models, access } = state.deployment;
  return (
    <TableRow selected={selected} onClick={onOpen} className={cn('h-[60px] cursor-pointer', selected && 'shadow-[inset_3px_0_0_var(--declare)]')}>
      <TableCell className="pl-[18px]">
        <span className="flex items-center gap-2.5">
          <Server size={16} aria-hidden="true" className="shrink-0 text-[var(--declare)]" />
          <span className="min-w-0">
            {/* The row's own handler opens it, however the button is pressed. */}
            <button id={rowId(name)} type="button" aria-expanded={selected} className={cn(LINK, 'font-semibold text-[var(--text)] max-[760px]:[overflow-wrap:anywhere]')}>
              {name}
            </button>
            <small className="block text-[12px] text-[var(--muted)]">{adapterLabel(adapter)}</small>
          </span>
        </span>
      </TableCell>
      <TableCell>
        <DeploymentStatus state={state} />
      </TableCell>
      <TableCell className={cn(MONO, 'text-[12px] max-[760px]:hidden')}>
        {models ? (
          <>
            {models.slice(0, 2).map((model) => (
              <span key={model} className="block">
                {model}
              </span>
            ))}
            {models.length > 2 && <span className="text-[var(--muted)]">+ {models.length - 2} more</span>}
          </>
        ) : (
          <span className="font-sans text-[13px] text-[var(--muted)]">Any model</span>
        )}
      </TableCell>
      <TableCell className="max-[760px]:hidden">
        {access === 'open' ? (
          'Open'
        ) : (
          <span className="inline-flex items-center gap-1.5">
            <Lock size={13} aria-hidden="true" className="text-[var(--muted)]" />
            Granted only
          </span>
        )}
      </TableCell>
      <TableCell className="w-10 text-[var(--muted)]">
        <ChevronRight size={15} aria-hidden="true" />
      </TableCell>
    </TableRow>
  );
}

const BLOCK = 'grid gap-2 border-b border-[var(--border)] py-4 text-[13px] last:border-b-0';
const BLOCK_HEADING = 'm-0 text-[13px] font-semibold';

function Inspector({
  state,
  fallback,
  base,
}: {
  readonly state: GatewayDeploymentState;
  readonly fallback: GatewayFallbackPolicy;
  readonly base: string;
}) {
  const { deployment, credential_state, cooling_down } = state;
  const credential = credentialName(deployment);
  const rules = fallback.rules.filter(
    ({ scope, candidates }) =>
      candidates.some((candidate) => candidate.deployment === deployment.name) ||
      (scope !== 'global' && 'model' in scope && scope.model.model.deployment === deployment.name),
  );
  const link = (search: GatewaySearch, label: string) => (
    <Link to={`${base}/settings/gateway` as never} search={search as never} className={cn(LINK, 'inline-flex items-center gap-1.5 text-[13px]')}>
      {label}
      <ArrowUpRight size={14} aria-hidden="true" />
    </Link>
  );
  return (
    <div className="px-5">
      <section className={BLOCK}>
        <DeploymentStatus state={state} />
        <p className="m-0 text-[var(--muted)]">
          {refuses(state)
            ? 'The credential is missing or revoked, so calls cannot reach the provider.'
            : cooling_down
              ? 'After five consecutive qualifying failures, this server tries healthy candidates first for 30 seconds. A successful call clears cooldown.'
              : 'This server is sending calls to the provider.'}
        </p>
      </section>
      <section className={BLOCK}>
        <h3 className={BLOCK_HEADING}>Adapter</h3>
        <span>{adapterLabel(deployment.adapter)}</span>
        <h3 className={cn(BLOCK_HEADING, 'mt-2')}>Caller addresses</h3>
        <span className="flex flex-wrap gap-1.5">
          {(deployment.models ?? ['<model>']).map((model) => (
            <code key={model} className="rounded-sm bg-[var(--surface-2)] px-[7px] py-1 text-[12px] [overflow-wrap:anywhere]">
              {modelAddress({ deployment: deployment.name, model })}
            </code>
          ))}
        </span>
      </section>
      <section className={BLOCK}>
        <h3 className={BLOCK_HEADING}>Access</h3>
        <span className="font-medium">{deployment.access === 'open' ? 'Open' : 'Granted only'}</span>
        <p className="m-0 text-[var(--muted)]">
          {deployment.access === 'open'
            ? 'Any caller allowed to invoke the Gateway can use this deployment.'
            : 'Callers need a grant scoped to this deployment or one of its models.'}
        </p>
      </section>
      <section className={BLOCK}>
        <h3 className={BLOCK_HEADING}>Credential</h3>
        {credential === null ? (
          <span className="text-[var(--muted)]">None needed</span>
        ) : (
          <span className="flex items-center gap-2">
            <KeyRound size={14} aria-hidden="true" className="text-[var(--muted)]" />
            <code className="min-w-0 flex-1 truncate text-[12px]">{credential}</code>
            {credential_state === 'active' ? (
              <span className="text-[var(--ok-text)]">Active</span>
            ) : (
              <span className="text-[var(--danger-text)]">{credential_state === 'revoked' ? 'Revoked' : 'Missing'}</span>
            )}
          </span>
        )}
      </section>
      <section className={BLOCK}>
        <div className="flex items-center justify-between">
          <h3 className={BLOCK_HEADING}>Fallback rules</h3>
          {link({ tab: 'controls', section: 'fallback' }, 'Controls')}
        </div>
        {rules.length === 0 ? (
          <span className="text-[var(--muted)]">No rule names this deployment.</span>
        ) : (
          rules.map((rule, index) => <RuleSteps key={index} rule={rule} />)
        )}
      </section>
      <section className={BLOCK}>
        <span>{link({ tab: 'overview', deployment: deployment.name }, 'Recorded usage')}</span>
      </section>
    </div>
  );
}

function RuleSteps({ rule: { scope, candidates } }: { readonly rule: FallbackRule }) {
  const covers = scope === 'global' ? 'All other calls' : 'model' in scope ? modelAddress(scope.model.model) : OPERATION_LABEL[scope.operation.operation];
  const mark = 'inline-flex h-[21px] w-[21px] shrink-0 items-center justify-center rounded-full bg-[var(--declare-soft)] text-[11px] text-[var(--declare)]';
  return (
    <ol aria-label={`Fallback for ${covers}`} className="m-0 grid list-none gap-2 p-0">
      <li className="flex items-center gap-2">
        <span className={mark}>
          <Route size={13} aria-hidden="true" />
        </span>
        <code className="text-[12px] [overflow-wrap:anywhere]">{covers}</code>
      </li>
      {candidates.map((candidate, index) => (
        <li key={modelAddress(candidate)} className="flex items-center gap-2">
          <span className={mark}>{index + 1}</span>
          <code className="text-[12px] [overflow-wrap:anywhere]">{modelAddress(candidate)}</code>
        </li>
      ))}
    </ol>
  );
}
