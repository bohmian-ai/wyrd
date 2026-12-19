/**
 * Local-only UI presentation preferences (theme mode and sidebar geometry).
 * Never stores credentials, tokens, or remote workspace data.
 */

const THEME_KEY = 'wyrd-theme';
const SIDEBAR_WIDTH_KEY = 'wyrd-sidebar-width';
const SIDEBAR_COLLAPSED_KEY = 'wyrd-sidebar-collapsed';

export const DEFAULT_SIDEBAR_WIDTH = 208;
export const MIN_SIDEBAR_WIDTH = 160;
export const MAX_SIDEBAR_WIDTH = 360;

export function isDarkTheme(): boolean {
  if (typeof document === 'undefined') return true;
  return document.documentElement.classList.contains('dark');
}

export function setDarkTheme(dark: boolean): void {
  if (typeof document === 'undefined') return;
  document.documentElement.classList.toggle('dark', dark);
  try {
    localStorage.setItem(THEME_KEY, dark ? 'dark' : 'light');
  } catch {
    // Preference persistence is optional.
  }
}

export function toggleTheme(): boolean {
  const next = !isDarkTheme();
  setDarkTheme(next);
  return next;
}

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
