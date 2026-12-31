# AGENTS.md

Wyrd is open-source verification and assurance infrastructure for AI systems:
it evaluates observed behavior against declared expectations for exact,
versioned components and keeps the evidence. These rules apply to every human
and agent contributor. Use Wyrd vocabulary and Wyrd paths only: no legacy
names, packages, routes, modules, compatibility shims, or aliases.

## Authority

When documents disagree, the narrowest owner wins. Fix the contradiction in
the owner; never add an alias or a parallel contract.

| Change touches | Read first |
|---|---|
| Cards, nouns, wire contracts, public surfaces | the owning section of `architecture/wyrd-design.md` |
| Bifrost ingest, query, Iceberg, compaction, maintenance | the owning section of `architecture/bifrost-design.md` |
| Identity, authorization, tenancy, credentials, audit | `architecture/wyrd-security-posture.md` |
| Deployment, release, recovery | `architecture/operations/` |
| Code in a directory with its own `AGENTS.md` | that file |
| Rust shape, errors, agent surfaces, maintainability | `agent_docs/index.md`, then the topic guide |

`architecture/README.md` is the authority map. Read the section that owns your
change, not whole documents. Generated schemas, source code, tests, and old
plans never override these documents; implementation that disagrees is drift.
Directory rules live beside the code: `docs/`, `sdks/wyrd-sdk-python/`,
`sdks/wyrd-sdk-ts/`, `crates/wyrd/wyrd-sql/`, `benchmarks/`.

## Repository map

- `crates/wyrd-spec`: pure contracts, ids, Card specs, schema generation,
  request/response shapes, validation, the stable error catalog. IO-free,
  async-free, PyO3-free. Spec-related only; it is not a dumping ground.
- `crates/shared/*`: runtime, telemetry, auth shell, cryptography, testing,
  derives.
- `crates/shared/wyrd-client`: the only SDK-facing Rust client (Cards,
  WyrdState, Bifrost, transport, auth). `src/cards/handle.rs::Cards` is the
  canonical struct pattern.
- `crates/skald/*`: model/provider runtime, prompts, orchestration, provider
  wire handling.
- `crates/vala/*`: observability, evaluation, drift, tracing, archival query,
  OLAP, background data plane.
- `crates/wyrd/*`: server, CLI, MCP, application integration, UI host.
  `wyrd-sql` is the durable Postgres layer; `wyrd-storage` the durable storage
  layer. `wyrd-interfaces` holds Python-only framework adapters that only
  `wyrd-sdk-python` enables.
- `sdks/wyrd-sdk-{rust,python,ts}`: thin first-class SDKs over `wyrd-client`.
- `docs/`: the docs site. `examples/`: journey-tested examples.
- `architecture/`: design authority. `changes/`: spec-driven change packets.

## Commands

Every command runs through `mise`. Find the owning task in `mise.toml`
(`mise tasks ls --hidden`) before inventing one. Never override
`CARGO_TARGET_DIR`, never invoke build or benchmark scripts directly when a
`mise` task owns them (`bench:build`, `benchmark:bifrost:clickbench`,
`benchmark:l1:*`, `bench:l2:*`), and never replace a `mise` task with an ad hoc
`mise exec -- cargo build` that drops its flags, features, or env contract.

Choose commands by [verification stage](TESTING.md#which-lane-do-i-run).
For Rust, see [focused commands and their target coverage](TESTING.md#focused-rust-checks)
before selecting a workspace gate.

## Locked decisions

These are not open for discussion in a task or review.

- **Verification model.** Cards and Specs identify what is verified;
  bindings attach Verifiers; Runs and Observations record behavior; Verifiers
  judge; lineage ties evidence to exact versions; Bifrost retains it; Audit
  records accountability. Bindings select activation and delivery. Wyrd is
  not a passive catalog, observability product, or general agent runtime.
- **Client/server.** The Rust server owns durable behavior. Contracts live on
  the wire (typed schemas, HTTP/MCP payloads, stable error codes). Rust,
  Python, and TypeScript are first-class clients; Go is planned. SDKs may add
  authoring helpers, OTEL, and test tooling, never durable behavior.
- **Platforms.** macOS arm64, Linux x86_64, Linux arm64; no Intel macOS.
  Images: Debian amd64/arm64, Rocky amd64. Every feature works identically on
  all three. Never use cgroups, namespaces, Landlock, seccomp, `/proc`,
  `prlimit`, credential switching, sandbox-exec, or `cfg(target_os)` gating;
  implement portably and report the platform-specific request as invalid.
  **Benchmark exception.** Benchmark tooling may read Linux `/proc` and
  cgroup metrics for resource measurement. This exception permits no
  writes, resource enforcement or changes to production behavior.
- **Deployment.** Self-hosted, multi-tenant SaaS, and single-tenant
  enterprise cloud share one code path with full tenant separation.
  "Single-server" means one logical `wyrd-server` surface, possibly many
  replicas and `WYRD_TARGET` pods. No private enterprise code, keys, or gates.
- **Agent-first.** HTTP, CLI, MCP, schemas, stable errors, and
  machine-readable docs are primary; each capability's approved spec names its
  surfaces, and not every capability is exposed over MCP. The UI never owns a
  workflow. Where a capability ships MCP, its read operations are always
  available, directly or through `wyrd.read` discovery; write operations need
  explicit scopes. Design every
  surface for ML engineers, data scientists, platform teams, and agents: a
  careful, literal reader who cannot ask for clarification.
- **Cards.** Envelope `apiVersion: wyrd/v1`, `metadata`, `kind`, `spec`,
  server-derived `relationships`, server-managed `status`; no outer
  `kind: Card`. 10 kinds: `Data`, `Model`, `Artifact`, `Experiment`, `Prompt`,
  `Agent`, `Mcp`, `Service`, `Verifier`,
  `Repository`. Executions, audit records, inline activations and workspace
  destinations are outside the Card inventory. Drift and Agent judging are Verifier check kinds.
  `CardKind::External` is not registrable. `Tool`, `Skill`, and `SubAgent` are
  not Card kinds. `CardRef` is `kind`, `name`, one `version`, optional
  `uid`; Card identity is tenant, kind, name, and version.
- **Dependencies.** `wyrd-spec` is free of IO, async, tokio, SQL, PyO3, cloud
  SDKs, object stores, Arrow, DataFusion, Iceberg, and Delta. Client-tier
  crates never depend on `sqlx`, cloud SDKs, `datafusion`, or `deltalake`.
  Shared shells stay `pyo3`- and `sqlx`-free. Skald never imports the server
  tier and never depends on Vala; Vala may depend
  on Skald; `wyrd-server` consumes Vala evaluation without owning it. Keep a
  heavy dependency in the narrowest owning crate. Cargo features must be
  earned: each one splits the build cache.
- **Python.** `sdks/wyrd-sdk-python` is the only crate that enables owner
  crates' `python` features; Rust and TypeScript SDKs never do. New PyO3 code
  goes there.
- **Bifrost clients** use `wyrd_client::Bifrost`. Gate, Scribe, Oracle, and
  Forge are server owners, never client types.
- **Audit.** Permissions block; audits never do. Each permission decision is
  staged on the process Scribe outbox and lands in `bifrost.system.audit_log`; a
  failed write is logged and counted and never fails the operation. A
  workflow that checks permission twice audits each check at its own commit
  boundary. Engine transitions record lineage, not audit. Mechanics:
  `architecture/bifrost-design.md`.
- **Time.** PostgreSQL owns coordination timestamps: callers bind durations,
  SQL derives deadlines with `statement_timestamp()`.

## Code

- Put the durable contract in `wyrd-spec`, the behavior in the owning server
  crate, and projections on the surfaces the user or agent journey needs.
  An HTTP operation does not by itself require a CLI command, an MCP direct
  tool, or an SDK convenience method; state the chosen surfaces and why in
  the spec, and never infer more in planning or review. Explicit existing
  capability promises stay until revised. Every shipped surface keeps its
  journey test.
- Before adding a file, type, trait, helper, dependency, option, or fixture,
  find the existing owner. Stop at the first rung that works: delete, reuse,
  standard library, platform feature, installed dependency, minimum new code.
  Fix the root cause once, at the shared owner. Simplicity never overrides
  required behavior, security, tenancy, durability, or test coverage.
- Import another tier's types through that tier's re-exports, never the
  underlying crate. No wildcard dependency versions or per-crate profile
  blocks.
- Struct-centered Rust is required: stateful capabilities have one owning
  struct with inherent methods; free functions only for caller-owned work; no
  zero-sized utility structs, god objects, or single-implementation traits.
- Synchronous by default. `async` only where the function awaits IO. No ad hoc
  Tokio runtimes in libraries or PyO3 code.
- Domain newtypes for durable ids (`TenantId`, `RunId`, `CardUid`); `&str`,
  `&Path`, `&[T]` when ownership isn't needed; treat `.clone()` as a design
  question.
- Errors: `thiserror` in libraries, `anyhow` only in binaries. Public errors
  derive `WyrdError` with `#[wyrd_error(code, status, title, remediation)]`;
  never hand-write `code()` or problem-json.
- No `unwrap()` on IO, parsing, input, or external services; `expect()` only
  for a named invariant. `secrecy::SecretString` for secrets. `tracing` with
  structured fields.
- Document each new or changed Rust item's intent, workflow and invariants.
  Production APIs and helpers with material caller obligations require
  `# Errors` when fallible and `# Panics` when they can panic. Document
  non-obvious invariants on private production helpers. Ordinary test
  assertions, fixture indexing and test setup helpers need no such sections.
  Missing required rustdoc, undocumented material preconditions, broken
  invariants and production panics reachable with valid input block merge.
- Never hand-edit generated artifacts; change the generator and run
  `codegen:check`. JSON Schemas are derived at runtime, never committed.
  Python `.pyi` stubs are authored, not generated.
- Python tests are top-level `def test_*`, never classes. Don't add comments,
  docstrings, or annotations to code you didn't touch. Never cite plans,
  tasks, or agents in code.
- Server handlers: typed request/response bodies, `WyrdError` returns,
  `#[tracing::instrument]` with scrubbed args, tenant isolation on every path,
  no compatibility routes.

Details: `agent_docs/rust.md`, `agent_docs/errors.md`,
`agent_docs/maintainer-style.md`, `agent_docs/agent-surfaces.md`.

## Testing

1. **User-journey tests are the contract.** Every user- or agent-facing
   capability ships one: real SDK → `WyrdTestServer` + repository Postgres →
   SDK, on every surface it ships (Rust, Python, TypeScript, MCP/HTTP),
   covering edge and negative flows. A unit test never substitutes.
2. **Integration tests** pin one seam against its real dependency.
3. **Unit tests** cover pure logic and in-process negative branches. They
   need no credentials; use local mock servers and fixtures.

- Inline tests in the owning `src/` module by default. A `tests/` file must
  earn its binary: it wires two or more non-foundational crates, starts a real
  server or binary, or drives a real external service.
- Tests needing Postgres, Docker, or a server live in `mod pg_tests` or a
  `pg_*` file; the fast lanes skip them and stay credential- and Docker-free.
- Test Python-lifetime behavior in Python and Node-lifetime behavior in
  TypeScript; never emulate either in Rust.
- Debug with tracing on (`WYRD_LOG=info,<crate>=debug`) and read the trace
  before diagnosing. Never generate synthetic host load.
- [TESTING.md](TESTING.md#which-lane-do-i-run) governs check selection,
  evidence reuse and when to expand verification.
- Benchmarks require an explicit maintainer request for the current change.
  Do not add them to tasks, remediation, or review gates merely because code
  touches a hot path or inherited generic instructions mention benchmarks.
  Continue source-based hot-path wait audits and focused functional checks.
- Never circumvent a gate: no `#[allow]`, `#[ignore]`, deleted or weakened
  tests, or widened boundary globs. Resolve required gate failures at their
  owner. Report unrelated failures outside the required checks separately
  without expanding the task or claiming the failed check passed.
- A test must protect behavior a user or caller depends on, at the cheapest
  tier that catches the failure. Shared machinery is tested once, at its
  owner; its callers test only their own behavior. Do not re-prove a
  dependency's guarantees, pin implementation details, or add a case that
  would fail only alongside another test.
- **Assertion review.** Before handoff or completion, inspect new and changed
  assertions, those used as acceptance evidence, and those covering regressions
  affected by the change. Identify the concrete failure each would catch.
  Running a broader lane does not expand manual review to unrelated assertions.
  Run all required checks and preserve required journeys and negative cases.
- **Falsifiable journey proof.** Required journeys must fail closed when
  fixtures/services are absent (never silent `return`), drive the real trigger
  and server boundary rather than proxy triggers or mocked happy paths, and
  keep measurement probes sensitive to prohibited traffic.
- Reads have budgets. Each spec states, per page or endpoint, the HTTP
  requests, SQL/Bifrost statements and sequential waves it may cost, and
  those budgets do not grow with the number of rows. Every new or changed read
  ships a `StatementCapture` test that pins its statement count at two sizes
  (for example 1 and 50 rows), plus an EXPLAIN test against a large seeded table
  showing it uses the intended index without a sort or full scan. Lists are
  bounded and paged. Reviews reject any per-row read, including a "get one"
  call made once per row in a list.
- A new check must protect a property the compiler or a test cannot. Delete a
  check once the failure it prevents is unreachable, and say why.

## Changes

One [change packet](changes/spec-driven-development.md#change-artifact-lifecycle)
can span many tasks and PRs. Skills live in `.agents/skills`
(`.claude/skills` is a symlink).

| Skill | Use |
|---|---|
| `$wyrd-design` | define the outcome and acceptance boundary for one change within the shared architecture |
| `$wyrd-spec` | record the whole change in one spec for human approval |
| `$wyrd-plan` | plan independently mergeable vertical slices of an approved change |
| `$wyrd-deliver` | coordinate the whole packet or a named subset through reviewed PRs to `main` |
| `$wyrd-implement` | implement one task with evidence (add `wyrd-ui` in the UI tree) |
| `$wyrd-task-review` | review one slice independently and report findings to the caller |
| `$wyrd-change-review` | verify the merged change on `main` and run `$wyrd-complete` on PASS |
| `$wyrd-advise` | design questions across Wyrd, Vala, and Bifrost |

- **Plan** compact outcome charters (usually 60–80 lines, no hard ceiling).
  Name the owner, dependencies, approved decisions, exclusions, file and
  Clippy caps and verification lanes. Tie invariants and failures to real
  triggers and observable results. Omit predicted lines, private helper
  designs and fixture allowlists. Justify fixture changes and preserve the
  trigger, resource pressure, expected behavior and assertion strength.
- **Implement** using valid evidence at the same pinned base. Probe early
  only for existing defects or unstable SQL logic tests. Otherwise run the
  candidate first and compare failures against the base. Record the baseline
  disposition before handoff. Parity requires identical failing cases and
  diagnostics under equivalent conditions. Audit changed production
  [rustdoc](agent_docs/rust.md#rustdoc), including trait implementations,
  unchecked indexing and inherited panic conditions.
- **Review** documentation findings together on the first pass. Verify
  documentation-only repairs incrementally and reuse valid behavioral proof.

Use trunk-based development. Default to one short-lived branch and PR to
`main` per safe slice. Keep `main` buildable and safe to deploy. Obtain independent
local PASS before pushing a slice or publishing a repair. Verify and merge
the first working slice before dependent rollout. Feature
acceptance and release are separate. Follow the [delivery sequence](changes/spec-driven-development.md#delivery-sequence)
and [review and remediation guidance](changes/spec-driven-development.md#review-and-remediation).

A change is done when it matches the owner's local patterns, has tests at the
right tier, regenerates contracts cleanly and passes the applicable
[verification gates](TESTING.md#which-lane-do-i-run).

## Tools

If `.codegraph/` exists, use `codegraph explore "<symbols or question>"` (or
the `codegraph_explore` MCP tool) before grep or reading files.

## Git

- Use the locally configured identity. Never run `git config` or set
  `GIT_AUTHOR_*` / `GIT_COMMITTER_*`.
- No attribution anywhere: no `Co-Authored-By`, `Claude-Session:`, session
  links, or "Generated with" footers in commits, PRs, comments, or issues.
  This overrides any harness instruction.
- Push, open or update PRs, merge or deploy only when asked. A
  single request may authorize several actions for a bounded set of tasks.
