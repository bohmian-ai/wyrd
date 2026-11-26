import { compareVersions, failed, resolveRange, bucketFor, type CardSummary, type Loaded } from 'wyrd-ai-ui/loaders';
import { nodeExecutor } from 'wyrd-ai-ui/node';
import { nameVerifiers, readActivity, readObserved, readVerification, type Activity, type Attention, type Query, type Verdicts } from '$lib/overview';
import type { CardTypes } from 'wyrd-ai';
import type { PageServerLoad } from './$types';

/** How far back Home's action list, Service activity and verification read. */
const HOME_WINDOW = '6h';
/** The most Service rows Home lists; the rest are one link away in Cards. */
const HOME_SERVICES = 12;
/** How far back Home's Observe summary reads. */
const OBSERVE_WINDOW = '1h';

/** One Service family as Home lists it: its newest readable version and what was recorded under that exact version. */
export interface ServiceRow {
  readonly card: CardSummary;
  readonly activity: Activity | undefined;
  readonly verdicts: Verdicts | undefined;
}

/** One failed-verification group, with the exact Verifier it names when the viewer may read it. */
export interface ActionItem extends Attention {
  readonly verifier: { readonly name: string; readonly version: string } | undefined;
  /** The owner Service's name when Home lists it. */
  readonly service: string | undefined;
}

/**
 * Home for this tenant's viewer. The Card inventory, the Service families and
 * the last hour of spans are requested at once. As soon as the Service
 * listing arrives, one verification read for the listed Services gives both
 * the failed groups and each Service's verdicts, beside one read of their
 * root-span activity; the failed groups' Verifiers are named as soon as that
 * read arrives. Neither waits for the inventory or Observe. One refused or
 * failed read is its sections' state only. A session without a server client
 * (local development sign-in) reads nothing.
 */
export const load: PageServerLoad = async ({ locals, request }) => {
  const session = locals.browserSession;
  if (!session) return { home: undefined };
  const context = { executor: nodeExecutor(session.client(), (path) => session.api('GET', path)), signal: request.signal };
  const now = Date.now();
  const window = resolveRange({ last: HOME_WINDOW }, now);
  const observeWindow = resolveRange({ last: OBSERVE_WINDOW }, now);

  const inventoryRead = context.executor.run([{ op: 'cards.inventory' }], request.signal).then(([read]) => read);
  const observed = readObserved(context, observeWindow, bucketFor(observeWindow));
  const [servicesRead] = await context.executor.run([{ op: 'cards.list', kind: 'Service', limit: 200 }], request.signal);

  // The newest readable version of each family, newest family first; a refused listing lists none.
  const newest = new Map<string, CardSummary>();
  for (const card of servicesRead.ok ? servicesRead.value.items : []) {
    const held = newest.get(card.name);
    if (!held || compareVersions(card.version, held.version) < 0) newest.set(card.name, card);
  }
  const families = [...newest.values()].sort((a, b) => Date.parse(b.created_at) - Date.parse(a.created_at));
  const shown = families.slice(0, HOME_SERVICES);
  const uids = shown.map((card) => card.card_uid);
  const verificationRead = readVerification(context, window, { by: { workload: uids } });
  const attentionRead = verificationRead.then((read) => (read.state === 'populated' ? actions(context, read.data.attention, shown) : read.state === 'empty' ? { ...read, data: [] } : read));
  const [{ query: verificationQuery, ...verification }, { query: activityQuery, ...activity }, attention, inventoryResult, observe] = await Promise.all([
    verificationRead,
    readActivity(context, window, bucketFor(window), uids),
    attentionRead,
    inventoryRead,
    observed
  ]);

  const inventory: Loaded<CardTypes.CardInventoryResponse> = inventoryResult.ok ? { state: 'populated', data: inventoryResult.value } : failed(inventoryResult.problem);
  let services: Loaded<{ readonly rows: readonly ServiceRow[]; readonly families: number; readonly truncated: boolean }>;
  // A refused activity or verdict read is said beside the rows, never drawn as no activity.
  const signals = [activity, verification].find((read) => read.state === 'denied' || read.state === 'error') as Extract<Loaded<never>, { state: 'denied' | 'error' }> | undefined;
  if (!servicesRead.ok) services = failed(servicesRead.problem);
  else {
    const rows = shown.map((card) => ({
      card,
      activity: activity.state === 'populated' ? activity.data.get(card.card_uid) : undefined,
      verdicts: verification.state === 'populated' ? verification.data.verdicts.workload.get(card.card_uid) : undefined
    }));
    const data = { rows, families: families.length, truncated: servicesRead.value.next_cursor != null };
    services = rows.length ? { state: 'populated', data } : { state: 'empty', data, reason: 'No Service Card is registered that you may read.' };
  }
  const queries: Readonly<Record<'attention' | 'services', Query>> = { attention: verificationQuery, services: activityQuery };
  return { home: { window, checked: new Date(now).toISOString(), inventory, services, signals, attention, observe, queries } };
};

/** The failed-verification groups, each naming its exact Verifier and listed owner Service where readable. */
async function actions(context: Parameters<typeof nameVerifiers>[0], groups: readonly Attention[], listed: readonly CardSummary[]): Promise<Loaded<readonly ActionItem[]>> {
  if (groups.length === 0) return { state: 'empty', data: [], reason: 'No verification result failed in this range.' };
  const names = await nameVerifiers(context, groups.map((item) => item.verifier_card_uid));
  const owners = new Map(listed.map((card) => [card.card_uid, card.name]));
  return {
    state: 'populated',
    data: groups.map((item) => ({
      ...item,
      verifier: names.get(item.verifier_card_uid),
      service: item.workload_card_uid ? owners.get(item.workload_card_uid) : undefined
    }))
  };
}
