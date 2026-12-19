import { expect, test } from 'vitest';
import type { WyrdClient } from 'wyrd-ai';
import { clientCall } from './node.js';

const SERVER = 'http://wyrd.test';

/** A client whose `/auth/tenant` answers from `discovery` in turn, recording every URL it fetches. */
function fakeClient(...discovery: (() => Response)[]) {
  const fetched: string[] = [];
  const client = {
    serverUrl: SERVER,
    httpAuth: async (url: string) => {
      fetched.push(url);
      if (url === `${SERVER}/auth/tenant`) {
        const answer = discovery.shift();
        if (!answer) throw new Error('unexpected discovery');
        return answer();
      }
      return Response.json({});
    }
  } as unknown as WyrdClient;
  return { client, fetched, discoveries: () => fetched.filter((url) => url.endsWith('/auth/tenant')).length };
}

const tenant = (body: unknown) => () => Response.json(body);

test('a known tenant is mounted without discovery', async () => {
  const { client, fetched } = fakeClient();
  await clientCall(client, 'acme')('GET', '/cards');
  expect(fetched).toEqual([`${SERVER}/v1/tenants/acme/cards`]);
});

test('concurrent first calls share one discovery', async () => {
  const { client, fetched, discoveries } = fakeClient(tenant({ tenant: 'acme' }));
  const call = clientCall(client);
  await Promise.all([call('GET', '/a'), call('GET', '/b'), call('GET', '/c')]);
  expect(discoveries()).toBe(1);
  expect(fetched.filter((url) => url.startsWith(`${SERVER}/v1/tenants/acme/`))).toHaveLength(3);
});

test('a missing or invalid tenant fails and is never mounted', async () => {
  for (const body of [{}, { tenant: 'Not A Key' }, { tenant: 7 }]) {
    const { client, fetched } = fakeClient(tenant(body));
    await expect(clientCall(client)('GET', '/cards')).rejects.toThrow();
    expect(fetched).toEqual([`${SERVER}/auth/tenant`]);
  }
});

test('a failed discovery is discarded and the next call retries', async () => {
  const { client, fetched, discoveries } = fakeClient(
    () => Response.json({ code: 'WYRD_AUTH_503_UNAVAILABLE', title: 'Unavailable' }, { status: 503 }),
    tenant({ tenant: 'acme' })
  );
  const call = clientCall(client);
  await expect(call('GET', '/cards')).rejects.toThrow('WYRD_AUTH_503_UNAVAILABLE');
  await call('GET', '/cards');
  expect(discoveries()).toBe(2);
  expect(fetched.at(-1)).toBe(`${SERVER}/v1/tenants/acme/cards`);
});
