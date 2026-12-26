// @vitest-environment jsdom
import { act, type KeyboardEvent } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { afterEach, beforeEach, expect, test, vi } from 'vitest';
import { Dropdown } from './core';

const outerKey = vi.fn();
let container: HTMLElement;
let root: Root;

/** An open Dropdown beside a widget, both inside an element that listens for Escape. */
function open(onSiblingKey?: (event: KeyboardEvent) => void) {
  act(() =>
    root.render(
      <div onKeyDown={outerKey}>
        <Dropdown trigger="Group" panelLabel="Group by">
          {() => <input aria-label="Filter" />}
        </Dropdown>
        <button type="button" data-sibling onKeyDown={onSiblingKey}>
          Chart
        </button>
      </div>,
    ),
  );
  act(() => container.querySelector<HTMLElement>('[aria-haspopup]')?.click());
  expect(panel()).not.toBeNull();
}

const panel = () => container.querySelector('[role="dialog"]');

function escapeFrom(selector: string) {
  const target = container.querySelector<HTMLElement>(selector);
  target?.focus();
  expect(document.activeElement).toBe(target);
  act(() => {
    target?.dispatchEvent(new window.KeyboardEvent('keydown', { key: 'Escape', bubbles: true, cancelable: true }));
  });
}

beforeEach(() => {
  // jsdom has no popovers and hides every `[popover]`, and nothing hidden takes focus.
  Object.assign(HTMLElement.prototype, {
    showPopover(this: HTMLElement) {
      this.style.display = 'block';
    },
    hidePopover() {},
  });
  vi.stubGlobal(
    'ResizeObserver',
    class {
      observe() {}
      disconnect() {}
    },
  );
  container = document.body.appendChild(document.createElement('div'));
  root = createRoot(container);
  window.addEventListener('keydown', outerKey);
});

afterEach(() => {
  act(() => root.unmount());
  container.remove();
  window.removeEventListener('keydown', outerKey);
  outerKey.mockReset();
  vi.unstubAllGlobals();
  Reflect.deleteProperty(HTMLElement.prototype, 'showPopover');
  Reflect.deleteProperty(HTMLElement.prototype, 'hidePopover');
});

test('Escape inside an open Dropdown closes only the Dropdown', () => {
  open();
  escapeFrom('input');
  expect(panel()).toBeNull();
  expect(outerKey).not.toHaveBeenCalled();
});

test('an open Dropdown stays open when a focused widget outside consumes Escape', () => {
  open((event) => event.preventDefault());
  escapeFrom('[data-sibling]');
  expect(panel()).not.toBeNull();
});

test('Escape outside an open Dropdown closes only the Dropdown when nothing consumes the key', () => {
  // Record drawers listen for Escape on the window.
  const drawerKey = vi.fn();
  window.addEventListener('keydown', drawerKey);
  try {
    open();
    escapeFrom('[data-sibling]');
    expect(panel()).toBeNull();
    expect(drawerKey).not.toHaveBeenCalled();
    escapeFrom('[data-sibling]');
    expect(drawerKey).toHaveBeenCalledOnce();
  } finally {
    window.removeEventListener('keydown', drawerKey);
  }
});
