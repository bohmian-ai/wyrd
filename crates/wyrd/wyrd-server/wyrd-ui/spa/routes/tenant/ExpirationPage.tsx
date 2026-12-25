/**
 * Settings › Data expiration (`/t/$tenantKey/settings/expiration`), matching
 * `design/new_style/expiration`. A cold load issues two reads in one wave: one
 * bounded page of tables and the workspace default. Opening a table reads
 * nothing. A table change replaces its own row from the server's answer; a
 * default change rereads the visible page and marks every other page stale.
 */
import { useState, type FormEvent } from 'react';
import { Link, useNavigate, useSearch } from '@tanstack/react-router';
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import { CircleAlert, Clock, Lock, Table2 } from 'lucide-react';
import { ReadFailed, Refused } from '@spa/components/settings/controls';
import { Facts, InspectorHeading, InspectorLayout, InspectorNote, InspectorSection, PageBand } from '@spa/components/settings/inspector';
import {
  Button,
  EmptyState,
  Input,
  LINK,
  Modal,
  Notice,
  SelectMenu,
  Table,
  TableCell,
  TableHead,
  TableHeaderCell,
  TableRow,
} from '@spa/components/ui/core';
import type { ExpirationHorizon, ExpirationUnit, TableExpirationList, TableExpirationView } from '@spa/generated/contracts';
import { formatAccountTimestamp, holdsPermission } from '@spa/lib/account';
import { fmtHorizon, retentionSource } from '@spa/lib/expiration';
import { deleteTableExpiration, putDefaultRetention, putTableExpiration } from '@spa/lib/http';
import { shownProblem } from '@spa/lib/problems';
import { currentData } from '@spa/lib/query';
import { defaultRetentionQueryOptions, profileQueryOptions, queryKeys, tableExpirationsQueryOptions } from '@spa/lib/queries';
import { useTenantSession } from './TenantLayout';

type Search = { cursor?: string; table?: string };
/** `inherit` stores no rule here, `period` stores a horizon, and `keep` stores a rule without one. */
type RuleKind = 'inherit' | 'period' | 'keep';
type Rule = { kind: RuleKind; amount: string; unit: ExpirationUnit };

const UNITS = [
  { value: 'days', label: 'days' },
  { value: 'months', label: 'months' },
] as const;
const LATER = 'Saving changes the rule. Background maintenance removes eligible whole partitions later. Older rows can stay longer.';

const tableId = (table: TableExpirationView) => `${table.namespace}.${table.name}`;
const inForce = (table: TableExpirationView) => (table.effective ? fmtHorizon(table.effective) : 'Indefinite');

function ruleLabel(table: TableExpirationView): string {
  if (table.owner === 'deployment') return 'Deployment';
  if (!table.policy) return 'Inherit';
  return table.policy.horizon ? fmtHorizon(table.policy.horizon) : 'Keep indefinitely';
}

/** The horizon a rule stores, or `null` until its amount is a whole number of at least one. */
function horizonOf(rule: Rule): ExpirationHorizon | null {
  const amount = Number(rule.amount);
  return Number.isSafeInteger(amount) && amount >= 1 ? { amount, unit: rule.unit } : null;
}

/** The rule choices, with the period's amount and unit under it while chosen. */
function RuleFields({
  name,
  choices,
  rule,
  onChange,
}: {
  name: string;
  choices: readonly (readonly [RuleKind, string])[];
  rule: Rule;
  onChange: (rule: Rule) => void;
}) {
  return (
    <fieldset className="m-0 grid gap-3 border-0 p-0">
      <legend className="sr-only">{name}</legend>
      {choices.map(([kind, label]) => (
        <div key={kind} className="grid gap-2">
          <label className="flex items-center gap-2 text-[14px] text-[var(--text)]">
            <input
              type="radio"
              name={name}
              checked={rule.kind === kind}
              onChange={() => onChange({ ...rule, kind })}
              className="m-0 h-4 w-4 accent-[var(--declare)]"
            />
            {label}
          </label>
          {kind === 'period' && rule.kind === 'period' && (
            <div className="flex items-center gap-2 pl-6">
              <Input
                type="number"
                min={1}
                step={1}
                required
                aria-label="Amount"
                className="w-[74px]"
                value={rule.amount}
                onChange={(event) => onChange({ ...rule, amount: event.currentTarget.value })}
              />
              <SelectMenu ariaLabel="Unit" options={UNITS} value={rule.unit} onChange={(unit) => onChange({ ...rule, unit })} />
            </div>
          )}
        </div>
      ))}
    </fieldset>
  );
}

/** Edits one table's rule. The caller keys it by the stored rule, so it always opens on what the server holds. */
function RuleEditor({ table, onSaved, onClose }: { table: TableExpirationView; onSaved: (table: TableExpirationView) => void; onClose: () => void }) {
  const { tenant } = useTenantSession();
  const stored = table.policy;
  const start = stored?.horizon ?? table.effective;
  const [rule, setRule] = useState<Rule>({
    kind: !stored ? 'inherit' : stored.horizon ? 'period' : 'keep',
    amount: String(start?.amount ?? 90),
    unit: start?.unit ?? 'days',
  });
  const save = useMutation({
    mutationFn: () =>
      rule.kind === 'inherit'
        ? deleteTableExpiration(tenant, table.namespace, table.name)
        : putTableExpiration(tenant, table.namespace, table.name, { horizon: rule.kind === 'keep' ? null : horizonOf(rule) }),
    onSuccess: onSaved,
  });
  const incomplete = rule.kind === 'period' && !horizonOf(rule);

  function submit(event: FormEvent) {
    event.preventDefault();
    if (!incomplete && !save.isPending) save.mutate();
  }

  return (
    <InspectorSection title="Edit table rule">
      <form onSubmit={submit}>
        <div className="grid gap-4 p-4">
          {save.error && <Refused problem={shownProblem(save.error)} />}
          <RuleFields
            name="Table rule"
            choices={[
              ['inherit', 'Inherit default'],
              ['period', 'Set a period'],
              ['keep', 'Keep indefinitely'],
            ]}
            rule={rule}
            onChange={setRule}
          />
        </div>
        <InspectorNote icon={Clock}>{LATER}</InspectorNote>
        <div className="flex justify-end gap-2 p-4">
          <Button type="button" onClick={onClose}>
            Cancel
          </Button>
          <Button type="submit" variant="primary" disabled={incomplete || save.isPending}>
            {save.isPending ? 'Saving…' : rule.kind === 'inherit' ? 'Use default' : 'Save rule'}
          </Button>
        </div>
      </form>
    </InspectorSection>
  );
}

function DefaultDialog({ stored, onClose }: { stored: ExpirationHorizon | null; onClose: () => void }) {
  const { tenant, principal_id: viewer } = useTenantSession();
  const queryClient = useQueryClient();
  const [rule, setRule] = useState<Rule>({ kind: stored ? 'period' : 'inherit', amount: String(stored?.amount ?? 90), unit: stored?.unit ?? 'days' });
  const save = useMutation({
    mutationFn: () => putDefaultRetention(tenant, { horizon: rule.kind === 'period' ? horizonOf(rule) : null }),
    onSuccess: (saved) => {
      queryClient.setQueryData(queryKeys.defaultRetention(tenant, viewer), saved);
      void queryClient.invalidateQueries({ queryKey: queryKeys.tableExpirationsPrefix(tenant, viewer) });
      onClose();
    },
  });
  const incomplete = rule.kind === 'period' && !horizonOf(rule);

  function submit(event: FormEvent) {
    event.preventDefault();
    if (!incomplete && !save.isPending) save.mutate();
  }

  return (
    <Modal
      open
      onOpenChange={(open) => !open && !save.isPending && onClose()}
      title="Workspace default"
      subtitle="Applies to all workspace-managed tables without a table rule, including tables on other pages."
    >
      <form onSubmit={submit} className="grid gap-4">
        {save.error && <Refused problem={shownProblem(save.error)} />}
        <RuleFields
          name="Workspace default"
          choices={[
            ['period', 'Set a period'],
            ['inherit', 'Use each table’s default'],
          ]}
          rule={rule}
          onChange={setRule}
        />
        <p className="m-0 text-[13px] text-[var(--muted)]">
          Without a table default, data stays indefinitely unless the deployment sets a maximum. Table minimums still apply.
        </p>
        <Notice title="Data is removed later" detail={LATER} />
        <div className="flex justify-end gap-2">
          <Button type="button" disabled={save.isPending} onClick={onClose}>
            Cancel
          </Button>
          <Button type="submit" variant="primary" disabled={incomplete || save.isPending}>
            {save.isPending ? 'Saving…' : 'Save default'}
          </Button>
        </div>
      </form>
    </Modal>
  );
}

function TableInspector({
  table,
  editable,
  onSaved,
  onClose,
}: {
  table: TableExpirationView;
  editable: boolean;
  onSaved: (table: TableExpirationView) => void;
  onClose: () => void;
}) {
  const { reason } = retentionSource(table);
  const optional = (label: string, horizon: ExpirationHorizon | null | undefined) => (horizon ? [[label, fmtHorizon(horizon)] as const] : []);
  return (
    <>
      <InspectorHeading title={tableId(table)} onClose={onClose}>
        Bifrost table
      </InspectorHeading>
      <Facts
        items={[
          ['In force now', inForce(table)],
          ['Table rule', ruleLabel(table)],
          ...(table.policy ? [['Updated', formatAccountTimestamp(table.policy.updated_at)] as const] : []),
          ...optional('Workspace default', table.tenant_default),
          ...optional('Table default', table.owner === 'tenant' ? table.default : null),
          ...optional('Table minimum', table.minimum),
          ...optional('Deployment maximum', table.ceiling),
        ]}
      />
      {reason && <InspectorNote icon={CircleAlert}>{reason}</InspectorNote>}
      {table.owner === 'tenant' && editable && (
        <RuleEditor key={`${tableId(table)}:${table.policy?.updated_at ?? ''}`} table={table} onSaved={onSaved} onClose={onClose} />
      )}
    </>
  );
}

export default function ExpirationPage() {
  const { tenant, principal_id: viewer } = useTenantSession();
  const queryClient = useQueryClient();
  const navigate = useNavigate();
  const { cursor, table: selectedId } = useSearch({ strict: false }) as Search;
  const [editingDefault, setEditingDefault] = useState(false);
  const base = `/t/${encodeURIComponent(tenant)}/settings/expiration`;

  const page = useQuery(tableExpirationsQueryOptions(tenant, viewer, cursor ?? null));
  const fallback = useQuery(defaultRetentionQueryOptions(tenant, viewer));
  const profile = useQuery(profileQueryOptions(tenant, viewer));
  const editable = holdsPermission(currentData(profile)?.permissions ?? [], 'table_expiration:write');
  const stored = currentData(fallback);
  const tables = currentData(page)?.tables;
  const selected = tables?.find((table) => tableId(table) === selectedId);

  const select = (table?: string) => void navigate({ to: base, search: { cursor, table } as never, replace: true, resetScroll: false });

  /** Replaces the one row the server just answered with; no page is reread. */
  function rowSaved(saved: TableExpirationView) {
    queryClient.setQueryData<TableExpirationList>(queryKeys.tableExpirations(tenant, viewer, cursor ?? null), (held) =>
      held && { ...held, tables: held.tables.map((table) => (tableId(table) === tableId(saved) ? saved : table)) },
    );
  }

  return (
    <div className="flex min-h-full flex-col">
      <PageBand title="Data expiration" detail="Rules apply to Bifrost tables. Cards and standalone files are unaffected.">
        <span className="text-[var(--muted)]">Workspace default</span>
        <b data-testid="workspace-default" className="font-semibold">
          {stored ? (stored.horizon ? fmtHorizon(stored.horizon) : 'Each table’s default') : fallback.error ? 'Unavailable' : '…'}
        </b>
        {stored && editable && (
          <Button type="button" onClick={() => setEditingDefault(true)}>
            Edit default
          </Button>
        )}
      </PageBand>
      {(fallback.error || profile.error) && (
        <div className="grid gap-3 p-4">
          {fallback.error && <ReadFailed read={fallback} title="The workspace default could not be read" />}
          {profile.error && <ReadFailed read={profile} title="Your permissions could not be read, so rules cannot be changed" />}
        </div>
      )}
      {page.error ? (
        <div className="p-4">
          <ReadFailed read={page} title="Table rules could not be read" />
        </div>
      ) : !tables ? (
        <EmptyState title="Reading tables…" />
      ) : (
        <InspectorLayout
          label="Table expiration"
          inspector={selected && <TableInspector table={selected} editable={editable} onSaved={rowSaved} onClose={() => select()} />}
        >
          {tables.length === 0 ? (
            <EmptyState title="No tables expire data yet" description="Tables appear here once this workspace registers them." />
          ) : (
            <Table aria-label="Data expiration" className="min-w-[640px]">
              <TableHead>
                <tr>
                  {['Table', 'Table rule', 'In force', 'Determined by'].map((column) => (
                    <TableHeaderCell key={column}>{column}</TableHeaderCell>
                  ))}
                </tr>
              </TableHead>
              <tbody>
                {tables.map((table) => {
                  const id = tableId(table);
                  const Icon = table.owner === 'deployment' ? Lock : Table2;
                  return (
                    <TableRow key={id} selected={table === selected} onClick={() => select(id)} className="h-[49px] cursor-pointer">
                      <TableCell>
                        <button type="button" className={`${LINK} inline-flex items-center gap-2 font-normal text-[var(--text)]`}>
                          <Icon size={15} aria-hidden="true" className="shrink-0 text-[var(--muted)]" />
                          {id}
                        </button>
                      </TableCell>
                      <TableCell className="whitespace-nowrap">{ruleLabel(table)}</TableCell>
                      <TableCell className="font-semibold whitespace-nowrap text-[var(--declare)]">{inForce(table)}</TableCell>
                      <TableCell className="whitespace-nowrap text-[var(--muted)]">{retentionSource(table).label}</TableCell>
                    </TableRow>
                  );
                })}
              </tbody>
            </Table>
          )}
          {(cursor || page.data?.next_cursor) && (
            <nav aria-label="Pages" className="flex gap-4 px-4 py-3">
              {cursor && (
                <Link to={base} search={{} as never} className={LINK}>
                  First page
                </Link>
              )}
              {page.data?.next_cursor && (
                <Link to={base} search={{ cursor: page.data.next_cursor } as never} className={LINK}>
                  More tables
                </Link>
              )}
            </nav>
          )}
        </InspectorLayout>
      )}
      {editingDefault && stored && editable && <DefaultDialog stored={stored.horizon ?? null} onClose={() => setEditingDefault(false)} />}
    </div>
  );
}
