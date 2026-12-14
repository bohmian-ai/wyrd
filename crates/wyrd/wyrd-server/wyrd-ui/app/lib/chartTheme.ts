import { useState, useEffect } from 'react';

export function useThemeMode(): 'dark' | 'light' {
  const [mode, setMode] = useState<'dark' | 'light'>('dark');

  useEffect(() => {
    const read = () => (document.documentElement.classList.contains('dark') ? 'dark' : 'light');
    setMode(read());
    const obs = new MutationObserver(() => setMode(read()));
    obs.observe(document.documentElement, { attributes: true, attributeFilter: ['class'] });
    return () => obs.disconnect();
  }, []);

  return mode;
}

/**
 * Reads live theme tokens from the CSS custom properties generated from
 * brand/palette.json, resolving <html>'s computed style once. Values are empty
 * during server render, where charts never draw. `themeMode` is a dependency
 * key: callers recompute when the mode flips. `sans` is for labels and
 * tooltips, `mono` for axis values.
 */
export function getChartPalette(_themeMode: 'dark' | 'light') {
  const style = typeof window === 'undefined' ? null : getComputedStyle(document.documentElement);
  const cssVar = (name: string) => style?.getPropertyValue(name).trim() ?? '';
  return {
    text: cssVar('--text'),
    muted: cssVar('--muted'),
    border: cssVar('--border'),
    grid: cssVar('--border-soft'),
    tooltipBg: cssVar('--surface'),
    tooltipBorder: cssVar('--border'),
    declare: cssVar('--declare'),
    observe: cssVar('--observe'),
    series3: cssVar('--series-3'),
    series4: cssVar('--series-4'),
    series5: cssVar('--series-5'),
    ok: cssVar('--ok'),
    warn: cssVar('--warn'),
    danger: cssVar('--danger'),
    sans: cssVar('--font-sans'),
    mono: cssVar('--font-mono'),
  };
}

export const SERIES_CSS_VARS = [
  'var(--declare)',
  'var(--observe)',
  'var(--series-3)',
  'var(--series-4)',
  'var(--series-5)',
] as const;

export function resolveColorToken(token: string, palette: ReturnType<typeof getChartPalette>): string {
  switch (token) {
    case 'var(--declare)':
      return palette.declare;
    case 'var(--observe)':
      return palette.observe;
    case 'var(--series-3)':
      return palette.series3;
    case 'var(--series-4)':
      return palette.series4;
    case 'var(--series-5)':
      return palette.series5;
    case 'var(--danger)':
      return palette.danger;
    case 'var(--warn)':
      return palette.warn;
    case 'var(--ok)':
      return palette.ok;
    case 'var(--muted)':
      return palette.muted;
    default:
      return token;
  }
}
