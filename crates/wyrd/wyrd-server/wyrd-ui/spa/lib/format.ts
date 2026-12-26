// Shared presentational formatters.
//
// Wyrd's server owns canonical values (counts, milliseconds, USD, scores 0–1) and
// returns them raw on the wire so every client — CLI, MCP, agents, this UI — can
// render them its own way. Presentation is a UI concern: typed-domain components
// take the raw value and humanize it here, so the rendering stays consistent across
// the workbench without baking display strings into the API contract.

/** ms → "843ms" / "4.21s". Durations from the trace pipeline. */
export function fmtDuration(ms: number): string {
  return ms < 1000 ? `${ms}ms` : `${(ms / 1000).toFixed(2)}s`;
}

/** Integer counts → compact "12.4k" / "1.2M". Tokens, spans, runs. */
export function fmtCount(n: number): string {
  if (n < 1000) return String(n);
  if (n < 1_000_000) return `${(n / 1000).toFixed(1)}k`;
  return `${(n / 1_000_000).toFixed(1)}M`;
}

/** USD → "$0.18" / "$42.10". Spend/cost columns. */
export function fmtCost(usd: number): string {
  return `$${usd.toFixed(2)}`;
}

/**
 * An amount in its own currency → "$566.77"; under one unit it keeps up to six
 * places → "$0.003", and under a millionth every digit, so only zero reads "$0.00".
 */
export function fmtMoney(amount: string | number, currency: string): string {
  const size = Math.abs(Number(amount));
  if (size > 0 && size < 0.000_001) return fmtExact(String(amount), currency);
  const places = size < 1 ? { maximumFractionDigits: 6 } : {};
  // A decimal string is formatted without passing through a float.
  return new Intl.NumberFormat('en-US', { style: 'currency', currency, ...places }).format(amount as `${number}`);
}

/** A decimal amount in whole 10⁻²⁸ths, the finest the server holds, so two compare exactly. */
export function exactUnits(amount: string): bigint {
  const [whole, fraction = ''] = amount.split('.');
  return BigInt(whole + fraction.padEnd(28, '0'));
}

/**
 * An amount somebody set, with every digit they gave it → "$5,000.00",
 * "$0.0000004"; without a currency → "2.40".
 */
export function fmtExact(amount: string, currency?: string): string {
  const style = currency ? ({ style: 'currency', currency } as const) : { minimumFractionDigits: 2 };
  // A decimal string is formatted without passing through a float.
  return new Intl.NumberFormat('en-US', { ...style, maximumFractionDigits: 64 }).format(amount as `${number}`);
}

/** Numbers in a chart or stat: grouped, at most three fraction digits. */
const NUMBER = new Intl.NumberFormat('en-US', { maximumFractionDigits: 3 });

/** A plotted or tabulated number → "12,400.5"; a `bigint` keeps every digit. */
export function fmtNumber(value: number | bigint): string {
  return NUMBER.format(value);
}

/**
 * Parse an Arrow JSON temporal value to epoch milliseconds. A timestamp without
 * an offset is a zone-less Arrow timestamp and reads as UTC, never local time.
 */
export function parseInstant(value: unknown): number {
  if (typeof value === 'number') return value;
  const text = String(value);
  const zoned = /([zZ]|[+-]\d\d:?\d\d)$/.test(text) || !text.includes('T');
  return Date.parse(zoned ? text : `${text}Z`);
}

/** An instant for a caption or tooltip → "2026-10-20 14:05 UTC". */
export function fmtInstant(ms: number): string {
  return `${new Date(ms).toISOString().slice(0, 16).replace('T', ' ')} UTC`;
}

/** How long before `now` an instant was, as a list cell reads it → "now" / "5m ago" / "2h ago" / "12d ago"; a future instant reads "now". */
export function fmtAgo(ms: number, now = Date.now()): string {
  const minutes = Math.floor((now - ms) / 60_000);
  if (minutes < 1) return 'now';
  if (minutes < 60) return `${minutes}m ago`;
  if (minutes < 24 * 60) return `${Math.floor(minutes / 60)}h ago`;
  return `${Math.floor(minutes / (24 * 60))}d ago`;
}

/** A stored code as words → "Timed out". */
export function fmtCode(code: string): string {
  const words = code.replaceAll('_', ' ');
  return `${words.charAt(0).toUpperCase()}${words.slice(1)}`;
}

/** A stable 32-bit FNV-1a hash of `text`. It spreads values; it protects nothing. */
export function hashText(text: string): number {
  let hash = 0x811c9dc5;
  for (let at = 0; at < text.length; at += 1) hash = Math.imul(hash ^ text.charCodeAt(at), 0x01000193);
  return hash >>> 0;
}

/** A long id shortened for a list cell, keeping both ends → "01a2f7c1…4be20". */
export function fmtShortId(id: string): string {
  return id.length > 15 ? `${id.slice(0, 8)}…${id.slice(-5)}` : id;
}

/** An exact Card reference in canonical spelling → "Model/ranker@1.4.2", plus "#uid" when one is supplied. */
export function fmtCardRef(ref: { kind: string; name: string; version: string; uid?: string | null }): string {
  return `${ref.kind}/${ref.name}@${ref.version}${ref.uid ? `#${ref.uid}` : ''}`;
}

/** Stored bytes → "812 B" / "4.2 KiB" / "1.3 MiB". */
export function fmtBytes(bytes: number | bigint): string {
  const units = ['B', 'KiB', 'MiB', 'GiB', 'TiB'];
  let value = Number(bytes);
  let unit = 0;
  while (value >= 1024 && unit < units.length - 1) {
    value /= 1024;
    unit += 1;
  }
  return unit === 0 ? `${bytes} B` : `${value.toFixed(1)} ${units[unit]}`;
}

/** A string YAML reads back as itself without quotes. */
const PLAIN_YAML = /^[A-Za-z_/][\w./@+-]*(?: [\w./@+-]+)*$/;
const YAML_WORDS = /^(?:true|false|yes|no|on|off|null|y|n)$/i;

/** One YAML scalar: plain when unambiguous, else a JSON string (valid YAML double-quoted). */
function yamlScalar(value: unknown): string {
  if (value === null || value === undefined) return 'null';
  if (typeof value !== 'string') return JSON.stringify(value);
  return PLAIN_YAML.test(value) && !YAML_WORDS.test(value) ? value : JSON.stringify(value);
}

/**
 * JSON-shaped data → block YAML, keys in their returned order. Multi-line
 * strings use a literal block; every other value round-trips as YAML 1.2.
 */
export function fmtYaml(value: unknown, indent = ''): string {
  const child = `${indent}  `;
  const nested = (item: unknown) =>
    item !== null && typeof item === 'object' && Object.keys(item).length > 0;
  const inline = (item: unknown): string => {
    if (Array.isArray(item) && item.length === 0) return '[]';
    if (item !== null && typeof item === 'object' && Object.keys(item).length === 0) return '{}';
    if (typeof item === 'string' && item.includes('\n') && !/^\s/.test(item))
      return `|${item.endsWith('\n') ? '' : '-'}\n${item.replace(/\n$/, '').split('\n').map((line) => `${child}${line}`.trimEnd()).join('\n')}`;
    return yamlScalar(item);
  };
  if (Array.isArray(value)) {
    if (value.length === 0) return `${indent}[]`;
    return value
      .map((item) => (nested(item) ? `${indent}- ${fmtYaml(item, child).slice(child.length)}` : `${indent}- ${inline(item)}`))
      .join('\n');
  }
  if (value !== null && typeof value === 'object') {
    const entries = Object.entries(value).filter(([, item]) => item !== undefined);
    if (entries.length === 0) return `${indent}{}`;
    return entries
      .map(([key, item]) => {
        const label = `${indent}${yamlScalar(key)}:`;
        return nested(item) ? `${label}\n${fmtYaml(item, child)}` : `${label} ${inline(item)}`;
      })
      .join('\n');
  }
  return `${indent}${inline(value)}`;
}

/** One line of a unified comparison: unchanged, removed, added, or a count of unchanged lines left out. */
export interface DiffLine {
  kind: 'same' | 'removed' | 'added' | 'gap';
  text: string;
}

/** The most differing line pairs `diffLines` matches: about 500 lines a side. */
const DIFF_CELLS = 250_000;

/**
 * Two texts → one unified list of lines: within each change the removed
 * lines, then the added ones. An absent text has no lines. Unchanged runs
 * longer than three lines keep one line of context at each end and say how
 * many lines are left out. Lines shared at the start and end are always
 * unchanged; a differing middle too long to match line by line comes back
 * whole, removed then added.
 */
export function diffLines(from: string | undefined, to: string | undefined): DiffLine[] {
  const a = from === undefined ? [] : from.split('\n');
  const b = to === undefined ? [] : to.split('\n');
  // Lines shared at the start and end need no matching; only the middle is compared.
  let head = 0;
  while (head < a.length && head < b.length && a[head] === b[head]) head += 1;
  let tail = 0;
  while (tail < a.length - head && tail < b.length - head && a[a.length - 1 - tail] === b[b.length - 1 - tail]) tail += 1;
  const endA = a.length - tail;
  const endB = b.length - tail;
  // ponytail: quadratic longest-common-subsequence table, so a middle past the bound is not matched; switch to Myers if large texts need line matching.
  const matched = (endA - head) * (endB - head) <= DIFF_CELLS;
  const common = matched ? Array.from({ length: endA - head + 1 }, () => new Array<number>(endB - head + 1).fill(0)) : [];
  if (matched)
    for (let i = endA - 1; i >= head; i -= 1)
      for (let j = endB - 1; j >= head; j -= 1)
        common[i - head][j - head] = a[i] === b[j] ? common[i - head + 1][j - head + 1] + 1 : Math.max(common[i - head + 1][j - head], common[i - head][j - head + 1]);

  const lines: DiffLine[] = [];
  let same = a.slice(0, head);
  let removed: string[] = [];
  let added: string[] = [];
  const flushSame = () => {
    if (same.length > 3) lines.push({ kind: 'same', text: same[0] }, { kind: 'gap', text: `${same.length - 2} unchanged lines` }, { kind: 'same', text: same[same.length - 1] });
    else for (const text of same) lines.push({ kind: 'same', text });
    same = [];
  };
  const flushChange = () => {
    for (const text of removed) lines.push({ kind: 'removed', text });
    for (const text of added) lines.push({ kind: 'added', text });
    removed = [];
    added = [];
  };
  let i = head;
  let j = head;
  while (i < endA || j < endB) {
    if (matched && i < endA && j < endB && a[i] === b[j]) {
      flushChange();
      same.push(a[i]);
      i += 1;
      j += 1;
      continue;
    }
    flushSame();
    if (j >= endB || (i < endA && (!matched || common[i - head + 1][j - head] >= common[i - head][j - head + 1]))) removed.push(a[i++]);
    else added.push(b[j++]);
  }
  flushChange();
  same = same.concat(a.slice(endA));
  flushSame();
  return lines;
}

/** The first letters of a name's first two words. */
export function initials(name: string): string {
  const words = (name.split('@')[0] ?? '').split(/[\s._-]+/).filter(Boolean);
  return words.slice(0, 2).map((word) => [...word][0]).join('').toUpperCase();
}
