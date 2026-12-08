import { afterEach, expect, test, vi } from 'vitest';
import { loader as board } from '~/routes/gallery-board';
import { loader as gallery } from '~/routes/gallery';

afterEach(() => {
  vi.unstubAllEnvs();
});

/** The status a loader threw, or undefined when it answered. */
async function refusal(run: () => unknown): Promise<number | undefined> {
  try {
    await run();
    return undefined;
  } catch (thrown) {
    return thrown instanceof Response ? thrown.status : -1;
  }
}

const args = (name: string) => ({ params: { name }, request: new Request('http://localhost/'), context: {} }) as never;

test('the gallery and its boards answer only in development', async () => {
  expect(await refusal(gallery)).toBeUndefined();
  expect((await board(args('Cards'))).headers.get('content-type')).toBe('image/png');
  expect(await refusal(() => board(args('../secret')))).toBe(404);

  vi.stubEnv('DEV', false);
  vi.stubEnv('PROD', true);
  expect(await refusal(gallery)).toBe(404);
  expect(await refusal(() => board(args('Cards')))).toBe(404);
});
