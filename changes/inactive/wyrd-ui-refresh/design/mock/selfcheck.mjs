// Real-browser self-check for the UI refresh design preview. Serves dist/ on an ephemeral localhost port with the
// Playwright wyrd-ui already installs and fails on any page error, console error, request outside dist/, or failed
// assertion. The canvas pages open at 1440px in both modes. The Settings and platform pages (Usage, Billing, LLM
// Gateway, Secrets, Performance) open at 390px and 1440px in both modes, and each is checked for identity, navigation,
// page width and its own states; a few journeys exercise the forms and tabs. The tenant Observe Overview opens at
// both widths and modes in each of its data states, and a journey drives its range, filters and links. `--shots` also writes full-page
// screenshots to a fresh temp directory. Service and Service charts (with the chart editor open) also open at 1440,
// 1000, 768 and 390px in both modes and must fit the window with readable chart cards and a reachable editor.
// Run after building: mise exec -C changes/active/wyrd-ui-refresh/design/mock -- node selfcheck.mjs [--shots]
import { createRequire } from 'node:module';
import { createServer } from 'node:http';
import { readFile, mkdtemp } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join, resolve, extname, dirname, sep } from 'node:path';
import { fileURLToPath } from 'node:url';

const here = dirname(fileURLToPath(import.meta.url));
const dist = join(here, 'dist');
const require = createRequire(join(here, '../../../../../crates/wyrd/wyrd-server/wyrd-ui/package.json'));
const { chromium } = require('playwright');

const types = { '.html': 'text/html', '.css': 'text/css', '.js': 'text/javascript', '.svg': 'image/svg+xml', '.woff2': 'font/woff2', '.woff': 'font/woff' };
const server = createServer(async (req, res) => {
  try {
    const path = resolve(dist, `.${decodeURIComponent(new URL(req.url, 'http://x').pathname)}`);
    if (!path.startsWith(dist + sep)) { res.writeHead(403).end(); return; }
    const body = await readFile(path);
    res.writeHead(200, { 'content-type': types[extname(path)] || 'application/octet-stream' }).end(body);
  } catch { res.writeHead(404).end(); }
}).listen(0, '127.0.0.1');
await new Promise((r) => server.once('listening', r));
const origin = `http://127.0.0.1:${server.address().port}/`;
const shots = process.argv.includes('--shots') ? await mkdtemp(join(tmpdir(), 'wyrd-ui-refresh-mock-')) : null;

/** The canvas pages: regression only, at desktop width; they are not required to fit a phone. */
const PAGES = ['home', 'service', 'service/charts', 'data', 'model', 'query', 'query?view=chart', 'query?view=chart&q=over-time', 'query?view=chart&q=tokens', 'query?view=details', 'elsewhere/Verify'];

const TENANT_NAV = ['People', 'Service accounts', 'Roles', 'Sign-in', 'Secrets', 'Integrations', 'LLM Gateway', 'Usage'];
const PLATFORM_NAV = ['Overview', 'Workspaces', 'Sign-in providers', 'Mail', 'Admins', 'Stored secrets', 'Performance'];
const MONEY = /\$|€|invoice|payment|visa|4242|overage|allowance|\bcaps?\b|hard cap/i;
const FT = 'ft:gpt-4.1-mini:acme:judge-v3';

/**
 * The admin pages. `env` is the preview's query string; `nav` the section that must be current; `check` runs
 * page-specific assertions and returns a list of problems.
 */
const ADMIN = [
  { name: 'usage-self-hosted', route: 'settings/usage', nav: 'Usage', check: async (p) => [
    ...(await absent(p, '[data-testid=plan]', 'self-hosted Usage shows a plan')),
    ...(await textLacks(p, 'main', MONEY, 'self-hosted Usage mentions caps, allowance or charges')),
    ...(await present(p, '[data-testid=retained]', 'retained storage')),
    ...(await csv(p)),
  ] },
  { name: 'usage-table', route: 'settings/usage?view=table&period=2026-10', nav: 'Usage', check: async (p) => [
    ...(await present(p, '[aria-label="Accepted ingress per day"] tbody tr', 'daily table rows')),
    ...(await textHas(p, '[data-testid=usage-freshness]', /Closed period/, 'October is closed')),
  ] },
  { name: 'usage-saas', env: 'deploy=saas', route: 'settings/usage', nav: 'Usage', check: async (p) => [
    ...(await present(p, '[data-testid=plan]', 'SaaS plan')),
    ...(await textHas(p, '[data-testid=plan]', /included ingress/, 'plan allowance')),
  ] },
  { name: 'usage-saas-admin-only', env: 'deploy=saas&billing=admin-only', route: 'settings/usage', nav: 'Usage', check: async (p) => [
    ...(await textHas(p, '[data-testid=plan]', /billing owners only/, 'charges withheld')),
    ...(await textLacks(p, 'main', /\$|invoice|visa|4242/i, 'admin-only Usage shows charges')),
  ] },
  { name: 'billing-self-hosted', route: 'settings/billing', nav: null, check: async (p) => [
    ...(await present(p, '[data-testid=billing-self-hosted]', 'self-hosted billing notice')),
    ...(await textLacks(p, 'main', /\$|invoice|payment|visa|4242/i, 'self-hosted Billing shows charges')),
    ...(await navLacks(p, 'Billing')),
  ] },
  { name: 'billing-denied', env: 'deploy=saas&billing=admin-only', route: 'settings/billing', nav: 'Billing', check: async (p) => [
    ...(await present(p, '[data-testid=billing-denied]', 'denied billing problem')),
    ...(await textLacks(p, 'main', /\$|INV-|visa|4242|payment method/i, 'denied Billing shows invoice or payment details')),
  ] },
  { name: 'billing-owner', env: 'deploy=saas', route: 'settings/billing?invoice=INV-2026-10', nav: 'Billing', check: async (p) => {
    const out = [...(await present(p, '[data-testid=estimate]', 'estimate')), ...(await present(p, '[data-testid=invoice-detail]', 'invoice detail')), ...(await present(p, '[data-testid=payment]', 'payment method'))];
    await p.getByRole('button', { name: 'Download PDF' }).click();
    out.push(...(await textHas(p, '[data-testid=billing-notice]', /Nothing was requested/, 'download stays local')));
    return out;
  } },
  { name: 'billing-hard-cap', env: 'deploy=saas&plan=hard-cap', route: 'settings/billing?invoice=INV-2026-09', nav: 'Billing', check: async (p) => [
    ...(await textHas(p, '[data-testid=estimate]', /Hard cap/, 'hard-cap policy')),
    ...(await textLacks(p, '[data-testid=invoice-detail]', /beyond allowance/i, 'a hard-capped invoice charges overage')),
  ] },
  { name: 'billing-overage-invoice', env: 'deploy=saas', route: 'settings/billing?invoice=INV-2026-09', nav: 'Billing', check: async (p) => textHas(p, '[data-testid=invoice-detail]', /beyond allowance/i, 'September overage line') },
  { name: 'usage-hard-cap', env: 'deploy=saas&plan=hard-cap', route: 'settings/usage?period=2026-09', nav: 'Usage', check: async (p) => capInvariant(p, 'hard-cap') },
  { name: 'usage-overage', env: 'deploy=saas', route: 'settings/usage?period=2026-09', nav: 'Usage', check: async (p) => capInvariant(p, 'overage') },
  { name: 'gateway-overview', route: 'settings/gateway?range=30d', nav: 'LLM Gateway', check: async (p) => [
    ...(await textHas(p, '[data-testid=gateway-stats]', /Known cost, USD[\s\S]*Known cost, EUR|Known cost, EUR[\s\S]*Known cost, USD/, 'USD and EUR kept apart')),
    ...(await unknownNotZero(p, `tr[data-model="${FT}"] [data-testid=cost]`)),
    ...(await tab(p, 'Overview')),
  ] },
  { name: 'gateway-overview-filtered', route: 'settings/gateway?range=24h&deployment=summaries', nav: 'LLM Gateway', check: async (p) => [
    ...(await count(p, 'tbody tr[data-model]', 1, 'one deployment row')),
    ...(await textLacks(p, '[data-testid=gateway-stats]', /EUR/, '24 hours has no EUR-priced calls')),
  ] },
  { name: 'gateway-deployments', route: 'settings/gateway?tab=deployments&d=vertex-batch', nav: 'LLM Gateway', check: async (p) => [
    ...(await tab(p, 'Deployments')),
    ...(await present(p, '[data-testid=deployment-detail] a[href*="settings/secrets"]', 'credential links to Secrets')),
    ...(await textHas(p, '[data-testid=deployment-detail]', /revoked/i, 'refusing deployment explains why')),
  ] },
  { name: 'gateway-controls', route: 'settings/gateway?tab=controls', nav: 'LLM Gateway', check: async (p) => [...(await tab(p, 'Controls')), ...(await textHas(p, 'main', /Preview\./, 'preview label'))] },
  { name: 'gateway-pricing', route: `settings/gateway?tab=pricing&model=${encodeURIComponent(FT)}`, nav: 'LLM Gateway', check: async (p) => [
    ...(await tab(p, 'Pricing')),
    ...(await unknownNotZero(p, `tr[data-model="${FT}"] [data-testid=price-input]`)),
    ...(await unknownNotZero(p, `tr[data-model="${FT}"] [data-testid=price-output]`)),
    ...(await textHas(p, '[data-testid=catalog]', /Hourly/, 'refresh cadence')),
  ] },
  { name: 'gateway-pricing-stale', env: 'catalog=stale', route: 'settings/gateway?tab=pricing', nav: 'LLM Gateway', check: async (p) => textHas(p, '[data-testid=catalog]', /last good snapshot/, 'stale catalog') },
  { name: 'secrets', route: 'settings/secrets?key=openai-prod', nav: 'Secrets', check: async (p) => [
    ...(await present(p, 'tr.selected[data-secret="openai-prod"]', 'linked secret highlighted')),
    ...(await present(p, 'tr[data-secret="openai-prod"] a[href*="settings/gateway"]', 'Secrets links back to Gateway')),
  ] },
  { name: 'settings-reference', route: 'settings/people', nav: 'People', check: async (p) => present(p, '[data-testid=reference]', 'reference notice') },
  ...['overview', 'memory', 'verification', 'bifrost', 'gateway'].map((section) => ({
    name: `performance-${section}`, platform: true, route: `platform/performance${section === 'overview' ? '' : `?section=${section}`}`, nav: 'Performance', check: async (p) => [
      ...(await present(p, '.ui-admin figure svg', 'charts')),
      ...(await textHas(p, '[data-testid=perf-freshness]', /Latest sample/, 'freshness')),
      ...(section === 'overview' ? await coherent(p) : await present(p, '[data-testid=platform-trace]', 'trace drilldown')),
      ...(section === 'gateway' ? await gatewayOutcomes(p) : []),
      ...(await platformScoped(p)),
    ] })),
  { name: 'performance-stale-overview', platform: true, env: 'telemetry=stale', route: 'platform/performance?range=1h', nav: 'Performance', check: async (p) => [...(await present(p, '[data-testid=perf-stale]', 'stale notice')), ...(await coherent(p))] },
  { name: 'performance-percentiles-all', platform: true, route: 'platform/performance?section=verification', nav: 'Performance', check: async (p) => textHas(p, '[aria-labelledby=v-lat]', /wyrd-0 p95[\s\S]*wyrd-1 p95/, 'one p95 line per replica') },
  { name: 'performance-one-replica', platform: true, route: 'platform/performance?section=verification&replica=wyrd-1&range=24h', nav: 'Performance', check: async (p) => [
    ...(await textHas(p, '[aria-labelledby=v-lat]', /p50[\s\S]*p95/, 'p50 and p95 for one replica')),
    ...(await textLacks(p, '[aria-labelledby=v-lat]', /wyrd-0/, 'other replicas hidden')),
  ] },
  { name: 'performance-stale', platform: true, env: 'telemetry=stale', route: 'platform/performance?section=bifrost', nav: 'Performance', check: async (p) => present(p, '[data-testid=perf-stale]', 'stale notice') },
  { name: 'performance-unconfigured', platform: true, env: 'telemetry=unconfigured', route: 'platform/performance', nav: 'Performance', check: async (p) => [...(await present(p, '[data-testid=perf-unconfigured]', 'unconfigured state')), ...(await absent(p, '.ui-admin figure svg', 'charts without a backend'))] },
  { name: 'performance-denied', platform: true, env: 'telemetry=denied', route: 'platform/performance', nav: 'Performance', check: async (p) => [...(await present(p, '[data-testid=perf-denied]', 'denied state')), ...(await absent(p, '.ui-admin figure svg', 'charts when denied'))] },
  { name: 'platform-trace', platform: true, route: 'platform/traces?id=0e4d8a51c39b7f60', nav: null, check: async (p) => [...(await present(p, '[data-testid=reference]', 'trace reference')), ...(await platformScoped(p))] },
  { name: 'platform-reference', platform: true, route: 'platform/workspaces', nav: 'Workspaces', check: async (p) => present(p, '[data-testid=reference]', 'reference notice') },
  { name: 'observe-populated', observe: true, route: 'observe', check: async (p) => [
    ...(await observeTabs(p)),
    ...(await count(p, '.ui-admin figure.lc > svg', 3, 'Overview charts')),
    ...(await observeCoherent(p)),
    ...(await textHas(p, 'tr[data-service="ocr-extract"] [data-metric=requests]', /No traces/, 'a service without traces reads No traces')),
    ...(await textLacks(p, 'tr[data-service="ocr-extract"] [data-metric=requests]', /\d/, 'a service without traces counted as a number')),
    ...(await textHas(p, '[data-testid=observe-population]', /embed-backfill and ocr-extract send no traces/, 'population names the untraced services')),
    ...(await present(p, '[data-testid=observe-coverage] tr[data-signal=metrics]', 'signal coverage')),
    ...(await present(p, '[data-testid=failure-trace][href^="#/observe/traces?trace="]', 'failure trace links')),
    ...(await present(p, 'tr[data-service="support-desk"][data-env=production] a[href="#/service"]', 'support-desk opens the sample Service page')),
    ...(await textLacks(p, 'main', /\bSLO\b|healthy|breach|verdict|\bpass(ed)?\b/i, 'the Overview claims a verdict')),
    ...(await absent(p, '[data-testid=observe-partial]', 'partial notice')),
  ] },
  { name: 'observe-filtered', observe: true, route: 'observe?range=1h&environment=staging&service=claims-triage', check: async (p) => [
    ...(await count(p, 'tbody tr[data-service]', 1, 'one service row')),
    ...(await present(p, 'tr[data-service="claims-triage"][data-env=staging]', 'the filtered row')),
    ...(await textHas(p, 'nav.seg a[aria-current=true]', /^1h$/, 'current range')),
    ...(await present(p, '[data-testid=observe-tabs] a[href*="service=claims-triage"][href*="environment=staging"][href*="range=1h"]', 'tabs carry the filters')),
    ...(await observeCoherent(p)),
    ...(await p.evaluate(() => [document.querySelector('#ob-env').value, document.querySelector('#ob-service').value].join()) === 'staging,claims-triage' ? [] : ['the filter controls do not show the URL filters']),
  ] },
  { name: 'observe-no-match', observe: true, route: 'observe?environment=staging&service=fraud-scorer', check: async (p) => [
    ...(await present(p, '[data-testid=observe-no-match]', 'no-match state')),
    ...(await absent(p, '.ui-admin figure.lc', 'charts with no matching service')),
  ] },
  { name: 'observe-empty', observe: true, env: 'observe=empty', route: 'observe', check: async (p) => [
    ...(await present(p, '[data-testid=observe-empty] a[href="#/observe/setup"]', 'empty state with setup link')),
    ...(await absent(p, '[data-testid=observe-stats]', 'stats without telemetry')),
    ...(await absent(p, '.ui-admin figure.lc', 'charts without telemetry')),
  ] },
  { name: 'observe-partial', observe: true, env: 'observe=partial', route: 'observe', check: async (p) => [
    ...(await present(p, '[data-testid=observe-partial]', 'partial notice')),
    ...(await textHas(p, '[data-testid=stat-requests]', /through \d\d:\d\d UTC/, 'requests say how far they reach')),
    ...(await textHas(p, '[data-testid=observe-coverage] tr[data-signal=traces]', /Delayed/, 'delayed traces in coverage')),
    ...(await present(p, 'tr[data-service="retrieval-api"][data-env=staging] .pill.warn', 'stopped service marked')),
    ...(await count(p, '.ui-admin figure.lc > svg', 3, 'Overview charts')),
    ...(await observeCoherent(p)),
  ] },
  { name: 'observe-error', observe: true, env: 'observe=error', route: 'observe', check: async (p) => [
    ...(await present(p, '[data-testid=observe-error] code', 'error problem with a stable code')),
    ...(await absent(p, '[data-testid=observe-stats]', 'stats on error')),
    ...(await absent(p, '[aria-label=Services]', 'service table on error')),
  ] },
  { name: 'observe-denied', observe: true, env: 'observe=denied', route: 'observe', check: async (p) => [
    ...(await present(p, '[data-testid=observe-denied]', 'unauthorized problem')),
    ...(await absent(p, '[data-testid=observe-toolbar]', 'filters when unauthorized')),
    ...(await textLacks(p, 'main', /claims-triage|support-desk|retrieval-api/, 'unauthorized page shows service names')),
  ] },
  { name: 'observe-reference', observe: true, route: 'observe/traces?environment=production&service=claims-triage', check: async (p) => [
    ...(await textHas(p, '[data-testid=reference]', /service_name = claims-triage/, 'the traces reference names its filter')),
    ...(await present(p, 'main a.app-control[href*="service=claims-triage"]', 'back to the filtered Overview')),
  ] },
  { name: 'observe-service-card', observe: true, route: 'cards/service?name=claims-triage&version=v1.8.4&environment=production', rail: null, check: async (p) => [
    ...(await textHas(p, 'main h1', /claims-triage v1\.8\.4/, 'Service Card name and version')),
    ...(await present(p, '[data-testid=reference]', 'reference notice')),
  ] },
];

// ---- assertion helpers: each returns a list of problems -----------------------------------------------------
async function present(p, sel, what) { return (await p.locator(sel).count()) ? [] : [`missing ${what} (${sel})`]; }
async function absent(p, sel, what) { return (await p.locator(sel).count()) ? [`unexpected ${what} (${sel})`] : []; }
async function count(p, sel, n, what) { const c = await p.locator(sel).count(); return c === n ? [] : [`${what}: expected ${n}, found ${c}`]; }
async function text(p, sel) { return (await p.locator(sel).allInnerTexts()).join('\n'); }
async function textHas(p, sel, re, what) { return re.test(await text(p, sel)) ? [] : [`missing ${what}: ${re} in ${sel}`]; }
async function textLacks(p, sel, re, what) { const m = (await text(p, sel)).match(re); return m ? [`${what}: found "${m[0]}"`] : []; }
async function unknownNotZero(p, sel) {
  const t = await text(p, sel);
  return /Unknown/.test(t) && !/0\.00|\$0\b/.test(t) ? [] : [`price/cost must read Unknown, not zero: "${t.trim()}" (${sel})`];
}
async function tab(p, label) {
  const current = await p.locator('nav.tabs a[aria-current=page]').allInnerTexts();
  return current.length === 1 && current[0].trim() === label ? [] : [`tab: expected ${label}, found ${current.join(',')}`];
}
/** A navigation link's own label: its text without the count badge (which is hidden on a phone). */
async function labels(p, sel) {
  return p.evaluate((s) => [...document.querySelectorAll(s)].map((a) => {
    const copy = a.cloneNode(true);
    copy.querySelectorAll('.count').forEach((badge) => badge.remove());
    return copy.textContent.replace(/\s+/g, ' ').trim();
  }), sel);
}
/** The total ingress a Usage page reports, in decimal GB. */
async function usageGB(p) { return Number((await text(p, '[data-testid=usage-total]')).replace(/[^0-9.]/g, '')); }
/** Under a hard cap no period accepts more than the allowance; under overage September exceeds it. */
async function capInvariant(p, policy) {
  const out = [];
  for (const period of ['2026-11', '2026-10', '2026-09']) {
    await p.evaluate((q) => { location.hash = `#/settings/usage?period=${q}`; }, period);
    await p.waitForTimeout(50);
    const gb = await usageGB(p);
    const reached = await p.locator('[data-testid=cap-reached]').count();
    if (policy === 'hard-cap' && gb > 500) out.push(`hard cap: ${period} accepted ${gb} GB over the 500 GB allowance`);
    if (policy === 'overage' && reached) out.push(`overage: ${period} claims the allowance was reached`);
    if (period === '2026-09' && policy === 'overage' && !(gb > 500)) out.push(`overage: September (${gb} GB) no longer exceeds the allowance`);
    if (period === '2026-09' && policy === 'hard-cap' && !reached) out.push('hard cap: September does not say when the allowance was reached');
  }
  return out;
}
/** The Replicas table at the latest sample agrees with the overview charts' latest values and fleet sums. */
async function coherent(p) {
  return p.evaluate(() => {
    const out = [];
    const near = (a, b) => Number.isFinite(a) && Number.isFinite(b) && Math.abs(a - b) <= 1e-9 * Math.max(1, Math.abs(b));
    const legend = (chart, series) => Number(document.querySelector(`[aria-labelledby=${chart}] li[data-series="${series}"]`)?.dataset.latest);
    const fleet = (chart) => [...document.querySelectorAll(`[aria-labelledby=${chart}] li[data-series]`)].reduce((a, li) => a + Number(li.dataset.latest), 0);
    let bifrost = 0;
    let gateway = 0;
    for (const tr of document.querySelectorAll('[aria-label=Replicas] tbody tr')) {
      const rep = tr.querySelector('td').textContent.trim();
      const v = (m) => Number(tr.querySelector(`[data-metric=${m}]`).dataset.value);
      if (!near(v('memory'), legend('o-mem', rep))) out.push(`${rep} memory ${v('memory')} ≠ chart ${legend('o-mem', rep)}`);
      if (!near(v('active'), legend('o-ver', `${rep} active`))) out.push(`${rep} active runs ${v('active')} ≠ chart ${legend('o-ver', `${rep} active`)}`);
      if (!Number.isInteger(v('active'))) out.push(`${rep} active runs is not a whole number`);
      bifrost += v('bifrost');
      gateway += v('gateway');
    }
    if (!near(bifrost, fleet('o-bif'))) out.push(`replica Bifrost rates sum to ${bifrost}, chart says ${fleet('o-bif')}`);
    if (!near(gateway, fleet('o-gw'))) out.push(`replica Gateway rates sum to ${gateway}, chart says ${fleet('o-gw')}`);
    if (!Number.isInteger(legend('o-ver', 'Queued'))) out.push('queued runs is not a whole number');
    return out;
  });
}
/** Observe's tabs are Overview and the three signals, in the product's order; the retired GenAI tab never returns. */
async function observeTabs(p) {
  const tabs = (await p.locator('[data-testid=observe-tabs] a').allInnerTexts()).map((t) => t.trim()).join();
  const current = (await p.locator('[data-testid=observe-tabs] a[aria-current=page]').allInnerTexts()).join();
  return [...(tabs === 'Overview,Logs,Metrics,Traces' ? [] : [`Observe tabs: ${tabs}`]), ...(current === 'Overview' ? [] : [`Observe current tab: ${current}`])];
}
/** The Requests stat is the sum of the service rows, and the services stat counts the distinct services listed. */
async function observeCoherent(p) {
  return p.evaluate(() => {
    const rows = [...document.querySelectorAll('tbody tr[data-service]')];
    const sum = rows.reduce((a, tr) => a + Number(tr.querySelector('[data-metric=requests]').dataset.value || 0), 0);
    const stat = Number(document.querySelector('[data-testid=stat-requests]').dataset.value);
    const services = Number(document.querySelector('[data-testid=stat-services] .v').textContent);
    const out = [];
    if (sum !== stat) out.push(`service rows sum to ${sum} requests, the stat says ${stat}`);
    if (services !== new Set(rows.map((tr) => tr.dataset.service)).size) out.push(`services stat ${services} ≠ distinct rows`);
    return out;
  });
}
async function navLacks(p, label) {
  return (await labels(p, 'nav.sections a')).includes(label) ? [`Settings lists ${label}`] : [];
}
async function platformScoped(p) {
  const body = await p.locator('body').innerText();
  const out = [];
  if (/alice|ui-live/.test(body)) out.push('platform page shows the tenant identity');
  if (await p.locator('main a[href*="elsewhere/"], main a[href*="settings/"]').count()) out.push('platform page links into a tenant page');
  return out;
}
/** Gateway calls chart the real `wyrd_gateway_requests_total` outcomes, and nothing else. */
async function gatewayOutcomes(p) {
  const series = await p.evaluate(() => [...document.querySelectorAll('[aria-labelledby=g-req] li[data-series]')].map((li) => li.dataset.series));
  const out = series.join(',') === 'succeeded,failed,cancelled,timed_out' ? [] : [`Gateway outcomes: ${series}`];
  return [...out, ...(await textHas(p, '[aria-labelledby=g-req] .cardfoot', /wyrd_gateway_requests_total/, 'Gateway request metric')), ...(await textHas(p, '[aria-labelledby=g-lat] .cardfoot', /wyrd_gateway_request_duration_seconds/, 'Gateway duration metric'))];
}
async function csv(p) {
  const href = await p.locator('[data-testid=usage-csv]').getAttribute('href');
  return href?.startsWith('data:text/csv') && decodeURIComponent(href).includes('date_utc,source,accepted_bytes') ? [] : ['CSV export is not a local sample file'];
}

/** Identity, navigation, width and light-mode lime text for any admin page. */
async function common(p, c, mode) {
  const out = [];
  const identity = await text(p, '[data-testid=identity]');
  const theme = await p.locator('[data-testid=identity] [data-testid=theme]').getAttribute('aria-label').catch(() => null);
  if (theme !== `Switch to ${mode === 'dark' ? 'light' : 'dark'} mode`) out.push(`name block theme control: ${theme}`);
  if (c.platform) {
    if (!(await p.locator('[data-plane=platform]').count()) || !/Platform admin/.test(identity)) out.push('platform identity missing');
    if (!/Morgan Lee/.test(identity)) out.push('platform operator name missing');
    if ((await labels(p, 'aside a.brand'))[0] !== 'Wyrd platform') out.push(`platform brand: ${await labels(p, 'aside a.brand')}`);
    const nav = await labels(p, 'aside nav a.item');
    for (const label of PLATFORM_NAV) if (!nav.includes(label)) out.push(`platform nav lacks ${label}`);
    if ((await p.locator('aside .foot a.item').count()) || (await p.locator('nav.sections').count())) out.push('platform console shows tenant Settings');
    if (c.nav) { const cur = await labels(p, 'aside nav a.item[aria-current=page]'); if (cur.length !== 1 || cur[0] !== c.nav) out.push(`platform nav current: ${cur}`); }
  } else if (c.observe) {
    if (!(await p.locator('[data-plane=tenant]').count()) || !/alice/.test(identity) || !/ui-live/.test(identity)) out.push('tenant identity missing');
    const cur = await labels(p, 'aside nav a.item[aria-current=page]');
    const want = c.rail === undefined ? 'Observe' : c.rail;
    if (want ? cur.length !== 1 || cur[0] !== want : cur.length) out.push(`rail current: ${cur}`);
    if (/GenAI/i.test(await p.locator('body').innerText())) out.push('the retired GenAI tab appears');
  } else {
    if (!(await p.locator('[data-plane=tenant]').count()) || !/alice/.test(identity) || !/ui-live/.test(identity)) out.push('tenant identity missing');
    if ((await labels(p, 'aside .foot a.item[aria-current=page]'))[0] !== 'Settings') out.push('the rail does not mark Settings current');
    const nav = await labels(p, 'nav.sections a');
    for (const label of TENANT_NAV) if (!nav.includes(label)) out.push(`Settings lacks ${label}`);
    if (/deploy=saas/.test(c.env ?? '') !== nav.includes('Billing')) out.push('Billing must be listed for SaaS only');
    if (c.nav) { const cur = await labels(p, 'nav.sections a[aria-current=page]'); if (cur.length !== 1 || cur[0] !== c.nav) out.push(`Settings current: ${cur}`); }
  }
  const [scroll, inner] = await p.evaluate(() => [document.documentElement.scrollWidth, window.innerWidth]);
  if (scroll > inner + 1) out.push(`page is ${scroll}px wide in a ${inner}px window`);
  if (mode === 'light') {
    const lime = await p.evaluate(() => {
      const probe = document.createElement('span');
      probe.style.color = 'var(--observe)';
      document.body.append(probe);
      const observe = getComputedStyle(probe).color;
      probe.remove();
      return [...document.querySelectorAll('.ui-admin *')].filter((el) => [...el.childNodes].some((n) => n.nodeType === 3 && n.textContent.trim()) && getComputedStyle(el).color === observe).map((el) => el.textContent.trim().slice(0, 40));
    });
    if (lime.length) out.push(`lime text on a light field: ${lime.join(' | ')}`);
  }
  return out;
}

/** Journeys that edit local state; they run once per mode and width, within one loaded page. */
async function journeys(p, url) {
  const out = [];
  // The shared Shell: the name block switches the mode; the rail collapses to icons (desktop only).
  await p.goto(url('platform/performance'));
  await p.waitForSelector('[data-testid=theme]');
  const before = await p.evaluate(() => document.documentElement.dataset.mode);
  await p.getByTestId('theme').click();
  if ((await p.evaluate(() => document.documentElement.dataset.mode)) === before) out.push('the name block theme control did not switch the mode');
  await p.getByTestId('theme').click();
  const collapse = p.locator('aside button.collapse');
  if (await collapse.isVisible()) {
    await collapse.click();
    if (!(await p.locator('.shell.collapsed').count()) || (await p.locator('aside nav .label').first().isVisible())) out.push('the rail did not collapse to icons');
    if ((await collapse.getAttribute('aria-label')) !== 'Expand navigation') out.push('the collapsed rail offers no Expand');
    await collapse.click();
  }

  await p.goto(url('settings/gateway?tab=controls'));
  await p.waitForSelector('[data-testid=limits]');
  const rpm = p.getByLabel('Requests per minute').first();
  await rpm.fill('0');
  await p.getByTestId('save-limits').click();
  if (!/Not saved/.test(await p.getByTestId('status-limits').innerText())) out.push('an invalid limit was not refused');
  if (!(await p.locator('[data-testid=limits] .field-error').count())) out.push('a refused limit shows no field message');
  await rpm.fill('250');
  if (await p.locator('[data-testid=limits] .field-error').count()) out.push('the limit message did not clear when fixed');
  await p.getByTestId('save-limits').click();
  if (!/Saved in this preview/.test(await p.getByTestId('status-limits').innerText())) out.push('a valid limit did not save locally');
  await p.locator('nav.tabs a', { hasText: 'Deployments' }).click();
  await p.waitForSelector('[aria-label=Deployments]');
  await p.locator('nav.tabs a', { hasText: 'Controls' }).click();
  await p.waitForSelector('[data-testid=limits]');
  if ((await p.getByLabel('Requests per minute').first().inputValue()) !== '250') out.push('a saved limit was lost on switching tabs');

  await p.locator('nav.tabs a', { hasText: 'Pricing' }).click();
  await p.locator(`tr[data-model="${FT}"] a`, { hasText: 'Details' }).click();
  await p.getByTestId('override-start').click();
  await p.locator('#o-input').fill('1.2');
  await p.locator('#o-output').fill('4.8');
  await p.locator('#o-currency').selectOption('EUR');
  await p.getByRole('button', { name: 'Save in preview' }).click();
  if (!/one currency/.test(await text(p, '[data-testid=override-form]'))) out.push('a second pricing currency was not refused');
  await p.locator('#o-currency').selectOption('USD');
  await p.getByRole('button', { name: 'Save in preview' }).click();
  if (!/\$1\.20/.test(await text(p, `tr[data-model="${FT}"] [data-testid=price-input]`))) out.push('a negotiated price did not apply');
  if (!/preview override/.test(await text(p, '[data-testid=price-detail]'))) out.push('the new price version is not listed');

  await p.goto(url('settings/secrets'));
  await p.locator('tr[data-secret="anthropic-main"] a', { hasText: 'Replace' }).click();
  await p.locator('#replace-value').fill('sk-not-real');
  await p.getByRole('button', { name: 'Replace', exact: true }).last().click();
  if (!/Nothing was sent|no value was sent/i.test(await text(p, '[data-testid=secrets-done]'))) out.push('Secrets replace did not report a local-only result');
  return out;
}

/** The Observe Overview: range and filters update every figure and survive Back; rows and signals open their destinations. */
async function observeJourney(p, url) {
  const out = [];
  const requests = () => p.getByTestId('stat-requests').getAttribute('data-value');
  await p.goto(url('home'));
  await p.locator('aside a.nav', { hasText: 'Observe' }).click();
  await p.waitForSelector('[data-testid=observe-stats]');
  const day = await requests();
  await p.locator('nav.seg a', { hasText: /^1h$/ }).click();
  await p.waitForSelector('nav.seg a[aria-current=true]:text-is("1h")');
  if ((await requests()) === day) out.push('the 1h range did not change the Requests total');
  await p.selectOption('#ob-env', 'staging');
  await p.waitForSelector('[data-testid=observe-tabs] a[href*="environment=staging"]');
  if (await p.locator('tbody tr[data-service]:not([data-env=staging])').count()) out.push('the environment filter left other environments');
  await p.selectOption('#ob-service', 'support-desk');
  await p.waitForFunction(() => document.querySelectorAll('tbody tr[data-service]').length === 1);
  await p.locator('tr[data-service="support-desk"] [data-testid=open-traces]').click();
  await p.waitForSelector('[data-testid=reference]');
  const note = await text(p, '[data-testid=reference]');
  if (!/range = 1h/.test(note) || !/deployment_environment = staging/.test(note) || !/service_name = support-desk/.test(note)) out.push(`Traces reference lost the filters: ${note}`);
  await p.goBack();
  await p.waitForSelector('[data-testid=observe-stats]');
  if ((await p.inputValue('#ob-env')) !== 'staging' || (await p.inputValue('#ob-service')) !== 'support-desk') out.push('Back did not restore the Overview filters');
  await p.getByRole('link', { name: 'Clear filters' }).first().click();
  await p.waitForFunction(() => document.querySelectorAll('tbody tr[data-service]').length > 1);
  await p.locator('tr[data-service="support-desk"][data-env=production] [data-testid=service-link]').click();
  await p.waitForFunction(() => location.hash === '#/service' && /support-desk/.test(document.querySelector('main.view h1')?.textContent ?? ''), null, { timeout: 5000 })
    .catch(() => out.push('support-desk did not open its Service page'));
  await p.goto(url('observe'));
  await p.waitForSelector('[data-env=observe]');
  await p.selectOption('[data-env=observe]', 'error');
  if (!(await p.getByTestId('observe-error').count())) out.push('the preview state control did not select the error state');
  await p.selectOption('[data-env=observe]', 'populated');
  if (!(await p.getByTestId('observe-stats').count())) out.push('the preview state control did not return to populated');
  return out;
}

/** Service and Service charts fit the window; chart cards stay readable; the editor's code and Save are in bounds and keyboard-reachable. */
async function serviceLayout(p) {
  const out = [];
  for (const route of ['service', 'service/charts']) {
    await p.evaluate((r) => { location.hash = `#/${r}`; }, route);
    await p.waitForSelector(`main.view a.tab[aria-current=page][href="#/${route}"]`);
    const m = await p.evaluate(() => ({
      scroll: document.documentElement.scrollWidth,
      inner: innerWidth,
      narrowest: Math.min(...[...document.querySelectorAll('main .panel.cp:has(svg)')].map((e) => e.getBoundingClientRect().width)),
      editor: document.querySelector('main aside[aria-label="Edit chart"]')?.getBoundingClientRect().toJSON(),
    }));
    if (m.scroll > m.inner + 1) out.push(`${route} is ${m.scroll}px wide in a ${m.inner}px window`);
    if (route === 'service') continue;
    if (m.narrowest < Math.min(280, m.inner - 48)) out.push(`a chart card is ${Math.round(m.narrowest)}px wide`);
    if (!m.editor || m.editor.left < 0 || m.editor.right > m.inner + 1) out.push(`the chart editor is outside the window: ${JSON.stringify(m.editor)}`);
    for (const target of [p.getByLabel('Chart definition'), p.getByRole('button', { name: /Save chart/ })]) {
      await target.focus();
      if (!(await target.evaluate((e) => e === document.activeElement))) out.push(`${await target.innerText().then((t) => t.slice(0, 20))} is not keyboard-focusable`);
      const box = await target.boundingBox();
      if (!box || box.x < 0 || box.x + box.width > m.inner + 1) out.push('editor control outside the window');
    }
  }
  return out;
}

/**
 * Home, Service and Query fit the window. Service component badges stay inside their nodes. Home keeps its action
 * rows readable and, on a phone, ahead of the summaries. Query gives SQL and results the full width below 900px,
 * with the schema browser behind a keyboard-operable disclosure, and keeps the schema beside the work above it.
 */
async function responsiveLayout(p) {
  const out = [];
  const go = async (route) => {
    await p.evaluate((r) => { location.hash = `#/${r}`; }, route);
    await p.waitForFunction((r) => location.hash === `#/${r}` && document.querySelector('main.view > *'), route);
    await p.evaluate(() => document.fonts.ready);
  };
  const fits = async (route) => {
    const [scroll, inner] = await p.evaluate(() => [document.documentElement.scrollWidth, innerWidth]);
    if (scroll > inner + 1) out.push(`${route} is ${scroll}px wide in a ${inner}px window`);
  };
  const inner = await p.evaluate(() => innerWidth);

  await go('service');
  await fits('service');
  const bleeding = await p.evaluate(() => [...document.querySelectorAll('main .node')].flatMap((n) => {
    const box = n.getBoundingClientRect();
    return [...n.querySelectorAll('.kind, .ok, .bad')].filter((b) => { const r = b.getBoundingClientRect(); return r.left < box.left - 0.5 || r.right > box.right + 0.5; }).map((b) => b.textContent.trim());
  }));
  if (bleeding.length) out.push(`Service component badges outside their node: ${bleeding.join(', ')}`);

  await go('home');
  await fits('home');
  const home = await p.evaluate(() => {
    const action = document.querySelector('main .panel');
    // Each action row is a dot, the readable text, and the age; measure the text column.
    const rows = [...action.querySelectorAll(':scope > a')].map((a) => a.children[1].getBoundingClientRect().width);
    return { rows, actionBottom: action.getBoundingClientRect().bottom, asideTop: document.querySelector('main aside').getBoundingClientRect().top };
  });
  if (home.rows.length !== 3 || Math.min(...home.rows) < Math.min(240, inner - 150)) out.push(`Home action rows are too narrow to read: ${home.rows.map(Math.round)}`);
  if (inner <= 900 && home.asideTop < home.actionBottom) out.push('Home summaries sit beside the action list on a narrow screen');

  for (const route of ['query', 'query?view=chart', 'query?view=details']) {
    await go(route);
    await fits(route);
  }
  await go('query');
  const toggle = p.getByRole('button', { name: /Schema and examples/ });
  const q = () => p.evaluate(() => ({
    work: document.querySelector('main section.work').getBoundingClientRect().width,
    schema: document.querySelector('#query-schema').getBoundingClientRect().width,
    rows: document.querySelector('[aria-label="Result rows"]').getBoundingClientRect().right,
    editor: document.querySelector('[aria-label="SQL editor"]').getBoundingClientRect().right,
  }));
  const shown = () => p.locator('#query-schema').isVisible();
  if (inner > 900) {
    if (await toggle.isVisible()) out.push('the schema disclosure shows on a desktop');
    if (!(await shown())) out.push('the schema browser is hidden on a desktop');
  } else {
    const closed = await q();
    if (await shown()) out.push('the schema browser opens expanded on a narrow screen');
    if ((await toggle.getAttribute('aria-expanded')) !== 'false') out.push('the schema disclosure does not report closed');
    if (closed.work < inner - 1) out.push(`the Query workspace is ${Math.round(closed.work)}px of a ${inner}px window`);
    if (closed.rows > inner + 1 || closed.editor > inner + 1) out.push('SQL or results extend past the window instead of scrolling in place');
    await toggle.focus();
    await p.keyboard.press('Enter');
    if ((await toggle.getAttribute('aria-expanded')) !== 'true' || !(await shown())) out.push('the schema disclosure did not open from the keyboard');
    await p.getByPlaceholder('Filter tables and columns').fill('trace_id');
    if (!(await p.locator('#query-schema .cn', { hasText: 'trace_id' }).isVisible())) out.push('the opened schema browser does not filter');
    if (!(await p.locator('nav[aria-label="Example queries"] a').first().isVisible())) out.push('the opened schema browser hides the examples');
    await fits('query with the schema open');
    await toggle.focus();
    await p.keyboard.press('Space');
    if ((await toggle.getAttribute('aria-expanded')) !== 'false' || (await shown())) out.push('the schema disclosure did not close from the keyboard');
  }
  return out;
}

const problems = [];
const browser = await chromium.launch();
let checked = 0;
for (const mode of ['dark', 'light']) {
  for (const width of [1440, 390]) {
    const page = await browser.newPage({ viewport: { width, height: 900 } });
    const tag = `${mode} ${width}px`;
    page.on('pageerror', (e) => problems.push(`${tag} ${page.url()}: ${e.message}`));
    page.on('console', (m) => m.type() === 'error' && problems.push(`${tag} ${page.url()}: ${m.text()}`));
    page.on('request', (r) => { if (!r.url().startsWith(origin) && !r.url().startsWith('data:')) problems.push(`escaped request ${r.url()}`); });
    const url = (route, env = '') => {
      const search = [mode === 'light' ? 'mode=light' : '', env].filter(Boolean).join('&');
      return `${origin}index.html${search ? `?${search}` : ''}#/${route}`;
    };
    const shot = async (name) => { if (shots) await page.screenshot({ path: join(shots, `${name.replace(/[^a-z0-9-]+/gi, '-')}-${mode}-${width}.png`), fullPage: true }); };

    if (width === 1440) {
      for (const route of PAGES) {
        await page.goto(url(route));
        await page.waitForSelector('main.view');
        await page.evaluate(() => document.fonts.ready);
        await shot(route);
      }
    }
    for (const c of ADMIN) {
      // A fresh document per case, so each preview environment starts from its own query string.
      await page.goto('about:blank');
      await page.goto(url(c.route, c.env));
      await page.waitForSelector('main.view .ui-admin');
      await page.evaluate(() => document.fonts.ready);
      await page.waitForTimeout(50);
      for (const problem of [...(await common(page, c, mode)), ...(await c.check(page))]) problems.push(`${tag} ${c.name}: ${problem}`);
      await shot(c.name);
      checked++;
    }
    await page.goto('about:blank');
    for (const problem of await journeys(page, url)) problems.push(`${tag} journey: ${problem}`);
    for (const problem of await observeJourney(page, url)) problems.push(`${tag} observe journey: ${problem}`);
    await page.close();
  }
}
for (const mode of ['dark', 'light']) {
  for (const width of [1440, 1000, 768, 390, 320]) {
    const page = await browser.newPage({ viewport: { width, height: 900 } });
    page.on('pageerror', (e) => problems.push(`${mode} ${width}px service layout: ${e.message}`));
    await page.goto(`${origin}index.html${mode === 'light' ? '?mode=light' : ''}#/service`);
    await page.waitForSelector('main.view');
    await page.evaluate(() => document.fonts.ready);
    // 320px is a robustness pass for Home, Service and Query only.
    if (width !== 320) {
      for (const problem of await serviceLayout(page)) problems.push(`${mode} ${width}px service layout: ${problem}`);
      if (shots) await page.screenshot({ path: join(shots, `service-charts-editor-${mode}-${width}.png`), fullPage: true });
    }
    for (const problem of await responsiveLayout(page)) problems.push(`${mode} ${width}px responsive layout: ${problem}`);
    if (shots) {
      for (const route of ['home', 'service', 'query']) {
        await page.evaluate((r) => { location.hash = `#/${r}`; }, route);
        await page.waitForFunction((r) => location.hash === `#/${r}`, route);
        await page.screenshot({ path: join(shots, `responsive-${route}-${mode}-${width}.png`), fullPage: true });
      }
      if (width <= 900) {
        await page.getByRole('button', { name: /Schema and examples/ }).click();
        await page.screenshot({ path: join(shots, `responsive-query-schema-open-${mode}-${width}.png`), fullPage: true });
      }
    }
    await page.close();
  }
}
await browser.close();
server.close();
if (shots) console.log('screenshots', shots);
if (problems.length) { console.error(problems.join('\n')); process.exit(1); }
console.log(`ok: ${PAGES.length} canvas pages × 2 modes; ${checked} admin and Observe page checks (${ADMIN.length} cases × 2 modes × 2 widths); journeys × 4; Observe journey × 4; Service layout × 4 widths × 2 modes; Home, Service and Query responsive layout × 5 widths × 2 modes`);
