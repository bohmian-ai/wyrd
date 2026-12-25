// @vitest-environment node
/**
 * Browser dependency, single-owner HTTP transport, and generated-contract
 * boundary checks implemented with the TypeScript Compiler API.
 */
import { existsSync, readdirSync, readFileSync, statSync } from 'node:fs';
import { builtinModules } from 'node:module';
import { dirname, join, relative, resolve } from 'node:path';
import ts from 'typescript';
import { expect, test } from 'vitest';

const UI_ROOT = resolve(import.meta.dirname, '..');
const SPA_ROOT = join(UI_ROOT, 'spa');
const CONTRACTS_FILE = join(SPA_ROOT, 'generated', 'contracts.ts');
const HTTP_FILE = join(SPA_ROOT, 'lib', 'http.ts');
const PROBLEMS_FILE = join(SPA_ROOT, 'lib', 'problems.ts');

const NODE_BUILTINS = new Set([
  ...builtinModules,
  ...builtinModules.map((mod) => (mod.startsWith('node:') ? mod.slice(5) : `node:${mod}`)),
]);

const FORBIDDEN_PACKAGES = [
  'react-router',
  '@react-router/',
  'wyrd-ai',
  'wyrd-ai/',
  'wyrd-ai-ui',
  'wyrd-ai-ui/',
  '@modelcontextprotocol/ext-apps',
  'isbot',
];

const RETIRED_TREE_PATHS = [
  'app',
  'packages',
  'packages/ui',
  'react-router.config.ts',
  'scripts/emit-entry.mjs',
  'vite.spa.config.ts',
  'tsconfig.spa.json',
];

const WYRD_CODE_PATTERN = /\bWYRD_[A-Z0-9_]+\b/g;

function walkProdSpaFiles(dir: string): string[] {
  const files: string[] = [];
  for (const entry of readdirSync(dir)) {
    const full = join(dir, entry);
    if (statSync(full).isDirectory()) {
      files.push(...walkProdSpaFiles(full));
    } else if (/\.(ts|tsx)$/.test(entry) && !entry.endsWith('.test.ts') && !entry.endsWith('.test.tsx')) {
      files.push(full);
    }
  }
  return files.sort();
}

function isForbiddenSpecifier(specifier: string, fromFile: string): string | null {
  if (NODE_BUILTINS.has(specifier) || specifier.startsWith('node:')) {
    return `imports Node built-in ${JSON.stringify(specifier)}`;
  }
  if (specifier.endsWith('.node')) {
    return `imports native addon ${JSON.stringify(specifier)}`;
  }
  for (const forbidden of FORBIDDEN_PACKAGES) {
    if (forbidden.endsWith('/') ? specifier.startsWith(forbidden) : specifier === forbidden) {
      return `imports forbidden package ${JSON.stringify(specifier)}`;
    }
  }
  if (specifier.startsWith('~/') || specifier.startsWith('$lib/')) {
    return `uses retired alias ${JSON.stringify(specifier)}`;
  }
  if (specifier.startsWith('.') || specifier.startsWith('@spa/')) {
    const target = specifier.startsWith('@spa/')
      ? resolve(SPA_ROOT, specifier.slice('@spa/'.length))
      : resolve(dirname(fromFile), specifier);
    const relToUi = relative(UI_ROOT, target).replace(/\\/g, '/');
    if (
      relToUi.startsWith('tests/') ||
      relToUi === 'tests' ||
      relToUi.startsWith('app/') ||
      relToUi === 'app' ||
      relToUi.startsWith('packages/') ||
      relToUi.startsWith('..')
    ) {
      if (!relToUi.startsWith('brand/')) {
        return `reaches outside SPA production tree via ${JSON.stringify(specifier)} (${relToUi})`;
      }
    }
  }
  return null;
}

const cachedSourceFiles = new Map<string, ts.SourceFile>();

function createProgramWithOverrides(
  rootFiles: string[],
  overrides: ReadonlyMap<string, string> = new Map(),
): ts.Program {
  const options: ts.CompilerOptions = {
    target: ts.ScriptTarget.ES2022,
    module: ts.ModuleKind.ES2022,
    moduleResolution: ts.ModuleResolutionKind.Bundler,
    jsx: ts.JsxEmit.ReactJSX,
    baseUrl: UI_ROOT,
    paths: { '@spa/*': ['./spa/*'] },
    strict: true,
    noEmit: true,
    skipLibCheck: true,
  };
  const baseHost = ts.createCompilerHost(options);
  const host: ts.CompilerHost = {
    ...baseHost,
    fileExists: (fileName) => overrides.has(resolve(fileName)) || baseHost.fileExists(fileName),
    readFile: (fileName) => overrides.get(resolve(fileName)) ?? baseHost.readFile(fileName),
    getSourceFile: (fileName, languageVersion, onError, shouldCreate) => {
      const key = resolve(fileName);
      const override = overrides.get(key);
      if (override !== undefined) {
        return ts.createSourceFile(fileName, override, languageVersion, true);
      }
      const cached = cachedSourceFiles.get(key);
      if (cached) return cached;
      const loaded = baseHost.getSourceFile(fileName, languageVersion, onError, shouldCreate);
      if (loaded) cachedSourceFiles.set(key, loaded);
      return loaded;
    },
  };
  return ts.createProgram([...new Set([...rootFiles, ...overrides.keys()])], options, host);
}

function collectGeneratedMetadata(program: ts.Program): {
  typeNames: Set<string>;
  errorCodes: Set<string>;
} {
  const source = program.getSourceFile(CONTRACTS_FILE);
  if (!source) throw new Error(`Missing generated contracts file: ${CONTRACTS_FILE}`);
  const typeNames = new Set<string>();
  const errorCodes = new Set<string>();

  for (const stmt of source.statements) {
    const exported =
      ts.canHaveModifiers(stmt) &&
      ts.getModifiers(stmt)?.some((m) => m.kind === ts.SyntaxKind.ExportKeyword);
    if (!exported) continue;
    if (ts.isInterfaceDeclaration(stmt) || ts.isTypeAliasDeclaration(stmt)) {
      typeNames.add(stmt.name.text);
      if (ts.isTypeAliasDeclaration(stmt) && stmt.name.text === 'WyrdErrorCode') {
        const visit = (node: ts.Node) => {
          if (ts.isLiteralTypeNode(node) && ts.isStringLiteral(node.literal)) {
            errorCodes.add(node.literal.text);
          }
          ts.forEachChild(node, visit);
        };
        visit(stmt.type);
      }
    }
  }
  return { typeNames, errorCodes };
}

function isGeneratedOrPrimitiveType(
  checker: ts.TypeChecker,
  type: ts.Type,
  seen: Set<ts.Type> = new Set(),
): boolean {
  if (seen.has(type)) return true;
  seen.add(type);
  const flags = type.flags;
  if (
    (flags &
      (ts.TypeFlags.Void |
        ts.TypeFlags.Undefined |
        ts.TypeFlags.Null |
        ts.TypeFlags.StringLike |
        ts.TypeFlags.NumberLike |
        ts.TypeFlags.BooleanLike |
        ts.TypeFlags.Never)) !==
    0
  ) {
    return true;
  }
  const aliasDecl = type.aliasSymbol?.declarations?.[0];
  if (aliasDecl && resolve(aliasDecl.getSourceFile().fileName) === CONTRACTS_FILE) {
    return true;
  }
  const symbolDecl = type.getSymbol()?.declarations?.[0];
  if (symbolDecl && resolve(symbolDecl.getSourceFile().fileName) === CONTRACTS_FILE) {
    return true;
  }
  if (type.isUnion()) {
    return type.types.every((member) => isGeneratedOrPrimitiveType(checker, member, seen));
  }
  if (checker.isArrayType(type) || checker.isTupleType(type)) {
    const typeArgs = checker.getTypeArguments(type as ts.TypeReference);
    return typeArgs.every((arg) => isGeneratedOrPrimitiveType(checker, arg, seen));
  }
  return false;
}

function isAbortSignalType(type: ts.Type): boolean {
  const sym = type.getSymbol();
  if (sym?.name === 'AbortSignal') return true;
  if (type.isUnion()) {
    return type.types.every(
      (member) => (member.flags & ts.TypeFlags.Undefined) !== 0 || isAbortSignalType(member),
    );
  }
  return false;
}

function analyzeSpaBoundaries(
  rootFiles: string[],
  overrides: ReadonlyMap<string, string> = new Map(),
): string[] {
  const program = createProgramWithOverrides(rootFiles, overrides);
  const checker = program.getTypeChecker();
  const { typeNames: generatedTypes, errorCodes } = collectGeneratedMetadata(program);
  const violations: string[] = [];

  // 1. Generated file must be completely self-contained (zero static, dynamic, or require imports).
  const contractsSource = program.getSourceFile(CONTRACTS_FILE);
  if (!contractsSource) {
    violations.push('generated/contracts.ts is missing from TypeScript program');
  } else {
    const visitContracts = (node: ts.Node) => {
      if (ts.isImportDeclaration(node) || (ts.isExportDeclaration(node) && node.moduleSpecifier)) {
        violations.push('generated/contracts.ts must not contain imports or re-exports');
      }
      if (ts.isCallExpression(node) && node.arguments.length >= 1) {
        const firstArg = node.arguments[0];
        if (node.expression.kind === ts.SyntaxKind.ImportKeyword && ts.isStringLiteralLike(firstArg)) {
          violations.push(`generated/contracts.ts must not dynamically import ${firstArg.text}`);
        }
        if (
          ts.isIdentifier(node.expression) &&
          node.expression.text === 'require' &&
          ts.isStringLiteralLike(firstArg)
        ) {
          violations.push(`generated/contracts.ts must not require ${firstArg.text}`);
        }
      }
      ts.forEachChild(node, visitContracts);
    };
    visitContracts(contractsSource);
  }

  // A probe is judged by its own file: the unmodified tree has its own test, and
  // a violation elsewhere must not satisfy a probe.
  for (const file of overrides.size > 0 ? overrides.keys() : rootFiles) {
    const abs = resolve(file);
    if (abs === CONTRACTS_FILE) continue;
    const source = program.getSourceFile(abs);
    if (!source) continue;
    const rel = relative(UI_ROOT, abs).replace(/\\/g, '/');

    const checkSpecifier = (spec: string) => {
      const problem = isForbiddenSpecifier(spec, abs);
      if (problem) violations.push(`${rel}: ${problem}`);
    };

    const visit = (node: ts.Node) => {
      // Static import / re-export.
      if (
        (ts.isImportDeclaration(node) || ts.isExportDeclaration(node)) &&
        node.moduleSpecifier &&
        ts.isStringLiteral(node.moduleSpecifier)
      ) {
        checkSpecifier(node.moduleSpecifier.text);
      }

      // Dynamic import(...) and literal require(...).
      if (ts.isCallExpression(node) && node.arguments.length >= 1) {
        const firstArg = node.arguments[0];
        if (
          node.expression.kind === ts.SyntaxKind.ImportKeyword &&
          ts.isStringLiteralLike(firstArg)
        ) {
          checkSpecifier(firstArg.text);
        }
        if (
          ts.isIdentifier(node.expression) &&
          node.expression.text === 'require' &&
          ts.isStringLiteralLike(firstArg)
        ) {
          checkSpecifier(firstArg.text);
        }
      }

      // Local declaration colliding with a generated wire type name.
      if (ts.isInterfaceDeclaration(node) || ts.isTypeAliasDeclaration(node)) {
        if (generatedTypes.has(node.name.text)) {
          violations.push(`${rel}: redeclares generated wire type ${node.name.text}`);
        }
      }

      // Unknown WYRD_* error-code literal.
      if (ts.isStringLiteralLike(node) || ts.isNoSubstitutionTemplateLiteral(node)) {
        const matches = node.text.match(WYRD_CODE_PATTERN) ?? [];
        for (const code of matches) {
          if (!errorCodes.has(code)) {
            violations.push(`${rel}: unknown Wyrd error code literal ${code}`);
          }
        }
      }

      // Independent fetch(...) (bare, window/globalThis/self property, or bracket) or .json() outside spa/lib/http.ts.
      if (abs !== HTTP_FILE && ts.isCallExpression(node)) {
        const expr = node.expression;
        const isBareFetch = ts.isIdentifier(expr) && expr.text === 'fetch';
        const isGlobalFetchProp =
          ts.isPropertyAccessExpression(expr) &&
          expr.name.text === 'fetch' &&
          ts.isIdentifier(expr.expression) &&
          (expr.expression.text === 'window' ||
            expr.expression.text === 'globalThis' ||
            expr.expression.text === 'self');
        const isGlobalFetchElem =
          ts.isElementAccessExpression(expr) &&
          ts.isStringLiteralLike(expr.argumentExpression) &&
          expr.argumentExpression.text === 'fetch' &&
          ts.isIdentifier(expr.expression) &&
          (expr.expression.text === 'window' ||
            expr.expression.text === 'globalThis' ||
            expr.expression.text === 'self');
        if (isBareFetch || isGlobalFetchProp || isGlobalFetchElem) {
          violations.push(`${rel}: calls fetch() outside spa/lib/http.ts`);
        }
        if (ts.isPropertyAccessExpression(expr) && expr.name.text === 'json') {
          violations.push(`${rel}: calls .json() outside spa/lib/http.ts`);
        }
        if (ts.isPropertyAccessExpression(expr) && expr.name.text === 'text') {
          const recvType = checker.getTypeAtLocation(expr.expression);
          const constituents = recvType.isUnion() ? recvType.types : [recvType];
          const isResponse = constituents.some(
            (t) => t.getSymbol()?.name === 'Response' || checker.typeToString(t) === 'Response',
          );
          if (isResponse) {
            violations.push(`${rel}: reads Response.text() outside spa/lib/http.ts`);
          }
        }
        if (
          ts.isPropertyAccessExpression(expr) &&
          expr.name.text === 'parse' &&
          ts.isIdentifier(expr.expression) &&
          expr.expression.text === 'JSON'
        ) {
          let readsResponseText = false;
          const scanArg = (n: ts.Node) => {
            if (
              ts.isCallExpression(n) &&
              ts.isPropertyAccessExpression(n.expression) &&
              n.expression.name.text === 'text'
            ) {
              readsResponseText = true;
            }
            ts.forEachChild(n, scanArg);
          };
          for (const arg of node.arguments) scanArg(arg);
          if (readsResponseText) {
            violations.push(`${rel}: decodes Response.text() via JSON.parse outside spa/lib/http.ts`);
          }
        }
      }

      // Response casts to generated wire types outside spa/lib/http.ts.
      if (abs !== HTTP_FILE && ts.isAsExpression(node)) {
        const targetType = checker.getTypeFromTypeNode(node.type);
        const decl =
          targetType.aliasSymbol?.declarations?.[0] ?? targetType.getSymbol()?.declarations?.[0];
        if (
          decl &&
          resolve(decl.getSourceFile().fileName) === CONTRACTS_FILE &&
          targetType.aliasSymbol?.name !== 'WyrdErrorCode'
        ) {
          violations.push(
            `${rel}: casts value to generated wire type ${checker.typeToString(targetType)} outside spa/lib/http.ts`,
          );
        }
      }

      // Fabricating a WyrdProblem object literal outside spa/lib/problems.ts.
      if (abs !== PROBLEMS_FILE && ts.isObjectLiteralExpression(node)) {
        const contextual = checker.getContextualType(node);
        const name = contextual?.aliasSymbol?.name ?? contextual?.getSymbol()?.name;
        if (name === 'WyrdProblem') {
          violations.push(`${rel}: fabricates WyrdProblem literal outside spa/lib/problems.ts`);
        }
      }

      ts.forEachChild(node, visit);
    };

    visit(source);

    // Audit every resolved callable export of spa/lib/http.ts (covers `export function`,
    // `export const`, `export { fn }`, `export { fn as alias }`, and `export default`).
    if (abs === HTTP_FILE) {
      const moduleSymbol = checker.getSymbolAtLocation(source);
      for (const exp of moduleSymbol ? checker.getExportsOfModule(moduleSymbol) : []) {
        const target =
          exp.flags & ts.SymbolFlags.Alias ? checker.getAliasedSymbol(exp) : exp;
        const decl = target.valueDeclaration ?? target.declarations?.[0];
        if (!decl) continue;
        const type = checker.getTypeOfSymbolAtLocation(target, decl);
        for (const sig of checker.getSignaturesOfType(type, ts.SignatureKind.Call)) {
          const typeParams = sig.getTypeParameters();
          if (typeParams && typeParams.length > 0) {
            violations.push(
              `${rel}: exported HTTP function ${exp.name} must not have unrestricted generic type parameters`,
            );
          }
          const ret = checker.getAwaitedType(sig.getReturnType());
          if (!ret || !isGeneratedOrPrimitiveType(checker, ret)) {
            violations.push(
              `${rel}: exported HTTP function ${exp.name} returns non-generated wire type ${ret ? checker.typeToString(ret) : 'unknown'}`,
            );
          }
          for (const param of sig.getParameters()) {
            const paramType = checker.getTypeOfSymbolAtLocation(param, decl);
            if (
              !isAbortSignalType(paramType) &&
              !isGeneratedOrPrimitiveType(checker, paramType)
            ) {
              violations.push(
                `${rel}: exported HTTP function ${exp.name} parameter ${param.name} uses non-generated wire type ${checker.typeToString(paramType)}`,
              );
            }
          }
        }
      }
    }
  }

  return violations;
}

test('SPA production tree obeys all dependency, generated-contract, and single-HTTP-owner boundaries', () => {
  const prodFiles = walkProdSpaFiles(SPA_ROOT);
  expect(prodFiles.length).toBeGreaterThan(20);
  const violations = analyzeSpaBoundaries(prodFiles);
  expect(violations).toEqual([]);
}, 30_000);

test('retired application trees, workspace package, and forbidden manifest dependencies remain absent', () => {
  for (const retired of RETIRED_TREE_PATHS) {
    expect(existsSync(join(UI_ROOT, retired)), `${retired} must not exist`).toBe(false);
  }
  const workspaceCfgPath = join(UI_ROOT, 'pnpm-workspace.yaml');
  if (existsSync(workspaceCfgPath)) {
    const workspaceCfg = readFileSync(workspaceCfgPath, 'utf8');
    expect(workspaceCfg, 'pnpm-workspace.yaml must not declare workspace packages').not.toMatch(/^\s*packages\s*:/m);
  }

  const pkg = JSON.parse(readFileSync(join(UI_ROOT, 'package.json'), 'utf8')) as {
    private?: boolean;
    scripts?: Record<string, string>;
    dependencies?: Record<string, string>;
    devDependencies?: Record<string, string>;
  };
  expect(pkg.private).toBe(true);
  expect(pkg.scripts?.start).toBeUndefined();
  expect(pkg.scripts?.package).toBeUndefined();
  expect(pkg.scripts?.['build:spa']).toBeUndefined();
  expect(pkg.scripts?.['check:spa']).toBeUndefined();
  expect(pkg.scripts?.build).toBe('vite build');

  const allDeps = { ...pkg.dependencies, ...pkg.devDependencies };
  for (const name of Object.keys(allDeps)) {
    expect(
      FORBIDDEN_PACKAGES.some((p) => (p.endsWith('/') ? name.startsWith(p) : name === p)),
      `forbidden dependency ${name} present in package.json`,
    ).toBe(false);
  }
});

test('boundary analyzer failing controls catch every prohibited violation', () => {
  const prodFiles = walkProdSpaFiles(SPA_ROOT);
  const probeRoute = join(SPA_ROOT, 'routes', 'tenant', '__probe__.ts');

  const expectViolation = (file: string, code: string, match: RegExp) => {
    const violations = analyzeSpaBoundaries(prodFiles, new Map([[file, code]]));
    expect(violations.join('\n'), `expected violation matching ${match}`).toMatch(match);
  };

  expectViolation(probeRoute, "import { WyrdClient } from 'wyrd-ai';\nexport const x = WyrdClient;", /wyrd-ai/);
  expectViolation(probeRoute, "export { WyrdClient } from 'wyrd-ai';\n", /wyrd-ai/);
  expectViolation(probeRoute, "export const dyn = () => import('wyrd-ai');\n", /wyrd-ai/);
  expectViolation(probeRoute, "export const req = () => require('node:fs');\n", /Node built-in/);
  expectViolation(probeRoute, "import { nodeExecutor } from 'wyrd-ai-ui/node';\nexport const x = nodeExecutor;", /wyrd-ai-ui/);
  expectViolation(probeRoute, "import { readFileSync } from 'node:fs';\nexport const x = readFileSync;", /Node built-in/);
  expectViolation(probeRoute, "import { Link } from 'react-router';\nexport const x = Link;", /react-router/);
  expectViolation(probeRoute, "import { submitPasswordLogin } from '../../../tests/support/browser';\nexport const x = submitPasswordLogin;", /outside SPA/);
  expectViolation(probeRoute, "export interface BrowserSessionView { tenant: string }\n", /redeclares generated wire type BrowserSessionView/);
  expectViolation(probeRoute, "export const bad = 'WYRD_INVENTED_403_BOGUS';\n", /unknown Wyrd error code literal WYRD_INVENTED_403_BOGUS/);
  expectViolation(probeRoute, "export async function leak() { return (await fetch('/x')).json(); }\n", /calls fetch\(\) outside/);
  expectViolation(probeRoute, "export async function winLeak() { return window.fetch('/x'); }\n", /calls fetch\(\) outside/);
  expectViolation(probeRoute, "export async function globalLeak() { return globalThis.fetch('/x'); }\n", /calls fetch\(\) outside/);
  expectViolation(probeRoute, "export async function decodeLeak(r: Response) { return r.json(); }\n", /calls \.json\(\) outside/);
  expectViolation(
    probeRoute,
    "export async function textDecodeLeak(r: Response) { return JSON.parse(await r.text()); }\n",
    /Response\.text\(\) outside/,
  );
  expectViolation(
    HTTP_FILE,
    readFileSync(HTTP_FILE, 'utf8') + '\nasync function raw<T>(p: string): Promise<T> { return (await fetch(p)).json(); }\nexport { raw };\n',
    /unrestricted generic type parameters/,
  );
  expectViolation(
    probeRoute,
    "import type { BrowserSessionView } from '@spa/generated/contracts';\nexport const cast = (v: unknown) => v as BrowserSessionView;\n",
    /casts value to generated wire type/,
  );
  expectViolation(
    probeRoute,
    "import type { WyrdProblem } from '@spa/generated/contracts';\nexport const fake: WyrdProblem = { type: 'about:blank', title: 'x', status: 500, detail: '', code: 'WYRD_SPEC_500_INTERNAL', details: null, remediation: '' };\n",
    /fabricates WyrdProblem literal/,
  );
  expectViolation(
    HTTP_FILE,
    readFileSync(HTTP_FILE, 'utf8') + '\nexport async function raw<T>(p: string): Promise<T> { return (await fetch(p)).json(); }\n',
    /unrestricted generic type parameters/,
  );
  expectViolation(
    HTTP_FILE,
    readFileSync(HTTP_FILE, 'utf8') + '\nexport const rawArrow = async <T>(p: string): Promise<T> => (await fetch(p)).json();\n',
    /unrestricted generic type parameters/,
  );
  expectViolation(
    HTTP_FILE,
    readFileSync(HTTP_FILE, 'utf8') + '\ntype RenamedSession = { readonly tenant: string };\nexport async function badWire(body: RenamedSession): Promise<RenamedSession> { return body; }\n',
    /non-generated wire type/,
  );
  expectViolation(
    CONTRACTS_FILE,
    readFileSync(CONTRACTS_FILE, 'utf8') + "\nexport const leak = () => import('node:fs');\n",
    /must not dynamically import node:fs/,
  );
}, 30_000);
