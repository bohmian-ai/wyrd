/** What the deletion and recovery pages share: how they write a deadline. */
const DAY = new Intl.DateTimeFormat('en-US', { month: 'short', day: 'numeric', year: 'numeric', timeZone: 'UTC' });
const TIME = new Intl.DateTimeFormat('en-GB', { hour: '2-digit', minute: '2-digit', timeZone: 'UTC' });

export const DAY_MS = 86_400_000;

/** A deadline, to the minute → "Jan 17, 2027 · 14:00 UTC". */
export function fmtDeadline(ms: number): string {
  return `${DAY.format(ms)} · ${TIME.format(ms)} UTC`;
}
