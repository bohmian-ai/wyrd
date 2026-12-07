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

function cssVar(name: string, fallback: string): string {
  if (typeof window === 'undefined') return fallback;
  const val = getComputedStyle(document.documentElement).getPropertyValue(name).trim();
  return val || fallback;
}

/** Reads live theme tokens directly from CSS custom properties (single source of truth). */
export function getChartPalette(themeMode: 'dark' | 'light') {
  const dark = themeMode === 'dark';
  return {
    text: cssVar('--text', dark ? '#edf0f7' : '#101014'),
    muted: cssVar('--muted', dark ? '#8f92a5' : '#62626d'),
    border: cssVar('--border', dark ? '#2b3044' : '#d9dde5'),
    grid: cssVar('--border-soft', dark ? '#212536' : '#e8ebf0'),
    tooltipBg: cssVar('--surface', dark ? '#12141c' : '#ffffff'),
    tooltipBorder: cssVar('--border', dark ? '#2b3044' : '#d9dde5'),
    declare: cssVar('--declare', dark ? '#7a8cff' : '#4d5ef0'),
    observe: cssVar('--observe', '#c5f23b'),
    series3: cssVar('--series-3', dark ? '#38bdf8' : '#0284c7'),
    series4: cssVar('--series-4', dark ? '#a78bfa' : '#7c3aed'),
    series5: cssVar('--series-5', dark ? '#2dd4bf' : '#0d9488'),
    ok: cssVar('--ok', '#3dbe5a'),
    warn: cssVar('--warn', '#f0a13c'),
    danger: cssVar('--danger', '#e2484d'),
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
