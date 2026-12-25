/**
 * The quickstart files, bundled from the runnable `examples/`. Snippets, full
 * files, commands and the starter ZIP all come from here, so what a reader
 * copies is what the quickstart journeys run.
 */
import type { GuideLanguage } from './guide-search';

/** The server and workspace the READMEs name until this console fills in its own. */
const EXAMPLE_SERVER = 'https://wyrd.example.com';
const EXAMPLE = /https:\/\/wyrd\.example\.com|northstar/g;

const QUICKSTARTS = import.meta.glob<string>(
  [
    '../../../../../../../examples/quickstarts/*/{README.md,pyproject.toml,package.json,Cargo.toml}',
    '../../../../../../../examples/quickstarts/{python/*.py,typescript/*.ts,rust/src/bin/*.rs}',
  ],
  { query: '?raw', import: 'default', eager: true },
);
/** Every language runs the same Card files. */
const CARDS = import.meta.glob<string>('../../../../../../../examples/setup-check/*.yaml', {
  query: '?raw',
  import: 'default',
  eager: true,
});

export type Program = 'verify' | 'native' | 'table' | 'telemetry';

export interface Target {
  readonly origin: string;
  readonly tenant: string;
}

/** Every starter file by its path in the ZIP (`python/verify.py`), naming `target` as the server and workspace. */
export function starterFiles({ origin, tenant }: Target): Record<string, string> {
  const files: Record<string, string> = {};
  for (const [source, text] of Object.entries(QUICKSTARTS)) {
    const path = source.split('/quickstarts/')[1]!;
    files[path] = path.endsWith('README.md')
      ? // One pass, so an origin that contains the example workspace's name stays intact.
        text.replace(EXAMPLE, (example) => (example === EXAMPLE_SERVER ? origin : tenant))
      : text;
  }
  for (const [source, text] of Object.entries(CARDS)) {
    const name = source.split('/').at(-1)!;
    for (const lang of ['python', 'typescript', 'rust']) files[`${lang}/${name}`] = text;
  }
  return files;
}

/** Where a language keeps a program, relative to its own directory. */
export function programPath(lang: GuideLanguage, program: Program): string {
  if (lang === 'rust') return `src/bin/${program}.rs`;
  return `${program}.${lang === 'python' ? 'py' : 'ts'}`;
}

/** The shell lines a README publishes under `heading`. */
export function commands(readme: string, heading: string): string[] {
  const section = readme.split(/^## /m).find((part) => part.startsWith(`${heading}\n`));
  const block = section?.match(/^```sh\n([\s\S]*?)\n```$/m)?.[1];
  if (!block) throw new Error(`the README has no commands under ${heading}`);
  return block.split('\n');
}

export interface GuideStep {
  readonly title: string;
  readonly code: string;
}

/** The steps a program marks with `# 1. Title` or `// 1. Title`, without its imports or Rust's closing `Ok(())`. */
export function steps(source: string): GuideStep[] {
  const [, ...parts] = source.split(/^ *(?:#|\/\/) \d+\. (.+)\n/m);
  const found: GuideStep[] = [];
  for (let at = 0; at < parts.length; at += 2) {
    const body = parts[at + 1]!.replace(/\n *Ok\(\(\)\)\n\}\n$/, '\n').trimEnd();
    const indent = body.match(/^ */)![0];
    found.push({ title: parts[at]!, code: body.replaceAll(new RegExp(`^${indent}`, 'gm'), '') });
  }
  return found;
}

function crc32(bytes: Uint8Array): number {
  let crc = ~0;
  for (const byte of bytes) {
    crc ^= byte;
    for (let bit = 0; bit < 8; bit++) crc = (crc >>> 1) ^ (0xedb88320 & -(crc & 1));
  }
  return ~crc >>> 0;
}

/**
 * An uncompressed ZIP of `files` under one `wyrd-starter/` directory, dated `at`.
 * Paths must be ASCII. The date matters: Cargo rebuilds a file extracted over an
 * edited one only when the new file is newer than the last build.
 */
export function zip(files: Record<string, string>, at = new Date()): Uint8Array<ArrayBuffer> {
  const encoder = new TextEncoder();
  const local: number[][] = [];
  const central: number[][] = [];
  const u16 = (value: number) => [value & 0xff, (value >>> 8) & 0xff];
  const u32 = (value: number) => [...u16(value & 0xffff), ...u16(value >>> 16)];
  const time = (at.getHours() << 11) | (at.getMinutes() << 5) | (at.getSeconds() >> 1);
  const date = ((at.getFullYear() - 1980) << 9) | ((at.getMonth() + 1) << 5) | at.getDate();
  let offset = 0;
  for (const [path, text] of Object.entries(files)) {
    const name = encoder.encode(`wyrd-starter/${path}`);
    const data = encoder.encode(text);
    // Version 2.0, no flags, stored.
    const header = [...u16(20), ...u16(0), ...u16(0), ...u16(time), ...u16(date), ...u32(crc32(data)), ...u32(data.length), ...u32(data.length), ...u16(name.length), ...u16(0)];
    const entry = [...u32(0x04034b50), ...header, ...name, ...data];
    local.push(entry);
    central.push([...u32(0x02014b50), ...u16(20), ...header, ...u16(0), ...u16(0), ...u16(0), ...u32(0), ...u32(offset), ...name]);
    offset += entry.length;
  }
  const directory = central.flat();
  const count = u16(central.length);
  const end = [...u32(0x06054b50), ...u16(0), ...u16(0), ...count, ...count, ...u32(directory.length), ...u32(offset), ...u16(0)];
  return new Uint8Array([...local.flat(), ...directory, ...end]);
}
