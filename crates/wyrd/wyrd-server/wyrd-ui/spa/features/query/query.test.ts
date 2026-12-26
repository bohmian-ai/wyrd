import { QueryClient } from '@tanstack/react-query';
import { expect, test } from 'vitest';
import { NEW_TARGET, draftDefinition, insertColumn, suggestVisualization, tablesIn, targetKey, type WorkbenchTarget } from './definition';
import { querySession } from './session';

const saved = (id: string): WorkbenchTarget => ({ source: 'saved', id, revision: null });
const shown = (target: WorkbenchTarget) => ({ target, title: 'shown', kind: 'query' as const, bounds: {} });
const edit = { edit: { asset: null, referenced: null, definition: draftDefinition('SELECT 2', []) } };

test('a column lands at the insertion point, apart from its neighbours and quoted when it must be', () => {
  expect(insertColumn('SELECT  FROM t', 7, 'name')).toEqual({ sql: 'SELECT name FROM t', cursor: 11 });
  expect(insertColumn('SELECT', 6, 'name')).toEqual({ sql: 'SELECT name', cursor: 11 });
  expect(insertColumn('FROM t', 0, 'Odd "one"').sql).toBe('"Odd ""one""" FROM t');
  expect(insertColumn('SELECT ', 999, 'name').sql).toBe('SELECT name');
});

test('a statement names its tables once each, in order', () => {
  const sql = 'SELECT * FROM bifrost.traces.spans s JOIN bifrost.logs.records USING (id), bifrost.traces.spans';
  expect(tablesIn(sql)).toEqual([
    { namespace: 'bifrost.traces', name: 'spans' },
    { namespace: 'bifrost.logs', name: 'records' },
  ]);
});

test('a result is first drawn by what its columns hold', () => {
  const [at, name, count] = [
    { name: 'at', type: 'Timestamp(Nanosecond)' },
    { name: 'name', type: 'Utf8' },
    { name: 'n', type: 'Int64' },
  ];
  expect(suggestVisualization([name, at, count])).toEqual({ type: 'timeseries', x: 'at', y: ['n'] });
  expect(suggestVisualization([name, count])).toEqual({ type: 'bar', x: 'name', y: ['n'] });
  expect(suggestVisualization([count])).toEqual({ type: 'stat', y: 'n' });
  expect(suggestVisualization([name])).toEqual({ type: 'table' });
});

test('opening a saved query leaves unsaved work as the draft to resume', () => {
  const session = querySession(new QueryClient(), 'acme', 'ada');
  session.updateDraft(targetKey(NEW_TARGET), edit);
  session.show(shown(saved('a')));
  expect(session.state.current.target).toEqual(NEW_TARGET);

  session.updateDraft(targetKey(saved('a')), edit);
  session.show(shown(saved('a')));
  expect(session.state.current.target).toEqual(saved('a'));
});

test('forgetting a withdrawn asset drops all it left behind and nothing else', () => {
  const session = querySession(new QueryClient(), 'acme', 'ada');
  const pinned: WorkbenchTarget = { source: 'saved', id: 'a', revision: 2 };
  const finished = (target: WorkbenchTarget) =>
    ({ key: targetKey(target), value: {} }) as unknown as NonNullable<typeof session.state.finished>;
  for (const id of ['a', 'b']) session.open({ id, title: id, kind: 'query' });
  for (const target of [saved('a'), pinned, saved('b'), NEW_TARGET]) session.updateDraft(targetKey(target), edit);
  session.show(shown(pinned));
  session.update({ finished: finished(pinned) });
  let notified = 0;
  session.subscribe(() => (notified += 1));

  session.forget('a');
  expect(notified).toBe(1);
  expect(session.state.opened.map(({ id }) => id)).toEqual(['b']);
  expect(Object.keys(session.state.drafts)).toEqual([targetKey(saved('b')), targetKey(NEW_TARGET)]);
  expect(session.state.current).toMatchObject({ target: NEW_TARGET, title: 'Untitled query' });
  expect(session.state.finished).toBeNull();

  session.show(shown(saved('b')));
  session.update({ finished: finished(saved('b')) });
  session.forget('a');
  expect(session.state.current.target).toEqual(saved('b'));
  expect(session.state.finished?.key).toBe(targetKey(saved('b')));
});

test('drafts and opened assets never cross a workspace, account or session', () => {
  const client = new QueryClient();
  const session = querySession(client, 'acme', 'ada');
  session.updateDraft(targetKey(NEW_TARGET), edit);
  session.open({ id: 'a', title: 'Private', kind: 'query' });
  expect(querySession(client, 'acme', 'ada')).toBe(session);
  for (const other of [
    querySession(client, 'acme', 'bo'),
    querySession(client, 'globex', 'ada'),
    querySession(new QueryClient(), 'acme', 'ada'),
  ]) {
    expect(other.state.drafts).toEqual({});
    expect(other.state.opened).toEqual([]);
  }
});
