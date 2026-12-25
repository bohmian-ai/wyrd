/** Reads what a rendered chart shows, for `tests/*.integration.test.ts`. */
import type { Locator } from 'playwright';

export interface Sample {
  readonly atMs: number;
  readonly values: Readonly<Record<string, number | null>>;
}

/** Every sample a chart draws, read as a keyboard user reads it: one tooltip per arrow press, until it stops moving. */
export async function readSamples(chart: Locator): Promise<Sample[]> {
  if ((await chart.count()) === 0) return [];
  const page = chart.page();
  const plotLabel = await chart.getAttribute('aria-label');
  await chart.locator('xpath=..').focus();
  const samples: Sample[] = [];
  let previous = '';
  for (;;) {
    await page.keyboard.press('ArrowRight');
    const [sample] = await page.locator('[data-plot-readout]:visible').evaluateAll((all, expectedLabel) => {
      const matched = expectedLabel
        ? all.filter((each) => each.getAttribute('data-plot-label') === expectedLabel)
        : all;
      return matched.map((each) => ({
        html: each.outerHTML,
        atMs: Number(each.getAttribute('data-at')),
        values: [...each.querySelectorAll('[data-series-key]')].map((row) => [
          row.getAttribute('data-series-key') ?? '',
          row.getAttribute('data-value') ?? '',
        ]),
      }));
    }, plotLabel);
    if (!sample || sample.html === previous) break;
    previous = sample.html;
    samples.push({
      atMs: sample.atMs,
      values: Object.fromEntries(sample.values.map(([key, value]) => [key, value === '' ? null : Number(value)])),
    });
  }
  await page.keyboard.press('Escape');
  return samples;
}
