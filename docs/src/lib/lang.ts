import { useSyncExternalStore } from 'react';

// The multi-language device: one shared choice (Python, Rust, TypeScript, or
// YAML) that every LangTabs block on every page follows, persisted to
// localStorage under `wyrd:lang`. Prerendered HTML and first paint show
// Python; the stored choice applies once the page hydrates.

export type Lang = 'python' | 'rust' | 'typescript' | 'yaml';

export const LANGS: { id: Lang; label: string }[] = [
  { id: 'python', label: 'Python' },
  { id: 'rust', label: 'Rust' },
  { id: 'typescript', label: 'TypeScript' },
  { id: 'yaml', label: 'YAML' }
];

const KEY = 'wyrd:lang';
const DEFAULT: Lang = 'python';
const listeners = new Set<() => void>();
let value: Lang | undefined;

/** The current choice: the stored one when valid, else Python. */
export function getLang(): Lang {
  if (value === undefined) {
    let stored: string | null = null;
    try {
      stored = localStorage.getItem(KEY);
    } catch {
      // Storage unavailable: keep the default.
    }
    value = LANGS.find((l) => l.id === stored)?.id ?? DEFAULT;
  }
  return value;
}

/** Choose the language for every LangTabs block, and remember it. */
export function setLang(next: Lang): void {
  value = next;
  try {
    localStorage.setItem(KEY, next);
  } catch {
    // Storage unavailable: keep the in-memory choice.
  }
  listeners.forEach((notify) => notify());
}

function subscribe(notify: () => void): () => void {
  listeners.add(notify);
  return () => listeners.delete(notify);
}

/** The reader's chosen language; re-renders the caller when it changes. */
export function useLang(): Lang {
  return useSyncExternalStore(subscribe, getLang, () => DEFAULT);
}
