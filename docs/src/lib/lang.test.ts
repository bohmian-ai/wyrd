import { beforeEach, describe, expect, it, vi } from 'vitest';

const store = new Map<string, string>();
vi.stubGlobal('localStorage', {
  getItem: (k: string) => store.get(k) ?? null,
  setItem: (k: string, v: string) => void store.set(k, v)
});

describe('shared language choice', () => {
  beforeEach(() => {
    store.clear();
    vi.resetModules();
  });

  it('offers Python, Rust, TypeScript, and YAML in that order', async () => {
    const { LANGS } = await import('./lang.js');
    expect(LANGS.map((l) => l.id)).toEqual(['python', 'rust', 'typescript', 'yaml']);
  });

  it('persists a TypeScript choice for every later block and visit', async () => {
    const first = await import('./lang.js');
    first.setLang('typescript');
    expect(store.get('wyrd:lang')).toBe('typescript');

    vi.resetModules();
    const later = await import('./lang.js');
    expect(later.getLang()).toBe('typescript');
  });

  it('ignores an unknown stored value and keeps the Python default', async () => {
    store.set('wyrd:lang', 'go');
    const { getLang } = await import('./lang.js');
    expect(getLang()).toBe('python');
  });
});
