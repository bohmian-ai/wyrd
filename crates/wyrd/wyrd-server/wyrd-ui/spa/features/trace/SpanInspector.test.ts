import { expect, test } from 'vitest';
import type { JsonValue } from '@spa/generated/contracts';
import { readMessages } from './SpanInspector';

test('recorded messages keep their order and every part, whatever shape the instrumentation wrote', () => {
  const call = { type: 'tool_call', name: 'lookup', arguments: { id: 7 } };
  const recorded: JsonValue = [
    { role: 'system', content: 'Be brief' },
    { role: 'assistant', parts: [{ type: 'text', content: 'Checking' }, call], finish_reason: 'tool_call' },
    { role: 'tool', content: null, tool_call_id: 'c1' },
    { unfamiliar: true },
  ];
  const messages = [
    { role: 'system', parts: ['Be brief'] },
    { role: 'assistant', parts: [{ type: 'text', content: 'Checking' }, call] },
    { role: 'tool', parts: [{ tool_call_id: 'c1' }] },
    { parts: [{ unfamiliar: true }] },
  ];
  expect(readMessages(recorded)).toEqual(messages);
  expect(readMessages(JSON.stringify(recorded))).toEqual(messages);
  expect(readMessages('plain prompt, not JSON')).toEqual([{ parts: ['plain prompt, not JSON'] }]);
  expect(readMessages(undefined)).toEqual([]);
});
