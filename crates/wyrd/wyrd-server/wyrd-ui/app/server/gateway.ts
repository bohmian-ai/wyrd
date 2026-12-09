import type { Problem } from 'wyrd-ai-ui/loaders';
import { nodeExecutor } from 'wyrd-ai-ui/node';
import { frozenWindow, loadModels, modelCursor, type ModelPage, type Read } from '$lib/gateway';
import { readCursor } from '$lib/repositories-host';
import type { BrowserSession } from '$lib/server/auth/browser-sessions';
import { safeProblem } from '$lib/server/problem';
import { modelsKey } from '~/components/settings/gateway/Overview';

/**
 * One page of Gateway Overview's model table over `window`: the summary read
 * and its two enrichment reads, for the deployment and cursor `url` names.
 * Answers the key of what it read, so the page can tell which URL a table
 * belongs to. A read that threw is its safe problem, never an empty table.
 * The Gateway page's first load and its `gateway/models` paging route both
 * read through here.
 */
export async function modelsPage(session: BrowserSession, window: NonNullable<ReturnType<typeof frozenWindow>>, url: URL, signal: AbortSignal) {
  const after = modelCursor(readCursor(url.searchParams, 'after'));
  const before = after ? null : modelCursor(readCursor(url.searchParams, 'before'));
  const models = await loadModels(
    nodeExecutor(session.client(), (method, path, body) => session.api(method, path, body)),
    window,
    url.searchParams.get('deployment') || null,
    after ? { after } : before ? { before } : null,
    signal,
  ).catch((cause): Read<ModelPage> => ({ value: null, problem: safeProblem(cause) as Problem }));
  return { key: modelsKey(url.searchParams), models };
}
