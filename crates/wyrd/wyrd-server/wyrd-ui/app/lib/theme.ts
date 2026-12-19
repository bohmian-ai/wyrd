/**
 * Single owner of local theme preference persistence and pre-paint class
 * initialization shared by SSR and SPA hosts. Stores only `'light'` or `'dark'`.
 */

export type ThemeMode = 'light' | 'dark';

export const THEME_STORAGE_KEY = 'wyrd-theme';

/**
 * Synchronous pre-paint script injected into both SSR and SPA HTML heads so the
 * `dark` class matches saved preference before first paint.
 */
export const THEME_INIT_SCRIPT = `(function(){try{var m=localStorage.getItem('${THEME_STORAGE_KEY}');if(m==='light')document.documentElement.classList.remove('dark');else document.documentElement.classList.add('dark');}catch(e){}})();`;

/** Read the saved theme preference, defaulting to `'dark'`. */
export function readTheme(): ThemeMode {
  try {
    return localStorage.getItem(THEME_STORAGE_KEY) === 'light' ? 'light' : 'dark';
  } catch {
    return 'dark';
  }
}

/** Return whether the document root currently has the `dark` class enabled. */
export function isDarkTheme(): boolean {
  if (typeof document === 'undefined') return true;
  return document.documentElement.classList.contains('dark');
}

/** Apply `mode` to the document root and persist it to localStorage when available. */
export function applyTheme(mode: ThemeMode): void {
  if (typeof document !== 'undefined') {
    document.documentElement.classList.toggle('dark', mode === 'dark');
  }
  try {
    localStorage.setItem(THEME_STORAGE_KEY, mode);
  } catch {
    // Preference persistence is optional.
  }
}

/** Flip the active theme between `'dark'` and `'light'`, persist it, and return whether dark mode is now active. */
export function toggleTheme(): boolean {
  const next: ThemeMode = isDarkTheme() ? 'light' : 'dark';
  applyTheme(next);
  return next === 'dark';
}
