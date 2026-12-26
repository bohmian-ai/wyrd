// @vitest-environment jsdom
import { act, createElement } from 'react';
import { createRoot } from 'react-dom/client';
import { expect, test } from 'vitest';
import type { JsonValue } from '@spa/generated/contracts';
import { Conversation, readMessages, readPart, readToolDefinitions, serviceColor, toolCallNames } from './SpanInspector';

const NO_CALLS = new Map<string, string>();

test('every service name lands on one of the six service colors, and a missing name on none', () => {
  const used = new Set(Array.from({ length: 200 }, (_, index) => serviceColor(`service-${index}`)));
  expect([...used].sort()).toEqual([
    'var(--series-4)',
    'var(--series-5)',
    'var(--service-0)',
    'var(--service-1)',
    'var(--service-2)',
    'var(--service-3)',
  ]);
  expect([null, undefined, ''].map(serviceColor)).toEqual(Array(3).fill('var(--muted)'));
});

test('recorded messages keep their order and every part, whatever shape the instrumentation wrote', () => {
  const call = { type: 'tool_call', name: 'lookup', arguments: { id: 7 } };
  const recorded: JsonValue = [
    { role: 'system', content: 'Be brief' },
    { role: 'assistant', parts: [{ type: 'text', content: 'Checking' }, call], finish_reason: 'tool_call' },
    { role: 'assistant', content: 'Done', finish_reason: { code: 3 } },
    { role: 'tool', content: null, tool_call_id: 'c1' },
    { unfamiliar: true },
  ];
  const messages = [
    { role: 'system', parts: ['Be brief'] },
    { role: 'assistant', finishReason: 'tool_call', parts: [{ type: 'text', content: 'Checking' }, call] },
    { role: 'assistant', parts: ['Done', { finish_reason: { code: 3 } }] },
    { role: 'tool', parts: [{ tool_call_id: 'c1' }] },
    { parts: [{ unfamiliar: true }] },
  ];
  expect(readMessages(recorded)).toEqual(messages);
  expect(readMessages(JSON.stringify(recorded))).toEqual(messages);
  expect(readMessages('plain prompt, not JSON')).toEqual([{ parts: ['plain prompt, not JSON'] }]);
  expect(readMessages(undefined)).toEqual([]);
});

test('a tool response takes its name from the call with the same id, in input or output', () => {
  const names = toolCallNames([
    ...readMessages([{ role: 'assistant', parts: [{ type: 'tool_call', id: 'c1', name: 'lookup_order' }] }]),
    ...readMessages([{ role: 'assistant', parts: [{ type: 'tool_call', id: 'c2', name: 'lookup_policy' }] }]),
  ]);
  const response = (fields: Record<string, JsonValue>) => readPart({ type: 'tool_call_response', ...fields }, names);

  expect(response({ id: 'c1', response: '{"days":45}' })).toMatchObject({ name: 'lookup_order', id: 'c1', payload: { days: 45 }, failed: false });
  expect(response({ id: 'c2', result: 'ok' })).toMatchObject({ name: 'lookup_policy', payload: 'ok' });
  expect(response({ id: 'c1', name: 'renamed', content: 0 })).toMatchObject({ name: 'renamed', payload: 0 });
  expect(response({ id: 'c9', response: 'ok' })).toMatchObject({ name: undefined, id: 'c9' });
});

test('a tool response is failed only when its own fields say so', () => {
  const failed = (fields: Record<string, JsonValue>) => {
    const part = readPart({ type: 'tool_call_response', ...fields }, NO_CALLS);
    return part.kind === 'response' && part.failed;
  };
  expect(failed({ response: { error: 'timeout' } })).toBe(true);
  expect(failed({ response: '{"status":"error"}' })).toBe(true);
  expect(failed({ response: 'late', is_error: true })).toBe(true);
  expect(failed({ response: { error: null, rows: 2 } })).toBe(false);
  expect(failed({ response: 'No error found' })).toBe(false);
});

test('a part keeps every field its view does not show, and an unfamiliar part stays whole', () => {
  expect(readPart({ type: 'reasoning', content: 'Check the window' }, NO_CALLS)).toEqual({ kind: 'reasoning', text: 'Check the window' });
  expect(readPart({ type: 'text', text: 'Hi', citations: ['a'] }, NO_CALLS)).toEqual({ kind: 'text', text: 'Hi', rest: { citations: ['a'] } });
  expect(readPart({ type: 'tool_call', id: 7, name: 'lookup', arguments: '{"a":1}' }, NO_CALLS)).toEqual({
    kind: 'call',
    name: 'lookup',
    payload: { a: 1 },
    rest: { id: 7 },
  });
  const unfamiliar: JsonValue[] = [
    { type: 'blob', mime_type: 'image/png', content: 'aGk=' },
    { type: 'uri', uri: 'gs://bucket/file' },
    { type: 'tool_call', arguments: { nameless: true } },
    { type: 'tool_call_response', id: 'c1' },
    { type: 'reasoning', signature: 'opaque' },
    ['nested'],
    null,
  ];
  for (const value of unfamiliar) expect(readPart(value, NO_CALLS)).toEqual({ kind: 'other', value });
});

test('tool definitions read from JSON text or arrays, and a definition without a name is kept whole', () => {
  const parameters = { type: 'object', properties: { id: { type: 'string' } } };
  const recorded: JsonValue = [
    { type: 'function', name: 'lookup', description: 'Find an order', parameters },
    { type: 'function', function: { name: 'nested', parameters } },
    { name: 'other_schema', input_schema: parameters },
    { type: 'web_search' },
  ];
  const tools = [
    { name: 'lookup', description: 'Find an order', parameters },
    { name: 'nested', parameters },
    { name: 'other_schema', parameters: { input_schema: parameters } },
    { name: 'Unnamed tool', parameters: { type: 'web_search' } },
  ];
  expect(readToolDefinitions(recorded)).toEqual(tools);
  expect(readToolDefinitions(JSON.stringify(recorded))).toEqual(tools);
  expect(readToolDefinitions(undefined)).toEqual([]);
});

test('only an input of more than four turns folds, and what is folded or collapsed opens in one click', async () => {
  (globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;
  const container = document.createElement('div');
  document.body.appendChild(container);
  const root = createRoot(container);
  const show = (turns: number) =>
    act(() =>
      root.render(
        createElement(Conversation, {
          system: [],
          tools: [],
          input: readMessages(Array.from({ length: turns }, (_, index) => ({ role: 'user', content: `turn-${index}` }))),
          output: readMessages([
            {
              role: 'assistant',
              finish_reason: 'stop',
              parts: [
                { type: 'custom', marker: 'unfamiliar-marker' },
                { type: 'tool_call', name: 'bulk', arguments: { ids: Array.from({ length: 9 }, (_, index) => `id-${index}`) } },
              ],
            },
          ]),
          below: false,
        }),
      ),
    );
  try {
    show(4);
    expect(container.textContent).toContain('turn-0');
    expect(container.querySelector('button[aria-expanded]')).toBeNull();

    show(5);
    const toggle = container.querySelector('button[aria-expanded]') as HTMLButtonElement;
    expect(toggle.textContent).toBe('Show 2 earlier turns');
    expect(container.textContent).not.toContain('turn-1');
    expect(container.textContent).toContain('turn-2');
    act(() => toggle.click());
    expect(toggle.textContent).toBe('Hide earlier turns');
    expect(container.textContent).toContain('turn-0');

    expect(container.textContent).toContain('stop');
    expect(container.textContent).toContain('unfamiliar-marker');

    const payload = container.querySelector('details') as HTMLDetailsElement;
    expect(payload.textContent).toBe('Show full arguments (13 lines)');
    await act(async () => {
      payload.open = true;
      await new Promise((resolve) => setTimeout(resolve, 0));
    });
    expect(payload.textContent).toContain('id-8');
  } finally {
    act(() => root.unmount());
    container.remove();
  }
});
