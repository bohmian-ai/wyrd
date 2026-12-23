// Serves only the design mock and checks its real browser journeys.
import assert from 'node:assert/strict';
import { createServer } from 'node:http';
import { createReadStream } from 'node:fs';
import { stat, mkdtemp } from 'node:fs/promises';
import { dirname, join, resolve, extname } from 'node:path';
import { fileURLToPath } from 'node:url';
import { tmpdir } from 'node:os';
import { mval, RUNS } from './src/data.js';

const here = dirname(fileURLToPath(import.meta.url));
const repo = resolve(here, '../../../../..');
const prefix = '/changes/active/verification-agent-evidence-context/design/mock/';
const { chromium } = await import(join(repo, 'crates/wyrd/wyrd-server/wyrd-ui/node_modules/playwright/index.mjs'));
const shots = await mkdtemp(join(tmpdir(), 'wyrd-experiment-mock-'));
const mime = { '.html':'text/html', '.js':'text/javascript', '.css':'text/css', '.svg':'image/svg+xml', '.png':'image/png', '.jpg':'image/jpeg', '.gif':'image/gif', '.tiff':'image/tiff', '.pdf':'application/pdf', '.json':'application/json', '.csv':'text/csv', '.txt':'text/plain', '.woff2':'font/woff2' };
const server = createServer(async (req,res) => {
  try {
    const path = decodeURIComponent(new URL(req.url, 'http://localhost').pathname);
    if (!path.startsWith(prefix)) { res.writeHead(404).end(); return; }
    let file = resolve(repo, '.' + path);
    if (!file.startsWith(here + '/')) { res.writeHead(403).end(); return; }
    if ((await stat(file)).isDirectory()) file=join(file,'index.html');
    const info=await stat(file);
    res.writeHead(200, { 'Content-Type':mime[extname(file)] ?? 'application/octet-stream', 'Content-Length':info.size });
    createReadStream(file).pipe(res);
  } catch { res.writeHead(404).end(); }
});
await new Promise(r=>server.listen(0,'127.0.0.1',r));
const base=`http://127.0.0.1:${server.address().port}${prefix}dist/`;
const browser=await chromium.launch({headless:true});
const page=await browser.newPage({viewport:{width:1440,height:1000},deviceScaleFactor:1});
const failures=[];
const requested=[];
page.on('pageerror',e=>failures.push(e.message));
page.on('console',m=>{if(m.type()==='error'||m.type()==='assert')failures.push(m.text());});
page.on('dialog',async d=>{failures.push('Unexpected script dialog: '+d.message());await d.dismiss();});
page.on('response',r=>{if(r.status()>=400)failures.push(`${r.status()} ${r.url()}`);});
page.on('request',r=>{
  const url=new URL(r.url());
  if(url.protocol.startsWith('http')) {
    requested.push({path:url.pathname,method:r.method()});
    if(url.origin!==new URL(base).origin || !url.pathname.startsWith(prefix))failures.push('Out-of-mock request '+url.href);
  }
});
const open=async hash=>{
  await page.goto(base+hash,{waitUntil:'networkidle'});
  await page.getByTestId('run-pick').waitFor();
  const toggle=page.getByTestId('live-toggle');
  if((await toggle.getAttribute('aria-pressed'))!=='true')await toggle.click();
};
const shot=async name=>page.screenshot({path:join(shots,name+'.png'),fullPage:true});
try {
  await open('#/overview');
  assert.match(await page.locator('body').innerText(),/churn-training/);
  assert.equal(await page.locator('[data-testid="runs"] tbody tr').count(),6);
  const runRows = page.getByTestId('runs').locator('tbody tr');
  const initialRun = await page.getByTestId('run-pick').inputValue();
  const secondId = await runRows.nth(1).getAttribute('data-run');
  await runRows.nth(1).locator('td').nth(4).click();
  await page.waitForFunction(id => document.querySelector('[data-testid="run-pick"]').value === id, secondId);
  assert((await page.getByTestId('selected-run').innerText()).includes(secondId));
  await runRows.first().focus();
  await runRows.first().press('Enter');
  await page.waitForFunction(id => document.querySelector('[data-testid="run-pick"]').value === id, initialRun);
  assert.equal(await page.getByTestId('run-pick').inputValue(), initialRun);
  await runRows.nth(1).focus();
  await runRows.nth(1).press('Space');
  await page.waitForFunction(id => document.querySelector('[data-testid="run-pick"]').value === id, secondId);
  assert.equal(await page.getByTestId('run-pick').inputValue(), secondId);
  await runRows.first().locator('td').nth(2).click();
  await page.waitForFunction(id => document.querySelector('[data-testid="run-pick"]').value === id, initialRun);
  await page.getByRole('checkbox').first().check();
  assert.equal(await page.getByTestId('run-pick').inputValue(), initialRun);
  await page.waitForFunction(()=>document.querySelector('[data-testid="cmp-hint"]')?.textContent.includes('Comparing 2'));
  assert.match(await page.getByTestId('cmp-hint').innerText(),/Comparing 2/);
  await shot('overview-desktop');
  const previousProgress=await page.getByTestId('facts').innerText();
  await page.getByTestId('live-toggle').click();
  await page.waitForFunction(previous=>document.querySelector('[data-testid="facts"]').innerText!==previous,previousProgress,{timeout:5000});
  await page.getByTestId('live-toggle').click();

  for(const view of ['metrics','parameters','artifacts','plots','hardware','lineage']) {
    await page.locator(`[data-tab="${view}"]`).click();
    await page.waitForFunction(v=>document.querySelector(`[data-tab="${v}"]`)?.getAttribute('aria-current')==='page',view);
    assert.equal(await page.locator(`[data-tab="${view}"]`).getAttribute('aria-current'),'page');
  }
  await open('#/metrics');
  await shot('metrics-desktop');
  const metricPlot=page.getByTestId('metric-chart').getByTestId('chart-plot');
  await metricPlot.focus();
  await metricPlot.press('Home');
  await page.getByTestId('chart-tooltip').waitFor();
  assert.match(await page.getByTestId('chart-tooltip').innerText(), /Step\s*:?\s*1\b/i);
  assert.match(await page.getByTestId('chart-tooltip').innerText(), /depth-8/);
  assert((await page.getByTestId('chart-tooltip').innerText()).includes(mval(RUNS[0],'val_auc',1).toFixed(4)));
  await metricPlot.press('ArrowRight');
  await page.waitForFunction(()=>/Step\s*:?\s*2\b/i.test(document.querySelector('[data-testid="chart-tooltip"]')?.textContent??''));
  const metricBounds=await metricPlot.boundingBox();
  await metricPlot.hover({position:{x:metricBounds.width*.45,y:metricBounds.height*.5}});
  await page.getByTestId('chart-tooltip').waitFor();
  await shot('metrics-tooltip');
  await page.getByTestId('scope').click();
  await open('#/parameters');
  await shot('parameters-desktop');
  await open('#/plots');
  await shot('plots-desktop');
  await open('#/hardware');
  await shot('hardware-desktop');
  const hardwarePlots=page.getByTestId('hw-charts').getByTestId('chart-plot');
  assert.equal(await hardwarePlots.count(),4);
  for(let i=0;i<4;i++) {
    const plot=hardwarePlots.nth(i);
    const box=await plot.boundingBox();
    await plot.hover({position:{x:box.width*.55,y:box.height*.5}});
    await page.getByTestId('chart-tooltip').waitFor();
    assert.match(await page.getByTestId('chart-tooltip').innerText(),i===0?/%|percent/i:i===1?/GiB/:/MiB/);
  }
  await shot('hardware-tooltip');
  await page.getByTestId('scope').click();

  await open('#/artifacts?path=config/config.json');
  await page.locator('[data-testid="preview"] [data-token="key"]').first().waitFor();
  const code=page.locator('[data-testid="preview"] pre.code');
  assert.equal(JSON.parse(await code.innerText()).source_commit,'8f3a9d2');
  assert(await page.locator('[data-testid="preview"] [data-token="string"]').count()>0);
  const keyColor=await page.locator('[data-testid="preview"] [data-token="key"]').first().evaluate(e=>getComputedStyle(e).color);
  const stringColor=await page.locator('[data-testid="preview"] [data-token="string"]').first().evaluate(e=>getComputedStyle(e).color);
  assert.notEqual(keyColor,stringColor,'JSON syntax roles use distinct Wyrd colors');
  await shot('artifacts-json');
  await page.getByTestId('theme').click();
  await shot('artifacts-json-light');
  await page.getByTestId('theme').click();

  for(const [name,path] of [
    ['artifacts-jpeg','plots/roc-curve.jpg'],
    ['artifacts-csv','tables/predictions.csv'],
    ['artifacts-pdf','reports/evaluation-report.pdf'],
    ['artifacts-tiff','images/microscopy.tiff'],
  ]) {
    await open('#/artifacts?path='+encodeURI(path));
    await page.waitForFunction(()=>[...document.images].filter(i=>!i.classList.contains('mark')).every(i=>i.complete));
    assert.equal(await page.locator('img').evaluateAll(imgs=>imgs.filter(i=>i.complete&&i.naturalWidth===0).length),0);
    await shot(name);
  }
  await open('#/artifacts');
  await page.locator('[data-path="plots/roc-curve.jpg"]').click();
  await page.getByTestId('image').waitFor();
  assert.match(await page.getByTestId('file-name').innerText(),/roc-curve/);
  await page.getByTestId('tree-search').fill('predictions.csv');
  await page.locator('[data-path="tables/predictions.csv"]').click();
  await page.getByTestId('csv').waitFor();
  assert.equal(await page.locator('[data-testid="csv"] tbody tr').count(),10);
  const firstCustomer=await page.locator('[data-testid="csv"] tbody tr').first().innerText();
  await page.getByTestId('page-next').click();
  await page.waitForFunction(()=>document.querySelector('[data-testid="page-pos"]')?.textContent.includes('Page 2'));
  assert.notEqual(await page.locator('[data-testid="csv"] tbody tr').first().innerText(),firstCustomer);

  await open('#/artifacts?path=tables/predictions-full.csv');
  await page.getByTestId('csv').waitFor();
  assert.equal(await page.locator('[data-testid="csv"] tbody tr').count(),50);
  assert.match(await page.getByTestId('row-bound').innerText(),/48,211,930/);
  await shot('artifacts-large-csv');

  await open('#/artifacts?path=reports/evaluation-report.pdf');
  await page.getByTestId('page-image').waitFor();
  await page.getByTestId('page-next').click();
  await page.waitForFunction(()=>document.querySelector('[data-testid="page-image"]')?.getAttribute('src').includes('report-page-2.png'));

  await open('#/artifacts?path=plots/training.gif');
  await page.getByTestId('image').waitFor();
  await page.waitForFunction(()=>document.querySelector('[data-testid="image"]')?.naturalWidth>0);
  await page.getByTestId('gif-toggle').click();
  assert.equal(await page.getByTestId('gif-toggle').getAttribute('aria-pressed'),'true');
  await page.getByTestId('gif-toggle').click();
  assert.equal(await page.getByTestId('gif-toggle').getAttribute('aria-pressed'),'false');

  await open('#/artifacts?path=preview-states/slow-table.csv');
  await page.getByTestId('cancel').click();
  await page.locator('[data-state="cancelled"]').waitFor();
  await open('#/artifacts?path=preview-states/unreadable-preview.png');
  await page.locator('[data-state="error"]').waitFor();
  await open('#/artifacts?path=preview-states/empty.txt');
  await page.locator('[data-state="empty"]').waitFor();

  assert(!requested.some(r=>r.method==='GET'&&r.path.endsWith('microscopy.tiff')),'TIFF preview must use bounded derivatives');
  assert(!requested.some(r=>r.method==='GET'&&r.path.endsWith('evaluation-report.pdf')),'Paged preview must not eagerly fetch full PDF');

  await open('#/artifacts?path=images/microscopy.tiff');
  await page.reload({waitUntil:'networkidle'});
  assert.match(page.url(),/microscopy\.tiff/);

  await open('#/overview');
  await page.getByTestId('theme').click();
  assert.equal(await page.locator('html').getAttribute('data-mode'),'light');
  await shot('overview-light');
  await page.setViewportSize({width:390,height:844});
  await open('#/overview');
  await shot('overview-mobile');
  assert(await page.evaluate(()=>document.documentElement.scrollWidth<=innerWidth+1),'Page must not overflow on mobile');
  await open('#/artifacts?path=tables/predictions.csv');
  await shot('artifacts-mobile');
  assert(await page.evaluate(()=>document.documentElement.scrollWidth<=innerWidth+1),'Artifact page must not overflow on mobile');
  const htmlPage=await browser.newPage({viewport:{width:1440,height:1000}});
  const htmlFailures=[];
  htmlPage.on('pageerror',e=>htmlFailures.push(e.message));
  htmlPage.on('dialog',async d=>{htmlFailures.push('HTML artifact executed dialog '+d.message());await d.dismiss();});
  htmlPage.on('request',r=>{
    const u=new URL(r.url());
    if(u.protocol.startsWith('http')&&(u.origin!==new URL(base).origin||!u.pathname.startsWith(prefix)))htmlFailures.push('HTML escaped preview request '+u.href);
  });
  await htmlPage.goto(base+'#/artifacts?path=config/summary.html',{waitUntil:'networkidle'});
  const htmlFrame=htmlPage.getByTestId('html-frame');
  await htmlFrame.waitFor();
  assert.equal(await htmlFrame.getAttribute('sandbox'),'');
  assert.match(await htmlFrame.getAttribute('srcdoc'),/Content-Security-Policy/i);
  const rendered=htmlPage.frameLocator('[data-testid="html-frame"]');
  await rendered.locator('h1').first().waitFor();
  assert.match(await rendered.locator('body').innerText(),/churn|run summary|evaluation/i);
  await htmlPage.screenshot({path:join(shots,'artifacts-html-isolation.png'),fullPage:true});
  await htmlPage.getByTestId('html-source').click();
  assert.match(await htmlPage.locator('[data-testid="preview"] pre').innerText(),/<h1>/);
  await htmlPage.goto(base+'#/artifacts?path=reports/report.html',{waitUntil:'networkidle'});
  await htmlPage.getByTestId('html-frame').waitFor();
  await htmlPage.frameLocator('[data-testid="html-frame"]').locator('h1').first().waitFor();
  await htmlPage.screenshot({path:join(shots,'artifacts-html.png'),fullPage:true});
  assert.deepEqual(htmlFailures,[]);
  await htmlPage.close();

  await open('#/metrics');
  const mobilePlot=page.getByTestId('metric-chart').getByTestId('chart-plot');
  await mobilePlot.scrollIntoViewIfNeeded();
  await mobilePlot.focus();
  await mobilePlot.press('Home');
  const mobileTip=page.getByTestId('chart-tooltip');
  await mobileTip.waitFor();
  const tipBox=await mobileTip.boundingBox();
  assert(tipBox.x>=0 && tipBox.x+tipBox.width<=391,'Tooltip stays within the mobile viewport');
  await shot('metrics-tooltip-mobile');
  assert.deepEqual(failures,[]);
  console.log(JSON.stringify({result:'PASS',screenshots:shots,requests:requested.length,checks:['rendered isolated HTML/source','existing JSON syntax coloring','metric hover/keyboard tooltips','hardware hover tooltips','run comparison','live metric progress','all tabs','directory search/selection','CSV paging and bounded large table','PDF page navigation','GIF pause/play','cancel/error/empty states','real image/PDF/TIFF previews','no eager original PDF/TIFF reads','hash reload','light theme','mobile layout','no unexpected browser errors or external requests']}));
} finally {
  await browser.close();
  await new Promise(r=>server.close(r));
}
