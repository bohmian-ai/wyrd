/**
 * The Gateway console: recorded usage, deployments, spending controls and model
 * prices, one per section of the shell's sidebar.
 *
 * Each page issues only its own reads. Unsaved control edits belong to this
 * component, so looking at another page does not lose them.
 */
import { useState } from 'react';
import type { GatewaySearch } from '@spa/lib/investigation';
import type { UtcRange } from '@spa/lib/time';
import { useTenantSession } from '@spa/routes/tenant/TenantLayout';
import { ControlsView, type ControlDrafts } from './ControlsView';
import { DeploymentsView } from './DeploymentsView';
import { OverviewView } from './OverviewView';
import { PricingView } from './PricingView';

export default function GatewayPage({ search }: { readonly search: GatewaySearch }) {
  const { tenant, principal_id } = useTenantSession();
  const [drafts, setDrafts] = useState<ControlDrafts>({});
  const page = { tenant, viewer: principal_id, base: `/t/${encodeURIComponent(tenant)}`, search };
  if (search.tab === 'deployments') return <DeploymentsView {...page} />;
  if (search.tab === 'controls') return <ControlsView {...page} drafts={drafts} onDrafts={setDrafts} />;
  if (search.tab === 'pricing') return <PricingView {...page} />;
  // The route gives Overview its window before this page mounts.
  return <OverviewView {...page} search={search as GatewaySearch & UtcRange} />;
}
