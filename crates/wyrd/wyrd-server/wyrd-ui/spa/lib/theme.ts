/**
 * Local-only UI presentation preferences for the SPA. Theme persistence is
 * owned by `$lib/theme`; sidebar geometry stays SPA-local.
 * Never stores credentials, tokens, or remote workspace data.
 */
import { applyTheme, isDarkTheme, toggleTheme } from '$lib/theme';

export { isDarkTheme, toggleTheme };

export function setDarkTheme(dark: boolean): void {
  applyTheme(dark ? 'dark' : 'light');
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
