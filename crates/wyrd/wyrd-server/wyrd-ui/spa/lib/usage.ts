/** How each accepted-ingress source is named and drawn. */
import type { UsageSource } from '@spa/generated/contracts';

/** Every source's name, what the server counts in it, and its colour. */
export const SOURCES: Record<UsageSource, { readonly label: string; readonly counts: string; readonly color: string }> = {
  traces: { label: 'Traces', counts: 'Accepted spans', color: 'var(--declare)' },
  logs: { label: 'Logs', counts: 'Log records', color: 'var(--service-1)' },
  metrics: { label: 'Metrics', counts: 'Metric points', color: 'var(--service-2)' },
  verification: { label: 'Verification evidence', counts: 'Retained run evidence', color: 'var(--service-3)' },
  gateway: { label: 'Gateway', counts: 'Gateway records', color: 'var(--series-3)' },
  custom_data: { label: 'Custom data', counts: 'Rows in custom Bifrost tables', color: 'var(--series-5)' },
  other_managed: { label: 'Other managed data', counts: 'Other managed rows', color: 'var(--muted)' },
};
