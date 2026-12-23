// Display formatting only. Byte units are named exactly: GB is decimal (10^9 bytes) and GiB binary (2^30 bytes).

const int = new Intl.NumberFormat('en-US', { maximumFractionDigits: 0 });
const two = new Intl.NumberFormat('en-US', { minimumFractionDigits: 2, maximumFractionDigits: 2 });
const one = new Intl.NumberFormat('en-US', { maximumFractionDigits: 1 });

export const fmtInt = (n) => int.format(n);
export const fmtBytes = (n) => `${int.format(n)} bytes`;
/** Decimal gigabytes: 1 GB = 1,000,000,000 bytes. */
export const fmtGB = (n) => `${two.format(n / 1e9)} GB`;
/** Binary gibibytes: 1 GiB = 1,073,741,824 bytes. */
export const fmtGiB = (n) => `${one.format(n / 2 ** 30)} GiB`;
export const fmtPct = (n) => `${one.format(n * 100)}%`;

/** Compact counts: 1,400 → 1.4k, 2,300,000 → 2.3M. */
export function fmtCompact(n) {
  if (n === null || n === undefined) return '—';
  const abs = Math.abs(n);
  if (abs >= 1e9) return `${one.format(n / 1e9)}B`;
  if (abs >= 1e6) return `${one.format(n / 1e6)}M`;
  if (abs >= 1e4) return `${one.format(n / 1e3)}k`;
  return abs < 10 && n % 1 ? one.format(n) : int.format(n);
}

/** An amount in its own currency; amounts in different currencies are never added together. */
export function fmtMoney(amount, currency, digits = 2) {
  return new Intl.NumberFormat('en-US', { style: 'currency', currency, minimumFractionDigits: digits, maximumFractionDigits: Math.max(digits, 2) }).format(amount);
}

export function fmtDuration(seconds) {
  if (seconds === null || seconds === undefined) return '—';
  if (seconds < 1) return `${int.format(seconds * 1000)} ms`;
  return `${one.format(seconds)} s`;
}

const months = ['Jan', 'Feb', 'Mar', 'Apr', 'May', 'Jun', 'Jul', 'Aug', 'Sep', 'Oct', 'Nov', 'Dec'];
const pad = (n) => String(n).padStart(2, '0');
/** `24 Nov 2026, 13:00 UTC` */
export function fmtInstant(ms) {
  const d = new Date(ms);
  return `${d.getUTCDate()} ${months[d.getUTCMonth()]} ${d.getUTCFullYear()}, ${pad(d.getUTCHours())}:${pad(d.getUTCMinutes())} UTC`;
}
export const fmtDay = (ms) => { const d = new Date(ms); return `${d.getUTCDate()} ${months[d.getUTCMonth()]}`; };
export const fmtClock = (ms) => { const d = new Date(ms); return `${pad(d.getUTCHours())}:${pad(d.getUTCMinutes())}`; };
export const isoDay = (ms) => new Date(ms).toISOString().slice(0, 10);

/** A seeded generator, so the sample values are the same on every load and in every screenshot. */
export function seeded(seed) {
  let s = seed >>> 0;
  return () => {
    s = (s * 1664525 + 1013904223) >>> 0;
    return s / 2 ** 32;
  };
}
