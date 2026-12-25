/**
 * Shared real-browser Chromium setup, human-user provisioning, Mailpit
 * polling, proof-link parsing, and form submission helpers for
 * `tests/*.integration.test.ts`. No BFF startup, no Node proxy, no SQL parsing.
 * Callers own navigation, assertions, and per-suite lifecycle.
 */
import type { Page } from 'playwright';

/** Standard desktop Chrome user agent used across Chromium integration contexts. */
export const userAgent =
  'Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0 Safari/537.36';

/** Default desktop Playwright context options (1440×900). */
export const browserContext = { viewport: { width: 1440, height: 900 }, userAgent };

/** Identity returned by [`createHumanUser`]. */
export type CreatedHumanUser = {
  readonly username: string;
  readonly principalId: string;
};

/** Exchange a tenant API key for a short-lived bearer access token. */
export async function exchangeApiKey(serverUrl: string, apiKey: string, workloadUid?: string): Promise<string> {
  const exchanged = await fetch(`${serverUrl}/auth/token`, {
    method: 'POST',
    body: new URLSearchParams({
      grant_type: 'urn:ietf:params:oauth:grant-type:token-exchange',
      subject_token: apiKey,
      subject_token_type: 'urn:wyrd:oauth:token-type:api_key',
      ...(workloadUid && { workload_uid: workloadUid }),
    }),
  });
  if (exchanged.status !== 200) {
    throw new Error(`Token exchange failed (${exchanged.status}): ${await exchanged.text()}`);
  }
  const { access_token } = (await exchanged.json()) as { access_token: string };
  return access_token;
}

/**
 * Create a local human User through the tenant's headless admin API key,
 * returning both the canonical username and server-minted `principalId`.
 * When `assignments` is empty, creates with a temporary `viewer:all` grant and
 * deletes every resulting binding so the User holds zero grants.
 */
export async function createHumanUser(
  serverUrl: string,
  tenantKey: string,
  adminKey: string,
  username: string,
  password: string,
  assignments: Array<{ role: string; scope: unknown }>,
): Promise<CreatedHumanUser> {
  const accessToken = await exchangeApiKey(serverUrl, adminKey);
  const created = await fetch(`${serverUrl}/v1/tenants/${tenantKey}/principals/users`, {
    method: 'POST',
    headers: {
      'x-wyrd-access-token': `Bearer ${accessToken}`,
      'content-type': 'application/json',
      'idempotency-key': crypto.randomUUID(),
    },
    body: JSON.stringify({
      username,
      password,
      assignments: assignments.length ? assignments : [{ role: 'viewer', scope: 'all' }],
    }),
  });
  if (created.status >= 300) {
    throw new Error(`User creation failed (${created.status}): ${await created.text()}`);
  }
  const { principal_id: principalId } = (await created.json()) as { principal_id: string };
  if (!assignments.length) {
    const access = await fetch(`${serverUrl}/v1/tenants/${tenantKey}/principals/${principalId}/access`, {
      headers: { 'x-wyrd-access-token': `Bearer ${accessToken}` },
    });
    if (access.status !== 200) {
      throw new Error(`Reading user access failed (${access.status}): ${await access.text()}`);
    }
    const { grants } = (await access.json()) as { grants: Array<{ binding_id: string }> };
    for (const grant of grants) {
      const removed = await fetch(`${serverUrl}/v1/tenants/${tenantKey}/access/bindings/${grant.binding_id}`, {
        method: 'DELETE',
        headers: { 'x-wyrd-access-token': `Bearer ${accessToken}`, 'idempotency-key': crypto.randomUUID() },
      });
      if (removed.status !== 200) {
        throw new Error(`Removing binding failed (${removed.status}): ${await removed.text()}`);
      }
    }
  }
  return { username, principalId };
}

/** Submit the human password sign-in form currently rendered on `page`. */
export async function submitPasswordLogin(page: Page, username: string, password: string): Promise<void> {
  await page.getByLabel('Username').fill(username);
  await page.getByLabel('Password', { exact: true }).fill(password);
  await page.getByRole('button', { name: 'Sign in', exact: true }).click();
}

/** Poll Mailpit for the newest message addressed to `address` and return its text body. */
export async function newestMail(mailApi: string, address: string): Promise<string> {
  for (let attempt = 0; attempt < 100; attempt += 1) {
    const search = await fetch(`${mailApi}/api/v1/search?query=${encodeURIComponent(`to:"${address}"`)}`);
    const { messages } = (await search.json()) as { messages: Array<{ ID: string }> };
    if (messages.length) {
      const msg = await fetch(`${mailApi}/api/v1/message/${messages[0].ID}`);
      return ((await msg.json()) as { Text: string }).Text;
    }
    await new Promise((resolve) => setTimeout(resolve, 100));
  }
  throw new Error(`No mail arrived for ${address}`);
}

/** Return how many messages Mailpit currently holds for `address`. */
export async function mailCount(mailApi: string, address: string): Promise<number> {
  const search = await fetch(`${mailApi}/api/v1/search?query=${encodeURIComponent(`to:"${address}"`)}`);
  return ((await search.json()) as { messages: unknown[] }).messages.length;
}

/** Extract the `#proof=...` URL carried in a Wyrd onboarding/discovery/recovery email. */
export function extractProofLink(text: string): string {
  const match = /(https?:\/\/\S+#proof=\S+)/.exec(text)?.[1];
  if (!match) throw new Error('Expected proof link in email');
  return match;
}

/** Extract the one-time password-reset code carried in a Wyrd reset email. */
export function extractResetCode(text: string): string {
  const match = /paste this code there:\s+(\S+)/.exec(text)?.[1];
  if (!match) throw new Error('Expected reset code in email');
  return match;
}
