import { cp, lstat, mkdtemp, readFile, readdir, rm, writeFile } from "node:fs/promises";
import { join, resolve } from "node:path";
import { tmpdir } from "node:os";
import { execFile } from "node:child_process";
import { createRequire } from "node:module";
import { promisify } from "node:util";
import { fileURLToPath } from "node:url";

const exec = promisify(execFile);
const repository = resolve(fileURLToPath(new URL("..", import.meta.url)));
const sdkDir = join(repository, "sdks", "wyrd-sdk-ts", "wyrd");
const target = `${process.platform}-${process.arch}`;
const targetPackage = {
  "darwin-arm64": "darwin-arm64",
  "linux-arm64": "linux-arm64-gnu",
  "linux-x64": "linux-x64-gnu",
}[target];

if (targetPackage === undefined) {
  throw new Error(`unsupported current host for package smoke test: ${target}`);
}

const binary = `wyrd.${targetPackage}.node`;
const sourceBinary = join(sdkDir, binary);
const platformDir = join(repository, "sdks", "wyrd-sdk-ts", `wyrd-${targetPackage}`);
const platformManifest = JSON.parse(
  await readFile(join(platformDir, "package.json"), "utf8"),
);

function collectStrings(value, strings = []) {
  if (typeof value === "string") {
    strings.push(value);
  } else if (Array.isArray(value)) {
    for (const item of value) collectStrings(item, strings);
  } else if (value !== null && typeof value === "object") {
    for (const item of Object.values(value)) collectStrings(item, strings);
  }
  return strings;
}

function assertPublishedPaths(manifest, label) {
  for (const path of collectStrings(manifest)) {
    if (
      /(?:^|[\\/])src(?:[\\/]|$)/.test(path) ||
      path.includes("workspace:") ||
      path.includes("link:") ||
      (path.endsWith(".ts") && !path.endsWith(".d.ts"))
    ) {
      throw new Error(`${label} contains an unpublished source path: ${path}`);
    }
  }
}

function assertNoWorkspaceMetadata(manifest, label) {
  const serialized = JSON.stringify(manifest);
  if (/workspace:|link:|^file:|"resolved"\s*:\s*"(?:workspace|link|file):/.test(serialized)) {
    throw new Error(`${label} contains workspace/link/file resolution metadata`);
  }
}

function assertArchiveInventory(packResult, label, allowedPaths) {
  const paths = packResult.files.map(({ path }) => path).sort();
  const allowed = [...allowedPaths].sort();
  if (JSON.stringify(paths) !== JSON.stringify(allowed)) {
    throw new Error(`${label} inventory mismatch: ${paths.join(", ")}`);
  }
  for (const path of paths) {
    if (path.includes("src/") || path.endsWith(".ts") && !path.endsWith(".d.ts") && !path.endsWith(".d.cts")) {
      throw new Error(`${label} contains source TypeScript: ${path}`);
    }
  }
}

async function walkFiles(root) {
  const files = [];
  async function visit(directory, relative = "") {
    for (const entry of await readdir(directory, { withFileTypes: true })) {
      const child = join(directory, entry.name);
      const childRelative = relative === "" ? entry.name : join(relative, entry.name);
      const stats = await lstat(child);
      if (stats.isSymbolicLink()) throw new Error(`installed package contains symlink: ${childRelative}`);
      if (entry.isDirectory()) await visit(child, childRelative);
      else files.push(childRelative.replaceAll("\\", "/"));
    }
  }
  await visit(root);
  return files.sort();
}

const rootAllowed = new Set([
  "README.md",
  "dist/browser.d.ts",
  "dist/browser.js",
  "dist/card-types.d.ts",
  "dist/card-types.js",
  "dist/cli.d.ts",
  "dist/cli.js",
  "dist/definitions.d.ts",
  "dist/definitions.js",
  "dist/error-codes.d.ts",
  "dist/error-codes.js",
  "dist/index.d.ts",
  "dist/index.js",
  "dist/native.d.ts",
  "dist/native.js",
  "dist/otel.d.ts",
  "dist/otel.js",
  "index.cjs",
  "index.d.cts",
  "index.d.ts",
  "package.json",
]);
const addonAllowed = new Set(["package.json", binary]);

// A bench build exports the benchmark recorder and holds its registry,
// whose histogram setup message no other code carries.
if ((await readFile(sourceBinary)).includes("constant duration histogram bounds are valid")) {
  throw new Error(`${binary} holds the benchmark registry: rebuild it with mise run ts:build`);
}

assertPublishedPaths(platformManifest, "platform addon manifest");
assertNoWorkspaceMetadata(platformManifest, "platform addon manifest");
const staging = await mkdtemp(join(tmpdir(), "wyrd-ts-pack-"));
const platformStaging = join(staging, "platform");

try {
  await cp(platformDir, platformStaging, { recursive: true });
  await cp(sourceBinary, join(platformStaging, binary));
  const { stdout: sdkPackOutput } = await exec("npm", ["pack", "--json", "--pack-destination", staging], {
    cwd: sdkDir,
  });
  const sdkPack = JSON.parse(sdkPackOutput)[0];
  assertArchiveInventory(sdkPack, "SDK tarball", rootAllowed);
  const sdkTarball = join(staging, sdkPack.filename);
  const { stdout: addonPackOutput } = await exec("npm", ["pack", "--json", "--pack-destination", staging], {
    cwd: platformStaging,
  });
  const addonPack = JSON.parse(addonPackOutput)[0];
  assertArchiveInventory(addonPack, "addon tarball", addonAllowed);
  const addonTarball = join(staging, addonPack.filename);

  await writeFile(
    join(staging, "package.json"),
    JSON.stringify({ type: "module", private: true }, null, 2),
  );
  await exec("npm", [
    "install",
    "--ignore-scripts",
    "--no-audit",
    "--no-fund",
    "--package-lock=false",
    sdkTarball,
    addonTarball,
  ], { cwd: staging });

  const { stdout: importOutput } = await exec(
    process.execPath,
    ["--input-type=module", "-e", `
      import { Bifrost, TableConfig, WyrdAgentsTraceProcessor, verify } from "wyrd-ai";
      if (typeof Bifrost.connect !== "function") throw new Error("Bifrost facade missing");
      if (typeof TableConfig !== "function") throw new Error("TableConfig missing");
      if (new verify.Service("app", { version: "1.0.0" }).cardRef()?.version !== "1.0.0") throw new Error("verify definitions missing");
      if (new verify.Service("app").cardRef() !== undefined) throw new Error("an unversioned Card has a reference");
      await import("wyrd-ai/authoring").then(
        () => { throw new Error("wyrd-ai/authoring still resolves"); },
        (error) => { if (error?.code !== "ERR_PACKAGE_PATH_NOT_EXPORTED") throw error; },
      );
      // The clean project installs no optional peer, so this proves the Agents SDK is optional.
      await new WyrdAgentsTraceProcessor().onTraceStart({ traceId: "trace_1", name: "workflow" });
      const { createRequire } = await import("node:module");
      const addon = createRequire(import.meta.url)("wyrd-ai-${targetPackage}");
      if ("benchmarkSnapshot" in addon || "benchmarkInstall" in addon) throw new Error("the addon exports the benchmark recorder");
      const resolved = import.meta.resolve("wyrd-ai");
      if (resolved.includes(".ts")) throw new Error("published export resolves to TypeScript: " + resolved);
      console.log(resolved);
    `],
    { cwd: staging },
  );

  // Type-check a consumer of the root APIs against the published declarations,
  // still without optional peers, so no declaration requires one.
  await writeFile(
    join(staging, "consumer.ts"),
    `import { Bifrost, TableConfig, WyrdAgentsTraceProcessor, WyrdClient, WyrdState } from "wyrd-ai";
export const processor = new WyrdAgentsTraceProcessor();
export type Root = [Bifrost, TableConfig, WyrdClient, WyrdState];
import { verify } from "wyrd-ai";
const { Component, Service, Verifier } = verify;
export const service: verify.Service = new Service("app", { version: "1.0.0" }).addComponent(new Component("judge", new Verifier("v")));
`,
  );
  const tsc = createRequire(join(sdkDir, "package.json")).resolve("typescript/bin/tsc");
  await exec(process.execPath, [
    tsc, "--noEmit", "--strict", "--skipLibCheck", "false", "--module", "nodenext",
    "--moduleResolution", "nodenext", "--target", "es2023", "consumer.ts",
  ], { cwd: staging }).catch((error) => {
    throw new Error(`clean consumer does not type-check:\n${error.stdout}`);
  });

  const installedManifest = JSON.parse(
    await readFile(join(staging, "node_modules", "wyrd-ai", "package.json"), "utf8"),
  );
  assertPublishedPaths(installedManifest, "installed SDK manifest");
  assertNoWorkspaceMetadata(installedManifest, "installed SDK manifest");
  const installedSdkFiles = await walkFiles(join(staging, "node_modules", "wyrd-ai"));
  if (JSON.stringify(installedSdkFiles) !== JSON.stringify([...rootAllowed].sort())) {
    throw new Error(`installed SDK inventory mismatch: ${installedSdkFiles.join(", ")}`);
  }
  const installedAddonRoot = join(staging, "node_modules", `wyrd-ai-${targetPackage}`);
  const installedAddonManifest = JSON.parse(await readFile(join(installedAddonRoot, "package.json"), "utf8"));
  assertNoWorkspaceMetadata(installedAddonManifest, "installed addon manifest");
  const installedAddonFiles = await walkFiles(installedAddonRoot);
  if (JSON.stringify(installedAddonFiles) !== JSON.stringify([...addonAllowed].sort())) {
    throw new Error(`installed addon inventory mismatch: ${installedAddonFiles.join(", ")}`);
  }
  if (!importOutput.includes("dist/index.js")) {
    throw new Error(`installed SDK did not resolve to compiled facade: ${importOutput}`);
  }
  if (platformManifest.main.endsWith(".ts")) {
    throw new Error("platform addon manifest points at TypeScript");
  }
  console.log(`packed wyrd-ai with ${platformManifest.name} and imported compiled facade`);
  if (process.argv.length > 2) {
    const { stdout, stderr } = await exec(process.argv[2], process.argv.slice(3), {
      cwd: repository,
      env: { ...process.env, WYRD_TEST_INSTALLED_CLI: join(staging, "node_modules", ".bin", "wyrd") },
    });
    process.stdout.write(stdout);
    process.stderr.write(stderr);
  }
} finally {
  await rm(staging, { recursive: true, force: true });
}
