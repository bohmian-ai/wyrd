/**
 * Shared real-browser Chromium setup and human-user test helpers for
 * `tests/*.integration.test.ts`. No BFF startup, no Node proxy, no SQL parsing.
 * Callers own navigation, assertions, and per-suite lifecycle.
 */
import type { Page } from 'playwright';

/** Standard desktop Chrome user agent used across Chromium integration contexts. */
export const userAgent =
  'Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0 Safari/537.36';

/** Default desktop Playwright context options (1440×900). */
export const browserContext = { viewport: { width: 1440, height: 900 }, userAgent };

/**
 * Create a local human User through the tenant's headless admin API key.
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
): Promise<string> {
  const exchanged = await fetch(`${serverUrl}/auth/token`, {
    method: 'POST',
    body: new URLSearchParams({
      grant_type: 'urn:ietf:params:oauth:grant-type:token-exchange',
      subject_token: adminKey,
      subject_token_type: 'urn:wyrd:oauth:token-type:api_key',
    }),
  });
  if (exchanged.status !== 200) {
    throw new Error(`Token exchange failed (${exchanged.status}): ${await exchanged.text()}`);
  }
  const { access_token } = (await exchanged.json()) as { access_token: string };
  const created = await fetch(`${serverUrl}/v1/tenants/${tenantKey}/principals/users`, {
    method: 'POST',
    headers: {
      'x-wyrd-access-token': `Bearer ${access_token}`,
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
  if (!assignments.length) {
    const { principal_id } = (await created.json()) as { principal_id: string };
    const access = await fetch(`${serverUrl}/v1/tenants/${tenantKey}/principals/${principal_id}/access`, {
      headers: { 'x-wyrd-access-token': `Bearer ${access_token}` },
    });
    if (access.status !== 200) {
      throw new Error(`Reading user access failed (${access.status}): ${await access.text()}`);
    }
    const { grants } = (await access.json()) as { grants: Array<{ binding_id: string }> };
    for (const grant of grants) {
      const removed = await fetch(`${serverUrl}/v1/tenants/${tenantKey}/access/bindings/${grant.binding_id}`, {
        method: 'DELETE',
        headers: { 'x-wyrd-access-token': `Bearer ${access_token}`, 'idempotency-key': crypto.randomUUID() },
      });
      if (removed.status !== 200) {
        throw new Error(`Removing binding failed (${removed.status}): ${await removed.text()}`);
      }
    }
  }
  return username;
}

/** Submit the human password sign-in form currently rendered on `page`. */
export async function submitPasswordLogin(page: Page, username: string, password: string): Promise<void> {
  await page.getByLabel('Username').fill(username);
  await page.getByLabel('Password', { exact: true }).fill(password);
  await page.getByRole('button', { name: 'Sign in', exact: true }).click();
}
