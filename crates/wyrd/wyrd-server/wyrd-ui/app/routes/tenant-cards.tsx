/**
 * The registry inventory. Filters and pages live in the URL, so Back from a
 * Card returns to the same rows. Rows and the next page are real links.
 */
import { useState } from 'react';
import { useLoaderData, useNavigate, useNavigation } from 'react-router';
import type { LoaderFunctionArgs } from 'react-router';
import type { ActionIntent, ActionState, CardRef } from 'wyrd-ai-ui/contract';
import { loadPanel, validateIntent, type CardInventoryInput, type CardInventoryProps, type Problem } from 'wyrd-ai-ui/loaders';
import { nodeExecutor } from 'wyrd-ai-ui/node';
import { requestable } from '$lib/access';
import { readInventory, writeDetail, writeInventory } from '$lib/cards-host';
import { AccessRequest } from '~/components/AccessRequest';
import { CardInventory } from '~/components/cards/CardInventory';
import { Crumbs } from '~/components/Crumbs';
import { BODY, ProblemNotice } from '~/components/repositories/parts';
import { PageHeader } from '~/components/ui/primitives';
import { requireTenantSession } from '~/server/session';

/**
 * The registry inventory as this tenant's browser session: one `cards.list`
 * page. The URL's filters pass the catalog schema first; an invalid one is
 * refused with no read.
 */
export async function loader({ params, request }: LoaderFunctionArgs) {
  const tenantKey = params.tenantKey ?? 'dev';
  const { session, url } = await requireTenantSession(tenantKey, request);
  const context = { executor: nodeExecutor(session.client(), (method, path, body) => session.api(method, path, body)), signal: request.signal };
  return { tenantKey, viewer: session.principalId, inventory: (await loadPanel('CardInventory', readInventory(url.searchParams), context)) as CardInventoryProps | Problem };
}

export const meta = () => [{ title: 'Cards · Wyrd' }];

export default function TenantCards() {
  const data = useLoaderData<typeof loader>();
  const navigate = useNavigate();
  const loading = useNavigation().state === 'loading';
  const base = `/t/${encodeURIComponent(data.tenantKey)}`;
  const [refused, setRefused] = useState<Record<string, ActionState>>({});
  const props = 'code' in data.inventory ? undefined : data.inventory;

  /** Opening a row and the next page are links; the filters are the only actions. */
  function onaction(intent: ActionIntent) {
    const valid = validateIntent('CardInventory', intent);
    if ('code' in valid) return setRefused({ [intent.name]: { state: 'error', problem: valid } });
    setRefused({});
    void navigate(link(valid) ?? `${base}/cards${writeInventory(valid.input as CardInventoryInput)}`, { preventScrollReset: true });
  }

  /** The URL of each navigation the inventory offers as a link. */
  function link(intent: ActionIntent): string | undefined {
    if (intent.name === 'card.open') return `${base}/cards/detail${writeDetail((intent.input as { card_ref: CardRef }).card_ref)}`;
    if (intent.name === 'cards.more') return `${base}/cards${writeInventory({ ...props?.input, ...(intent.input as { cursor: string }) })}`;
    return undefined;
  }

  return (
    <>
      <Crumbs items={[{ label: data.tenantKey }, { label: 'Cards' }]} />
      {props ? (
        <CardInventory {...props} actions={loading ? { 'cards.filter': { state: 'pending' } } : refused} onaction={onaction} link={link} />
      ) : (
        <>
          <PageHeader title="Cards" />
          <div className={BODY}>
            <ProblemNotice problem={data.inventory as Problem} />
          </div>
        </>
      )}
      {requestable(data.inventory) && (
        <div className="px-6 pb-8">
          <AccessRequest action="List Cards" />
        </div>
      )}
    </>
  );
}
