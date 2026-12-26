// @vitest-environment node
import { execFileSync } from 'node:child_process';
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';
import { expect, test } from 'vitest';
import { GUIDE_LANGUAGES, parseGuideSearch, type GuideLanguage } from './guide-search';
import { commands, programPath, starterFiles, steps, zip } from './starter';

const ROOT = resolve(import.meta.dirname, '../../../../../../..');
const TARGET = { origin: 'https://wyrd.acme.test', tenant: 'acme' };
const files = starterFiles(TARGET);
const languages = Object.keys(GUIDE_LANGUAGES) as GuideLanguage[];

test('every guide has its steps and commands in every language', () => {
  const titles = {
    verify: ['Run the Verifier'],
    native: ['Create a Verifier', 'Run the Verifier'],
    table: ['Create a table', 'Write one row', 'Read it back'],
    telemetry: ['Start telemetry and send a span'],
  } as const;
  const headings = { verify: 'YAML verification', native: 'Native verification', table: 'Bifrost', telemetry: 'OpenTelemetry' } as const;
  for (const lang of languages) {
    for (const program of ['verify', 'native', 'table', 'telemetry'] as const) {
      const source = files[`${lang}/${programPath(lang, program)}`]!;
      expect(steps(source).map((step) => step.title)).toEqual(titles[program]);
      for (const { code } of steps(source)) {
        expect(code).not.toMatch(/^\s|^}$|Ok\(\(\)\)/);
        expect(code.length).toBeGreaterThan(0);
      }
      const run = commands(files[`${lang}/README.md`]!, headings[program]).at(-1)!;
      expect(run).toContain(lang === 'rust' ? program : programPath(lang, program));
    }
  }
});

test('setup names this server and workspace and carries no credential', () => {
  for (const lang of languages) {
    expect(commands(files[`${lang}/README.md`]!, 'Install and sign in').slice(0, 3)).toEqual([
      'export WYRD_CONFIG_HOME="$HOME/.wyrd-starter"',
      'export WYRD_SERVER_URL=https://wyrd.acme.test',
      'export WYRD_TENANT=acme',
    ]);
  }
  expect(Object.values(files).join('\n')).not.toMatch(/wyrd\.example\.com|northstar|API_KEY|password|Bearer/i);
});

test('an origin that contains an example name reaches the commands and the ZIP unchanged', () => {
  const origin = 'https://northstar.example.org';
  const named = starterFiles({ origin, tenant: 'acme' });
  const archive = new TextDecoder().decode(zip(named));
  for (const lang of languages) {
    const readme = named[`${lang}/README.md`]!;
    expect(commands(readme, 'Install and sign in')).toEqual(
      expect.arrayContaining([`export WYRD_SERVER_URL=${origin}`, 'export WYRD_TENANT=acme']),
    );
    expect(archive).toContain(readme);
  }
});

test('the starter pins the SDK version this server ships with', () => {
  const version = /^\[workspace\.package\][^[]*?^version = "([^"]+)"/ms.exec(readFileSync(join(ROOT, 'Cargo.toml'), 'utf8'))![1];
  expect(files['python/pyproject.toml']).toContain(`"wyrd-ai[otel]==${version}"`);
  expect(files['rust/Cargo.toml']).toContain(`wyrd-ai = { version = "=${version}"`);
  expect(JSON.parse(files['typescript/package.json']!).dependencies['wyrd-ai']).toBe(version);
});

test('the ZIP opens in a standard reader with every file intact', () => {
  const dir = mkdtempSync(join(tmpdir(), 'wyrd-starter-'));
  try {
    const archive = join(dir, 'starter.zip');
    writeFileSync(archive, zip(files, new Date(2026, 11, 25, 13, 45, 30)));
    const read = 'import json,sys,zipfile; z=zipfile.ZipFile(sys.argv[1]); assert z.testzip() is None; assert {i.date_time for i in z.infolist()} == {(2026, 12, 25, 13, 45, 30)}; print(json.dumps({n: z.read(n).decode() for n in z.namelist()}))';
    const entries = JSON.parse(execFileSync('python3', ['-c', read, archive], { encoding: 'utf8' }));
    expect(entries).toEqual(Object.fromEntries(Object.entries(files).map(([path, text]) => [`wyrd-starter/${path}`, text])));
    expect(Object.keys(entries)).toHaveLength(24);
  } finally {
    rmSync(dir, { recursive: true });
  }
});

test('an unknown selection falls back to a guide that exists', () => {
  expect(parseGuideSearch({ guide: 'toString', lang: 'go', authoring: 'json' })).toEqual({ guide: 'verification', lang: 'python' });
  expect(parseGuideSearch({ guide: 'bifrost', lang: 'rust', authoring: 'yaml' })).toEqual({ guide: 'bifrost', lang: 'rust', authoring: 'yaml' });
});
