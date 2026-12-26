// @vitest-environment node
import { expect, test } from 'vitest';
import { QueryClient } from '@tanstack/react-query';
import { invalidateAccess, principalChoicesQueryOptions, principalsQueryOptions } from './queries';

test('a new Service account makes the principals Gateway offers stale, and only for its own viewer', async () => {
  const client = new QueryClient();
  const choices = (viewer: string) => principalChoicesQueryOptions('acme', viewer).queryKey;
  for (const viewer of ['admin', 'other']) client.setQueryData(choices(viewer), { pages: [], pageParams: [] });
  // The directory and the choices hold different shapes, so they never share an entry.
  expect(client.getQueryData(principalsQueryOptions('acme', 'admin', { kind: 'service' }).queryKey)).toBeUndefined();
  await invalidateAccess(client, 'acme', 'admin', ['accounts', 'counts']);
  expect(client.getQueryState(choices('admin'))?.isInvalidated).toBe(true);
  expect(client.getQueryState(choices('other'))?.isInvalidated).toBe(false);
});
