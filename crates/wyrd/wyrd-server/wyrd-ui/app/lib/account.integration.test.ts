/** Drive Account directly on the bound Rust origin without the board proxy or Node host. */
import { chromium } from 'playwright';
import { expect, test } from 'vitest';
import { browserContext } from './board-test-support';

type Fixture = { server: string; humanPassword: string; tenants: [{ key: string; service: string }, ...unknown[]] };

test('Workspace shell keeps navigation and content within the viewport', async () => {
  const fixture = JSON.parse(process.env.WYRD_UI_BOARD ?? 'null') as Fixture;
  const chrome = await chromium.launch();
  try {
    const context = await chrome.newContext(browserContext);
    const page = await context.newPage();
    const errors: string[] = [];
    page.on('pageerror', (error) => errors.push(error.message));
    const tenant = fixture.tenants[0];
    const username = `${tenant.service}-human`;
    const account = new URL(`/t/${tenant.key}/settings/account`, fixture.server);
    const profile = new URL(`/v1/tenants/${tenant.key}/principals/me`, fixture.server);
    let profileReads = 0;
    page.on('request', (request) => {
      if (request.url() === profile.href && request.method() === 'GET') profileReads++;
    });
    const entry = await page.goto(account.href);
    expect(entry?.status()).toBe(200);
    await page.getByLabel('Username').fill(username);
    await page.getByLabel('Password').fill(fixture.humanPassword);
    const [response] = await Promise.all([
      page.waitForResponse(profile.href),
      page.getByRole('button', { name: 'Sign in', exact: true }).click(),
    ]);
    expect(response.status()).toBe(200);
    expect(await response.json()).toMatchObject({ tenant: tenant.key, username });
    await expect.poll(() => page.locator('main').innerText()).toContain(username);
    expect(page.url()).toBe(account.href);
    expect(profileReads).toBe(1);
    const fonts = await page.evaluate(async () => {
      const names = ['Inter', 'IBM Plex Mono', 'Caprasimo'];
      return Promise.all(names.map(async (name) => (await document.fonts.load(`14px "${name}"`, 'Wyrd')).length > 0));
    });
    expect(fonts).toEqual([true, true, true]);
    const dark = () => page.evaluate(() => document.documentElement.classList.contains('dark'));
    const initial = await dark();
    for (const mode of [initial, !initial]) {
      await page.setViewportSize(browserContext.viewport);
      if (mode !== initial) {
        await page.getByRole('button', { name: /^Signed in as / }).click();
        await page.getByRole('button', { name: /Switch to (light|dark) mode/ }).click();
        await page.keyboard.press('Escape');
      }
      await expect.poll(dark).toBe(mode);
      for (const width of [1440, 1280, 390]) {
        await page.setViewportSize({ width, height: 900 });
        await page.evaluate(() => document.fonts.ready.then(() => true));
        expect(await page.evaluate(() => document.documentElement.scrollWidth)).toBeLessThanOrEqual(width);
        const toggle = page.getByRole('button', { name: 'Navigation', exact: true });
        if (width < 1280) {
          await toggle.focus();
          await page.keyboard.press('Enter');
          await expect.poll(() => toggle.getAttribute('aria-expanded')).toBe('true');
        }
        const rail = page.getByRole('navigation').filter({ has: page.getByRole('link', { name: 'Verify', exact: true }) }).first();
        for (const name of ['Home', 'Registry', 'Verify', 'Review', 'Observe', 'Gateway', 'Bifrost', 'Settings']) {
          expect(await rail.getByRole('link', { name, exact: true }).isVisible(), name).toBe(true);
        }
        if (width < 1280) {
          await page.keyboard.press('Escape');
          await expect.poll(() => toggle.getAttribute('aria-expanded')).toBe('false');
          continue;
        }
        // The links may be inset inside the full-height rail.
        const railWidth = await rail.evaluate((nav) => {
          for (let element: Element | null = nav; element; element = element.parentElement) {
            const box = element.getBoundingClientRect();
            if (box.left === 0 && box.top === 0 && box.bottom >= innerHeight) return box.width;
          }
          return null;
        });
        expect.soft(railWidth).toBe(56);
        const body = await page.evaluate(() => [getComputedStyle(document.body).fontFamily, getComputedStyle(document.body).fontSize]);
        expect.soft(body[0]).toContain('Inter');
        expect.soft(body[1]).toBe('14px');
      }
    }
    expect(errors).toEqual([]);
  } finally {
    await chrome.close();
  }
}, 120_000);
