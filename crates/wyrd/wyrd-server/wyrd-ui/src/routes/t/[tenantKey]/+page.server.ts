import { compareVersions, failed, loadStatStrip, resolveRange, bucketFor, type CardSummary, type Loaded, type StatStripProps } from 'wyrd-ai-ui/loaders';
import { nodeExecutor } from 'wyrd-ai-ui/node';
import { nameVerifiers, readActivity, readAttention, readVerdicts, type Activity, type Attention, type Verdicts } from '$lib/overview';
import type { CardTypes } from 'wyrd-ai';
import type { PageServerLoad } from './$types';

/** How far back Home's action list, Service activity and verification read. */
const HOME_WINDOW = '6h';
/** The most Service rows Home lists; the rest are one link away in Cards. */
const HOME_SERVICES = 12;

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
 * Home for this tenant's viewer. Every section is its own read as the viewer:
 * the Card inventory, the Service families and what their newest versions
 * recorded, the failed-verification groups and the last hour of spans. One
 * refused or failed read is that section's state only. A session without a
 * server client (local development sign-in) reads nothing.
 */
export const load: PageServerLoad = async ({ locals, request }) => {
  const session = locals.browserSession;
  if (!session) return { home: undefined };
  const context = { executor: nodeExecutor(session.client()), signal: request.signal };
  const now = Date.now();
  const window = resolveRange({ last: HOME_WINDOW }, now);

  const [inventoryRead, servicesRead, attentionRead, observe] = await Promise.all([
    context.executor.run([{ op: 'cards.inventory' }], request.signal).then(([read]) => read),
    context.executor.run([{ op: 'cards.list', kind: 'Service', limit: 200 }], request.signal).then(([read]) => read),
    readAttention(context, window),
    loadStatStrip({ stats: ['spans', 'errors', 'duration_p95'], range: { last: '1h' } }, { ...context }) as Promise<StatStripProps>
  ]);

  const inventory: Loaded<CardTypes.CardInventoryResponse> = inventoryRead.ok ? { state: 'populated', data: inventoryRead.value } : failed(inventoryRead.problem);

  let services: Loaded<{ readonly rows: readonly ServiceRow[]; readonly families: number; readonly truncated: boolean }>;
  // A refused activity or verdict read is said beside the rows, never drawn as no activity.
  let signals: Extract<Loaded<never>, { state: 'denied' | 'error' }> | undefined;
  if (!servicesRead.ok) services = failed(servicesRead.problem);
  else {
    // The newest readable version of each family, newest family first.
    const newest = new Map<string, CardSummary>();
    for (const card of servicesRead.value.items) {
      const held = newest.get(card.name);
      if (!held || compareVersions(card.version, held.version) < 0) newest.set(card.name, card);
    }
    const families = [...newest.values()].sort((a, b) => Date.parse(b.created_at) - Date.parse(a.created_at));
    const shown = families.slice(0, HOME_SERVICES);
    const uids = shown.map((card) => card.card_uid);
    const [activity, verdicts] = await Promise.all([
      readActivity(context, window, bucketFor(window), uids),
      readVerdicts(context, window, 'workload_card_uid', { column: 'workload_card_uid', uids })
    ]);
    signals = [activity, verdicts].find((read) => read.state === 'denied' || read.state === 'error') as typeof signals;
    const rows = shown.map((card) => ({
      card,
      activity: activity.state === 'populated' ? activity.data.get(card.card_uid) : undefined,
      verdicts: verdicts.state === 'populated' ? verdicts.data.get(card.card_uid) : undefined
    }));
    const data = { rows, families: families.length, truncated: servicesRead.value.next_cursor != null };
    services = rows.length ? { state: 'populated', data } : { state: 'empty', data, reason: 'No Service Card is registered that you may read.' };
  }
  const listed = services.state === 'populated' ? services.data.rows : [];
  return { home: { window, inventory, services, signals, attention: await actions(context, attentionRead, listed), observe } };
};

/** The failed-verification groups, each naming its exact Verifier and listed owner Service where readable. */
async function actions(
  context: Parameters<typeof nameVerifiers>[0],
  read: Loaded<readonly Attention[]>,
  rows: readonly ServiceRow[]
): Promise<Loaded<readonly ActionItem[]>> {
  if (read.state !== 'populated') return read.state === 'empty' ? { ...read, data: [] } : read;
  const names = await nameVerifiers(context, read.data.map((item) => item.verifier_card_uid));
  const owners = new Map(rows.map((row) => [row.card.card_uid, row.card.name]));
  return {
    state: 'populated',
    data: read.data.map((item) => ({
      ...item,
      verifier: names.get(item.verifier_card_uid),
      service: item.workload_card_uid ? owners.get(item.workload_card_uid) : undefined
    }))
  };
}
