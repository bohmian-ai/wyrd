# TASK-006A primary behavior review

Subject: base `d4750471e86e33d32662802168ccd2a9bf355582` → candidate
`e031fbd110f5b5b4ae8aafcfdaa23ca040825d97`, inspected with
`git diff d4750471e...e031fbd11`. Specification: approved revision 9 of
`changes/active/verification-workflow-ui/spec.md` (last changed at
`71355c10488f26cd766ae7972ca5eecda3b8a292`). Original task:
`tasks/TASK-006A-task-local-input-waits.md`. No prior TASK-006A review findings.

## Scope and authority

Independent primary review of assigned REQ-005/008/014/022 and AC-015, with
particular responsibility for public projections, UI consumption, real journey
assertions, and repository rules outside the specialist assignments. Engine and
fenced-state lifecycle correctness, and retained authorization/recovery, are
assigned separately; their conclusions are not assumed in this report.

Read the root and SDK-specific AGENTS files, task-review skill,
`changes/spec-driven-development.md`, `agent_docs/index.md`, maintainer style,
Rust and agent-surface guides, `TESTING.md`, UI skill, approved specification,
finalized input-wait design, and the deferred-input authority in
`architecture/wyrd-design.md` around lines 1722–1750. No `.codegraph/` directory
exists. Review source remained at the candidate; only review reports appeared in
the working tree.

## Navigation and source-backed coverage

- **REQ-022 and task acceptance 1/3:** the new `InputWait` shape belongs to
  `wyrd-spec/src/verification/execution.rs:345`; the public state field at line
  438 defaults when absent and omits an empty vector. `BTreeSet<SlotName>`
  preserves ordered unique slot names. `decode_data` carries the field through
  generic result conversion. Engine producer, lifecycle, persistence-format and
  terminal projection proof remain the specialist boundaries.
- **REQ-022, REQ-014, acceptance 4:** `wyrd-client/src/verify/mod.rs` re-exports
  `InputWait`, and the Rust SDK re-exports the same `verify` module. Rust
  `Execution::status` decodes the existing HTTP status, and Python's wrapper
  serializes that whole typed response. The Python authored stub adds the
  structural `InputWait` TypedDict and optional `ExecutionState.input_waits`,
  using the existing convention for response TypedDicts rather than inventing
  runtime wrapper classes or exports. TS generated `card-types.ts` adds the
  same shape, and `index.ts` exports its type. TS `Execution.status` preserves
  other fields while adapting only the result; typed-status conversion also
  preserves them. CLI status serializes the whole typed response. HTTP and MCP
  both use `VerificationControl::get_execution`; MCP's description names waits.
- **REQ-005/008/022, acceptance 2:** `execution.ts:294` reads reported waits
  and suppresses active waits on settled executions. `missingInputs` combines
  reported slots with the existing parked summary. `executionStates` and
  `requirementState` use task IDs, never edges. Attached checks remain under their
  step; an unreported reader is not assigned a wait. `VerificationExecution`
  shows the status, verdict and independent approval separately, renders
  reported tasks without a definition as selectable `Task <id>`, and explains
  waits in the selected inspector. Definitions only provide graph/layout and
  known task labels. Removing `awaitedBy` eliminates the former inference.
- **REQ-014, acceptance 2:** unchanged `loadExecution` consumes the status
  first, retains independent definition refusal, and adds no wait-specific
  read. Its Node and MCP executors preserve the complete response using the
  existing closed contract. A `task:` selection needs no extra sensitive
  input/output request. The reusable pure-prop component owns the presentation;
  no host-only behavior or browser credential was added.

## Assertion and execution evidence

The committed acceptance record is available execution evidence, and its
assertions were inspected rather than inferred from test names:

- Rust, Python and TS deferred-evidence journeys use their real public SDK
  against `WyrdTestServer` with repository Postgres. They assert exact
  `[green{ci}]`, omission/empty after consumption or completion, Repository-only
  success without definition access, and Verifier-only not-found refusal.
  Existing checks retain their replay/conflict/approval assertions. The task
  records 3 Rust, 2 Python and 2 TS journey passes with explicit commands.
- MCP's `github.rs` waiting-execution journey calls the actual tool, asserts
  exact waits and terminal omission, and retains publication/replay/conflict
  behavior. This is the actual deferred-input owner; using it instead of
  `verification.rs` is a justified mechanical deviation. The task records 2
  focused MCP journey passes.
- The real TASK-006 UI library journey declares the fixture, submits through
  `WyrdState`, holds the actual model provider, and loads through the public
  status loader. It asserts `running`, no parked summary/result, exact
  `[ci-review{ci}, green{ci}]`, only the independent `review-notes` invocation
  started, and a pending approval simultaneously. Rendering without the
  definition shows both Task waits; with it, the step and whole-Verifier
  requirement show their waits and the independent peer does not. Releasing
  the provider leaves the same waits when the execution parks.
- The component test exercises unknown-task selection, reported requirement
  waits, attached checks, absent reporting without edge inference, an
  unreported direct reader, running-state slot display, terminal suppression,
  and the existing exact approval action behavior.

Independent reruns on the candidate, all PASS:

```sh
mise exec -- pnpm --dir crates/wyrd/wyrd-server/wyrd-ui exec vitest run src/lib/ui-library.test.ts -t 'TASK-006: a waiting execution shows each reached approval occurrence and decides only the exact one'
# 1 passed, 49 skipped; 1.08s

mise exec -- scripts/postgres/with-test-postgres.sh -- env WYRD_UI_INTEGRATION=1 pnpm --dir crates/wyrd/wyrd-server/wyrd-ui exec vitest run src/lib/ui-library.integration.test.ts -t TASK-006
# 2 passed, 23 skipped; 12.38s; isolated repository Postgres and existing binaries

mise run ts:format:check
# 79 files checked, no fixes
mise run ts:lints
# 79 files checked, no fixes
mise run ts:napi:check
# ts:build prerequisite completed; generated declaration unchanged; 4.45s
git diff --check d4750471e...e031fbd11
# clean
```

The existing UI package build supplied the component under test. The live test's
exact wait assertions additionally demonstrate that the loaded package and
running binaries expose this candidate's new behavior; this review did not
rebuild the server. SDK/MCP journey runs and the browser page result were
inspected through committed candidate evidence rather than rerun here. The
recorded repository checks include format, Rust lints, code generation, UI
checks, Python checks, TS type checking, dependency/tenant checks and UI build.

## Findings and process

No blocking finding proposed within the assigned primary boundary. The bounded
change extends existing owners, adds no endpoint, dependency, feature,
migration, client-owned workflow or extra UI read, and preserves scoped
definition refusal and separate status/verdict/approval semantics. No unrelated
UI or architecture redesign is needed.

Behavioral verification for this primary boundary: PASS. Complete task
acceptance still requires the specialist reports and fresh independent
validation. TDD: `NOT_APPLICABLE — maintainer waiver`, explicitly approved in
revision 9 and the original task; no historical RED is required.

Skipped broad suites, benchmarks and visual re-baselining; the focused task
does not authorize benchmarks or reopen the original UI visual agreement.
Deployment still requires stopping old workers before format-6 writers start.
