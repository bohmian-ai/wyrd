import { expect, test } from 'vitest';
import type { ServiceSpec } from '@spa/generated/contracts';
import { cardFilter, parseCardSearch, parseCardsSearch } from '@spa/lib/investigation';
import { activationDetail, serviceBindings } from './bindings';

test('a Card link names one version, by UID or by name and version', () => {
  const uid = '01a28622-0000-7000-8000-00000000eeef';
  expect(parseCardSearch({ kind: 'Model', uid }).ok).toBe(true);
  expect(parseCardSearch({ kind: 'Model', name: 'risk', version: '1.0.0', tab: 'files', file: 'a.txt' })).toMatchObject({
    ok: true,
    value: { kind: 'Model', name: 'risk', version: '1.0.0', tab: 'files', file: 'a.txt' },
  });
  for (const refused of [
    { name: 'risk', version: '1.0.0' },
    { kind: 'Model', name: 'risk' },
    { kind: 'Model', version: '1.0.0' },
    { kind: 'Tool', name: 'risk', version: '1.0.0' },
    { kind: 'Model', uid: 'latest' },
    { kind: 'Model', name: 'risk', version: '1.0.0', tab: 'reviews' },
  ]) {
    expect(parseCardSearch(refused).ok, JSON.stringify(refused)).toBe(false);
  }
});

test('an Experiment link names one Run or two or three compared Runs, never both', () => {
  const [a, b, c, d] = ['a', 'b', 'c', 'd'].map((last) => `01a28622-0000-7000-8000-00000000000${last}`);
  const link = (rest: object) => parseCardSearch({ kind: 'Experiment', name: 'risk', version: '1.0.0', ...rest });
  expect(link({ view: 'compare', runs: [c, a, c] })).toMatchObject({ ok: true, value: { runs: [c, a] } });
  expect(link({ run: a, view: 'metrics', metric: 'val:auc', runs: [b, a], axis: 'elapsed' }).ok).toBe(true);
  expect(link({ sort: 'desc:metric:val:auc', status: 'failed', after: 'AbC-_9' }).ok).toBe(true);
  for (const refused of [
    { view: 'compare', runs: [a] },
    { view: 'compare', run: a, runs: [a, b] },
    { view: 'metrics' },
    { runs: [a, b, c, d] },
    { run: 'latest' },
    { sort: 'desc:ended' },
    { status: 'done' },
  ]) {
    expect(link(refused).ok, JSON.stringify(refused)).toBe(false);
  }
});

test('Registry text is a name search until it is a metadata query', () => {
  expect(cardFilter('gpt-4.1')).toBe('name =~ "(?i)gpt-4[.]1"');
  expect(cardFilter('labels.team = "support"')).toBe('labels.team = "support"');
  expect(cardFilter(undefined)).toBeUndefined();
  expect(parseCardsSearch({ kind: 'verifier' }).ok).toBe(false);
});

test('one Verifier bound to a Service and to its component keeps two selections', () => {
  const verified_by = [{ verifier: { kind: 'Verifier', name: 'check', version: '1.0.0' } }] as const;
  const spec: ServiceSpec = {
    verified_by,
    components: [{ alias: 'agent', ref: { kind: 'Agent', name: 'a', version: '1.0.0' }, verified_by }],
  };
  expect(serviceBindings(spec).map(({ key }) => key)).toEqual(['check@1.0.0', 'agent/check@1.0.0']);
  expect(activationDetail({ kind: 'schedule', cron: '0 2 * * *' })).toBe('0 2 * * * · UTC');
});
