/** How a table's retention reads: the period in force and which rule decided it. */
import type { ExpirationHorizon, TableExpirationView } from '@spa/generated/contracts';

type Horizon = ExpirationHorizon | null | undefined;

/** A retention period in words → "1 day" / "13 months". */
export function fmtHorizon(horizon: ExpirationHorizon): string {
  return `${horizon.amount} ${horizon.amount === 1 ? horizon.unit.slice(0, -1) : horizon.unit}`;
}

/** How long the server keeps `table`'s data now. */
export const inForce = (table: TableExpirationView): string => (table.effective ? fmtHorizon(table.effective) : 'Indefinite');

const same = (a: Horizon, b: Horizon) => (a?.amount ?? null) === (b?.amount ?? null) && (a?.unit ?? null) === (b?.unit ?? null);

/** Which rule decided the period the server enforces, and why when it overrides the workspace's own choice. */
export function retentionSource(table: TableExpirationView): { label: string; reason?: string } {
  if (table.owner === 'deployment') return { label: 'Deployment', reason: 'The deployment controls how long this table keeps data.' };
  const chosen = table.policy ? table.policy.horizon : (table.tenant_default ?? table.default);
  if (!same(table.effective, chosen)) {
    if (table.minimum && same(table.effective, table.minimum)) {
      return {
        label: `Minimum ${fmtHorizon(table.minimum)}`,
        reason: `This table keeps data for at least ${fmtHorizon(table.minimum)}, which takes precedence over a shorter period.`,
      };
    }
    if (table.ceiling) {
      return {
        label: `Maximum ${fmtHorizon(table.ceiling)}`,
        reason: `The deployment limits retention to ${fmtHorizon(table.ceiling)}, even if you choose to keep data indefinitely.`,
      };
    }
  }
  if (table.policy) return { label: 'Table rule' };
  if (table.tenant_default) return { label: 'Workspace default' };
  return { label: table.default ? 'Table default' : 'No rule' };
}
