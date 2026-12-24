// @vitest-environment jsdom
import { act } from 'react';
import { createRoot } from 'react-dom/client';
import { expect, test, vi } from 'vitest';
import { SqlEditor } from './SqlEditor';

/** A Monaco that finishes loading when the test says so and holds only its text. */
const monaco = vi.hoisted(() => {
  let load = () => {};
  const loaded = new Promise<void>((resolve) => (load = resolve));
  const created: { text: string }[] = [];
  const editor = {
    defineTheme() {},
    setTheme() {},
    create(_element: HTMLElement, options: { value: string }) {
      const held = { text: options.value };
      const listeners: (() => void)[] = [];
      created.push(held);
      return {
        getValue: () => held.text,
        setValue(text: string) {
          held.text = text;
          for (const listener of listeners) listener();
        },
        getContentHeight: () => 20,
        getModel: () => null,
        onDidChangeCursorPosition() {},
        onDidContentSizeChange() {},
        onDidChangeModelContent: (listener: () => void) => listeners.push(listener),
        onKeyDown() {},
        dispose() {},
      };
    },
  };
  return { load, loaded, created, editor };
});
vi.mock('monaco-editor', async () => {
  await monaco.loaded;
  return { editor: monaco.editor };
});

test('text inserted while Monaco loads is what the editor opens with, and is not reported as an edit', async () => {
  const container = document.body.appendChild(document.createElement('div'));
  const root = createRoot(container);
  const onChange = vi.fn();
  const show = (value: string) =>
    act(async () => root.render(<SqlEditor mode="sql" ariaLabel="SQL editor" value={value} onChange={onChange} />));

  await show('SELECT  FROM t');
  await show('SELECT name FROM t');
  expect(monaco.created).toEqual([]);

  monaco.load();
  await act(() => vi.waitFor(() => expect(monaco.created).toHaveLength(1)));
  expect(monaco.created[0].text).toBe('SELECT name FROM t');
  expect(container.querySelector('textarea')?.value).toBe('SELECT name FROM t');
  expect(onChange).not.toHaveBeenCalled();
  await act(async () => root.unmount());
});
