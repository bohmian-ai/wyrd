/**
 * Single owner of local theme initialization, persistence, and sidebar layout
 * preferences. Vite injects `THEME_INIT_SCRIPT` into `spa/index.html` from
 * this exact module. Never stores credentials, tokens, or remote workspace data.
 */

export type ThemeMode = 'light' | 'dark';

export const THEME_STORAGE_KEY = 'wyrd-theme';

/**
 * Synchronous pre-paint script injected into `spa/index.html` so the `dark`
 * class matches the saved preference before first paint.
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

/** Apply dark or light mode using a boolean flag. */
export function setDarkTheme(dark: boolean): void {
  applyTheme(dark ? 'dark' : 'light');
}

/** Flip the active theme between `'dark'` and `'light'`, persist it, and return whether dark mode is now active. */
export function toggleTheme(): boolean {
  const next: ThemeMode = isDarkTheme() ? 'light' : 'dark';
  applyTheme(next);
  return next === 'dark';
}

const SIDEBAR_WIDTH_KEY = 'wyrd-sidebar-width';
const SIDEBAR_COLLAPSED_KEY = 'wyrd-sidebar-collapsed';

export const DEFAULT_SIDEBAR_WIDTH = 208;
export const MIN_SIDEBAR_WIDTH = 160;
export const MAX_SIDEBAR_WIDTH = 360;

export function readSidebarWidth(): number {
  try {
    const raw = Number(localStorage.getItem(SIDEBAR_WIDTH_KEY));
    if (Number.isFinite(raw) && raw >= MIN_SIDEBAR_WIDTH && raw <= MAX_SIDEBAR_WIDTH) return Math.round(raw);
  } catch {
    // Use default.
  }
  return DEFAULT_SIDEBAR_WIDTH;
}

export function writeSidebarWidth(width: number): void {
  const clamped = Math.max(MIN_SIDEBAR_WIDTH, Math.min(MAX_SIDEBAR_WIDTH, Math.round(width)));
  try {
    localStorage.setItem(SIDEBAR_WIDTH_KEY, String(clamped));
  } catch {
    // Optional preference.
  }
}

export function readSidebarCollapsed(): boolean {
  try {
    return localStorage.getItem(SIDEBAR_COLLAPSED_KEY) === '1';
  } catch {
    return false;
  }
}

export function writeSidebarCollapsed(collapsed: boolean): void {
  try {
    localStorage.setItem(SIDEBAR_COLLAPSED_KEY, collapsed ? '1' : '0');
  } catch {
    // Optional preference.
  }
}
