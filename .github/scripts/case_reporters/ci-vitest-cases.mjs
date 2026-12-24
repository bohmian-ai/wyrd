// Vitest reporter that appends collected cases and outcomes to $WYRD_CI_CASES_FILE.
//
// Each Vitest configuration adds it with `ciCases()`. It writes as Vitest goes, so
// a killed run still shows which collected cases were never reached, and which
// test files had not been loaded.
import { appendFileSync } from 'node:fs';
import { relative } from 'node:path';
import { fileURLToPath } from 'node:url';

const REPOSITORY = fileURLToPath(new URL('../../..', import.meta.url));
// Stands for a file until its cases are known, and for one that failed to load.
const FILE_CASE = '<collection>';

class CiCases {
  onInit(vitest) {
    this.config = vitest.config;
  }

  write(moduleId, cases) {
    const target = relative(this.config.root, moduleId);
    const lines = cases.map(([name, outcome]) =>
      JSON.stringify({
        type: 'case',
        surface: target.endsWith('.integration.test.ts') ? 'browser' : 'vitest',
        package: relative(REPOSITORY, this.config.root),
        target,
        name,
        outcome,
      }),
    );
    try {
      // One write, because parallel tasks of a lane share the file.
      appendFileSync(process.env.WYRD_CI_CASES_FILE, lines.map((line) => `${line}\n`).join(''));
    } catch (error) {
      // Recording must never fail the tests; a lost case reads as unreached.
      console.error(`case not recorded: ${error}`);
    }
  }

  // Vitest reports a case that `-t` leaves out as skipped, but it was never selected.
  selected(test) {
    let name = test.name;
    for (let suite = test.parent; suite.type === 'suite'; suite = suite.parent) name = `${suite.name} ${name}`;
    return !this.config.testNamePattern || this.config.testNamePattern.test(name);
  }

  onTestRunStart(specifications) {
    for (const { moduleId } of specifications) this.write(moduleId, [[FILE_CASE, 'collected']]);
  }

  onTestModuleCollected(module) {
    const cases = [...module.children.allTests()].filter((test) => this.selected(test));
    this.write(module.moduleId, [...cases.map((test) => [test.fullName, 'collected']), [FILE_CASE, 'passed']]);
  }

  onTestCaseResult(test) {
    const { state } = test.result();
    if (state !== 'pending' && this.selected(test)) this.write(test.module.moduleId, [[test.fullName, state]]);
  }

  onTestRunEnd(modules) {
    for (const module of modules) if (module.errors().length) this.write(module.moduleId, [[FILE_CASE, 'failed']]);
  }
}

/** Vite plugin that adds the reporter in a CI lane (ci_cases.py) and does nothing elsewhere. */
export function ciCases() {
  return {
    name: 'wyrd-ci-cases',
    // Runs after the command line is read, so `--reporter` does not replace the reporter. An
    // instance is added because Vite refuses to load a reporter file from outside its workspace.
    configureVitest({ vitest }) {
      if (process.env.WYRD_CI_CASES_FILE) vitest.config.reporters.push(new CiCases());
    },
  };
}
