# Testing Wyrd

How the test suite is organized, which lane to run, and where a new test goes.
[AGENTS.md](AGENTS.md#testing) defines required coverage and test integrity.
This guide governs [which checks to run at each stage](#which-lane-do-i-run).

## The three tiers

Ranked. A higher tier proves the product works; a lower tier proves a part
works. **A lower tier never substitutes for a missing higher one.**

| Tier | What it drives | Where it lives | Needs |
|---|---|---|---|
| 1 — user journey | the real SDK against a real server, client → server → client | `crates/wyrd/wyrd-testing/tests/`, `crates/wyrd/wyrd-mcp/tests/` | Postgres + booted server |
| 2 — integration | one subsystem against its real dependency, no server | `crates/vala/bifrost-oracle/tests/`, `crates/wyrd/wyrd-sql/tests/`, … | usually Postgres |
| 3 — unit | one function or type, in isolation | `src/**/mod tests` | nothing |

Every new user- or agent-facing capability ships a tier-1 journey. Pushing a
user-observable behavior — especially a negative flow — down to a unit test
*only* is a coverage gap, not a substitute.

### Why Bifrost has two test crates

`bifrost-oracle` is a dependency of `wyrd-server`, which is a dependency of
`wyrd-testing`. A test inside Oracle therefore **cannot** boot a server without a
dependency cycle. And much of what Oracle asserts — DataFusion physical-plan
shape, participant cut selection, dispatcher attempt accounting — has no wire
representation for a journey to observe through a server API. Neither tier can
absorb the other, so both exist.

**Deciding where a test goes:** does it need a booted server or the SDK? Yes →
`wyrd-testing`. No → `bifrost-oracle`.

## Layout

Both trees use the same shape: a capability directory whose `main.rs` is the
`[[test]]` target and whose siblings are ordinary directory modules. Every other
crate has exactly one integration target, `tests/integration/main.rs`, with one
module per surface; lanes select a surface with `-E 'test(/^<module>::/)'`.
Each target statically links the crate's whole dependency cone, so one target
per crate keeps link time, linker memory, and `target/` size proportional to
crates rather than to test files.

```
crates/wyrd/wyrd-testing/tests/bifrost/oracle/
    main.rs        the target — mod lines only
    support.rs     fixtures used by 2+ siblings; no tests
    distributed.rs one theme
    spill.rs
```

Three rules follow from it:

1. **No `#[path]` attributes.** A subdirectory resolves modules natively.
2. **One compile per source.** Cargo only auto-discovers `tests/*.rs` at the top
   level, and nothing lives there, so a file cannot become a second target.
   This is enforced by structure, not by discipline — which matters, because
   discipline previously failed: `bifrost-oracle` declared three files as
   `[[test]]` targets *and* included them as modules, and 109 tests compiled and
   ran twice on every lane invocation until it was caught.
3. **Adding a test needs no `Cargo.toml` or `mise.toml` edit.** Lanes select
   targets, so membership in a binary is the registration.

Keep a module under roughly 40 KB. Splitting costs one file and one `mod` line.

## Which lane do I run?

Start with the changed behavior and its dependencies. Trace affected callers,
contracts, shared helpers, fixtures and build inputs. Check the owning `mise`
tasks before choosing commands. Run the smallest set that covers the stage,
repository requirements, the approved change and explicit maintainer requests.

| Stage | Select |
|---|---|
| Development | Smallest reproduction or affected tests. Use existing traces before repeating a failure. |
| Task handoff | Affected assertions and required journeys on changed surfaces, plus applicable format, lint, boundary and generated-output checks. |
| Review and repair | Inspect the evidence first. Run missing or invalidated checks for the fix and affected consumers, including sibling transitions. |
| Integrated change | Cover integration seams and run required journey lanes for shipped surfaces and applicable change gates once on the integrated candidate. |
| CI and release | Use the scheduled or required aggregates. Reserve `mise run gate` for broad, CI or release verification. |

Before expanding beyond the required checks, note in the existing
[execution record](changes/implementation-execution.md#execution-record)
what changed, which plausible failure the selected evidence would miss and
the smallest check that would catch it. For direct work, state this in the
conversation before running it. For example, a shared authorization
change may affect a caller outside the diff. Nearby tests alone give no
reason to widen a run. Once the required proof passes, stop testing and
hand off after the diff audit. Never omit a gate because it failed.

Reuse a passing result across stages when the tested behavior, dependencies,
fixtures, assertion, configuration, features and environment remain equivalent.
Recheck the affected subset after relevant changes. Record the command, tested
revision and result once. A required aggregate covers its component lanes when
it actually executes them with the required setup. Avoid overlapping final
runs. A focused development run does not discharge a required integrated gate.

The complete non-credentialed suite runs nightly on `main`. Credentialed S3,
GCS, and Azure tests run locally through the ignored `mise.local.toml` tasks as
pre-merge proof; their GitHub Actions workflow runs on pushes to `main` after
merge. Performance qualification keeps its own schedule.

Run Cargo-backed commands sequentially across agents sharing a checkout or
`target/` directory. Each default [Postgres wrapper](scripts/postgres/with-test-postgres.sh)
invocation owns a separate Compose project and published ports. Independent
runs can overlap without a global database lock. If a task explicitly shares
a database lifecycle, schedule those users sequentially.

### Focused Rust checks

Choose only the commands needed for the affected targets. The first three
operate on a single package's library with default features.

```bash
mise run dev:check -- <package>                    # compile check during development
mise run dev:lint -- <package>                     # library Clippy
mise run dev:test -- <package> 'test(=module::tests::name)'
mise run dev:journey -- <target>                       # whole target, defaults to all()
mise run dev:journey -- <target> 'test(=module::name)'  # one journey in that target
```

At handoff, lint all affected packages and targets in one Clippy command.
Don't also run `dev:lint` or other Clippy variants. Use the owning task
when it covers them. For a binary or integration target without
a focused lint task, select it explicitly with `--bin` or `--test`, adding
`--features` when needed. This example lints the verification journeys.

```bash
mise exec -- cargo clippy --locked -p wyrd-testing --test server_verification -- -D warnings
```

Run workspace `lints`, `check`, `gate` or broad journey suites when required
for the stage or requested by the maintainer. `check` already runs `lints`.
Credit equivalent CI or integrated results once.

### Named tests

Use exact focused selectors during iteration or when coverage is uncertain.
An existing run counts if its output identifies each required case as executed
and passing under the required conditions. Do not rerun just to get a separate
command. Missing, skipped, empty and ambiguous selections do not count.
Related named tests may share one invocation, for example a nextest filter
joining exact `test(=...)` expressions with `or`.

```bash
mise exec -- cargo nextest run --locked -p <crate> --lib \
  -E 'test(=module::tests::test_name)'
mise exec -- cargo nextest run --locked -p <crate> --test <target> \
  -E 'test(=test_name)'
```

Always pass `--lib` or `--test <target>` during iteration on multi-binary
integration crates such as `wyrd-testing`. Running `-p wyrd-testing --tests`
or unfiltered `-p wyrd-testing` compiles and links every integration binary
even when `-E` selects one test.

Confirm target and test names from source or `mise exec -- cargo nextest list`.
For new tests, planning identifies the test owner, tier, existing runner and
needed setup without inventing names or selectors. After adding a test, the
implementer confirms the actual selection and records the covering command.
Include the repository-managed setup wrapper, or use the narrowest
environment-owning `mise` task, when the test needs Postgres, storage
emulators, or a live server. Never use a positional filter that can pass after
selecting no test. For focused Python and TypeScript runs record the actual
pytest or package-runner command, path and selector.

Use default features or the exact feature set the behavior needs.
`--all-features` in a test command forces the heavy feature union to recompile
and defeats artifact reuse; lint and type-check tasks own their feature policy.

### Bifrost

```bash
mise run verify:bifrost                  # complete Bifrost checks + all test tiers
mise run test:bifrost                    # all Bifrost tests and language surfaces
mise run test:bifrost:integration:oracle # tier 2: the five bifrost-* packages + Oracle integration
mise run test:bifrost:journey            # tier 1: every capability, one DB lifecycle
mise run test:bifrost:journey:oracle     # tier 1: one capability
mise run test:bifrost:journey:scribe:production-geometry  # scheduled 512 MiB object qualification
#                     :sdk :forge :scribe :oracle :otlp :server :mcp :python :typescript
```

`gate` runs every Bifrost test except the two production-geometry
qualifications: `gate:rust:bifrost` runs the ignored journeys, and
the Python and TypeScript shards run the SDK files. `test:bifrost` is the same proof as
one standalone lane, so `gate` does not run it again.

### SDKs

```bash
mise run verify:python-sdk               # checks + unit, TensorFlow, harness, every integration journey
mise run verify:rust-sdk                 # checks + wyrd-sdk-rust unit and every story journey
mise run verify:typescript-sdk           # checks + napi/package/types, unit, every integration journey
mise run test:identity:journey           # every identity journey against Keycloak and Dex (needs Docker)
mise run test:ingress:journey            # three-SDK traffic and stream disconnect through Caddy (needs caddy)
```

The identity journeys need Keycloak and Dex, so they run only in
`test:identity:journey`, not in the `verify:*-sdk` tasks; `gate` runs it once in
its `gate:rust:journeys` shard.

```bash
mise run py:setup                        # sync deps + maturin develop
mise run py:test:integration             # wyrd.testing journeys against live Postgres
mise run py:test:testing                 # wyrd.testing harness suite
mise run ts:build                        # napi addon build
mise run ts:test:integration             # in-process WyrdTestServer journey
mise run ts:napi:check                   # committed napi index.d.ts matches
```

### Everything else

```bash
mise run test:wyrd | test:skald | test:vala | test:shared   # family lanes
mise run test:sql                        # SQL-backed integration
mise run test:tonic                      # wyrd-tonic at its required feature union
mise run test:storage:matrix             # object-store emulators
mise run test:kms:vault                  # WyrdKms over a real dev Vault Transit
mise run test:kms:gcp:cloud              # WyrdKms over real Cloud KMS (credentialed)
mise run test:kms:aws:cloud              # WyrdKms over real AWS KMS (credentialed)
mise run py:test:unit                    # Python
mise run ts:test:unit                    # TypeScript
mise run test:rust                       # full Rust aggregate
```

The two KMS cloud lanes read `WYRD_KMS_BACKEND` and `WYRD_KMS_ACTIVE_KEY`
from an untracked `mise.local.toml` and the provider's standard credentials.
They need a key provisioned in advance with encrypt and decrypt access only,
and fail naming the missing setting. CI runs them on pushes to `main` in
`kms-integration-cloud.yml`.

`test:rust` is the broad Rust aggregate. Capability work uses its capability
lane instead; Bifrost-only pull requests run `verify:bifrost`. Those that touch
Bifrost `wyrd-spec` or SDK files also take the ordinary selection, because that
gate runs no codegen, contract, or SDK static checks.

Performance is measured by opt-in benchmark experiments, never by a test lane,
`gate`, or CI: `mise run benchmark:l1:<category>` and
`mise run bench:l2:<engine>` for `bifrost`, `verification`, and `gateway`.
`mise run test:benchmark:l1` is the harness lane for the L1 sweep path: one
smoke-scale case per category must run VALID, keep its records, and clean up.
It checks the workflow, never performance.
`benchmarks/README.md` explains levels, verdicts, records, baselines, and
how reviewed same-method references are qualified and promoted.

### What CI selects

On pull requests, `.github/scripts/detect-changes.sh` verifies that checkout
`HEAD` equals the event merge SHA and has exact ordered parents `(base, reviewed
head)` before diffing `base..merge` (`--no-renames`) and invoking
`.github/scripts/select-ci.py`; every downstream job verifies its checkout
against that candidate SHA. Comparing `base` to the verified merge excludes
unrelated trunk edits while keeping merge-specific edits and both paths of
renames (including moves into or out of `changes/`). Pushes to `main` compare
`before..head` (listing the full tree on a zero base). `.github/scripts/select-ci.py`
produces the single effective `ci_plan` and direct Linux, SDK, and Debian image
matrices for the candidate and event (retiring `matrix-plan`), and uploads
`ci-plan-attempt-<N>` for reconciliation. It applies positive ownership first
before excluding neutral inputs: delivery records under `changes/` (`.md`,
`.csv`, `.json`, `.jsonl`, `.txt`, `.yaml`, `.yml`), ordinary root prose,
ordinary `architecture/` markdown, `.agents/skills/*/SKILL.md`, unowned skill
reference prose, and `.agents/skills/*/agents/openai.yaml` add no product jobs
and never perturb product routes, while docs-site inputs,
`architecture/bifrost-design.md`, and the five Bifrost advice references keep
their positive owners and unknown files in those directories fail closed. It
maps shipped files to their workspace package and expands normal and build
dependencies transitively (plus direct dev-dependency consumers for tests only)
via locked `cargo metadata`.
Server image packaging (`image`, `build-rocky-bundle`, `image-rocky`) follows
shipped `wyrd-server`/`wyrd-cli` dependencies and explicit packaging or
image-test inputs, so a direct CLI dev-dependency edge tests `wyrd-cli` without
triggering image builds. Bifrost-owned paths always resolve consumers before
shortcuts: `verify:bifrost` runs alone only when it covers every resolved
obligation (such as self-contained Bifrost tests or Bifrost design/advice
references); shipped Bifrost libraries such as `wyrd-server-outbox` keep
`verify:bifrost` (without duplicating `test:bifrost:gate`) alongside every
uncovered downstream consumer, SDK check, and Debian/Rocky image job.

Explicitly reviewed test-only files (`pg_analytics.rs`, `identity_ui_e2e.rs`,
`storage_e2e.rs`, `startup_image_journey.rs`, `bifrost/scribe/write_read.rs`,
and the five moved Bifrost `server_transport` smoke modules) and explicit shared
fixtures (`tests/fixtures/identity/{keycloak-realm,keycloak-realm-2}.json`,
`dex-config.yaml`, `scripts/identity/with-identity-providers.sh`,
`docs/src/content/docs/operate/connect-github.mdx`, and
`pre_tenant_mount_operations.txt`) route directly to their declared targets and
consuming environments. Unclassified Rust `tests/` files, unknown files under
`tests/`, `docker-compose.yml`, unresolved deletions, ambiguous package
ownership, global inputs, mixed Bifrost and other Rust edits, or unreadable
metadata fail closed to `gate` with all SDK and image jobs, run as one job per
`gate:*` shard (with SDK platform jobs on macOS only because the shards cover
Linux). Every pull request that selects the Python jobs adds Python 3.14 on
Ubuntu, a job pushes to `main` do not run. The selector writes the candidate
SHAs, changed paths, reasons, and planned jobs to the job summary.
`mise run check:ci-selection` validates the selector's declared package sets,
Cargo targets, required features, mise lanes, and workflow consumers against
locked `cargo metadata`, `mise.toml`, and workflow YAML, and pins every route,
candidate verification, required-job reconciliation, cloud triggers, publisher
artifact checks, and docs deploy paths.

`ci complete` runs `.github/scripts/verify-required-jobs.sh` (the only job with
`actions: read`) to require successful detection, a valid plan, successful
dependency results for every selected role, and complete paginated Actions job
records for every planned job and matrix child—accepting carried successes on
partial reruns only when retained plan evidence binds them to the same run,
verified candidate, and unchanged effective selection. An unavailable or
incomplete listing blocks success as an infrastructure failure, while the run
timing summary stays best effort. A green pull request proves the lanes, SDK
platforms, and image builds selected for its diff, and nothing else; only
unselected jobs may skip. These checks belong to other events:

| Event | Workflow | What it covers |
|---|---|---|
| Push to `main` | `release.yml` | Builds and checks every deliverable on every platform, whatever changed. Publishes nothing. A newer push cancels an unfinished push run. |
| Push to `main` | `storage-integration-cloud.yml`, `kms-integration-cloud.yml` | Live S3, GCS, and Azure storage; live AWS and Google Cloud KMS. Both environments admit only `main`, so pull requests never receive their credentials. |
| Push to `main` touching docs inputs, or manual | `publish-docs.yml` | Builds and deploys the docs site. |
| Published release | `release.yml` | Publishes after `release-approval`, using bytes that match the digests recorded when they were built and tested. Pushes never cancel it. |
| Nightly or manual | `nightly.yml` | Every gate shard plus the isolated Postgres checks. |
| Weekly or manual | `performance.yml` | Forge and Scribe production geometry and the benchmark-feature journeys. |

A release reuses the commit's successful push build while its artifacts last
(one day) and otherwise rebuilds. Digest and provenance checks are only part of
the [release evidence](architecture/operations/deployment-and-release.md#release-evidence)
a production release records.

Each `ci` and nightly job's summary lists its lanes with status, duration, and
the run, attempt, job, and tested SHA; a lane after a failure reads `unreached`.
`ci complete` adds a partial timing report while it is itself still running.
For final elapsed time, runner minutes, and phases of any run, including
nightly, run `python3 .github/scripts/ci_report.py run <run-id>` after it ends.

Every job that runs tests also keeps a `cases-<job-id>-<attempt>` artifact for 90
days, with one file per lane naming each case by surface, package, target, and
environment. The lane summary lists the cases that failed, were skipped, or were
collected but `unreached`. Equal totals can hide a swapped, skipped, or missing
case, so compare identities instead of counts:

```bash
gh run download <run-id> -p 'cases-*' -D <dir>
python3 .github/scripts/ci_cases.py compare <expected.json> <dir> [<environment>...]
```

It exits 1 unless every required lane exited 0 and every expected case passed. No
workflow runs the comparison.

Every `ci` shard job, including `gate:typescript` and `gate:rust:journeys`, runs
on a GitHub-hosted `ubuntu-24.04` runner alongside the hosted image and SDK
platform jobs. A complete gate is therefore eight parallel `ci` jobs, and
nightly runs the same eight plus the isolated Postgres checks. Every job starts
after selection with no warm-up job, restores one Rust cache (`test`, `clippy`,
`napi`, or a per-architecture `image-*`), and lets Cargo build whatever is still
missing. One selected job per cache saves it after success. Pull requests
restore main's cache and save in their own scope; main updates the shared cache
for future pull requests. CI
sets no linker: Rust links with rustc's platform default, except the arm64
image build, which `scripts/build.sh` links with lld.

### Checks and codegen

Select by affected owner, including any generated consumers. A file extension
alone does not determine the lane. The TypeScript SDK check builds native
addons and covers SDK sources, integration types, the support desk app and
examples. For a local SPA change use the affected UI tests. Add `ui:check`
when required or when type, component or boundary coverage is missing.
It runs separately in CI and is outside `gate`. Credit only checks actually
executed by an aggregate.

```bash
mise run fmt:check                       # Rust formatting without edits
mise run check                           # workspace gate including lints
mise run py:format py:lints              # affected Python SDK sources, tests or scripts
mise run py:typecheck                    # affected Python SDK stubs, exports or typing
mise run ts:typecheck                    # affected TypeScript SDK, support desk or example types
mise run ui:check                        # SPA and browser test types, unit, component and boundary tests
mise run codegen:check                   # TS wire types, browser contracts, error codes, theme tokens
mise run codegen:regen                   # regenerate every consumed output from source
```

| Gate | What it enforces |
|---|---|
| `lints` | Workspace Clippy policy from `Cargo.toml` `[lints]`, including `unwrap_used` and reasoned suppressions |
| `check:deps` | Crate boundaries on the resolved graph: client tier, PyO3 scope, test tooling out of production, Skald foundation edges, one Arrow/DataFusion stack, AWS-LC-only Rustls, no test seams in the shipped server |
| `check:tenant-isolation` | Query and server code reach tenant tables only through `TenantConn`; RLS itself is proven by Postgres readiness |
| `check:storage:drift` | Storage credential and tenancy guardrails |
| `check:py-wheel-no-testing` | The production `wyrd-sdk-python` wheel does not expose `wyrd.testing` |
| `codegen:check` | Generated outputs match their sources |

Python `.pyi` stubs are authored, not generated; `py:lints` and `py:typecheck`
prove them. The OpenAPI document is served at runtime from `GET /openapi.json`
and is not a checked-in artifact; prove an OpenAPI change with
`mise run test:principals:integration`
(`crates/wyrd/wyrd-testing/tests/server_transport/pg_openapi_contract.rs`). Runtime
MCP catalogs are proven by their owning MCP tests, not by codegen.

## Family lanes vs. gated journeys

Two independent axes decide where a test runs. They are often confused.

- **Which binary or capability-owned module** it is in decides **which lane**
  runs it. This is the only thing that registers a test.
- **`#[ignore]`** keeps a test out of its default family lane. `mod pg_tests`
  is source organization only; mise does not interpret module names.

Family lanes run every non-ignored default-feature test in their crates and
provision Postgres where any owned crate needs it. The Vala lane also enables
`bifrost-oracle/test-support`, which that crate's integration target requires.
The Wyrd lane leaves out `wyrd-storage`'s object-store tests, which
`test:storage:matrix` and the cloud storage lanes run against their services.
When it selects `wyrd-testing`, it also runs the ignored
`pg_router_smoke::console_configured_origin` with `WYRD_PUBLIC_URL` set.
Other feature-specific and external service journeys keep explicit lanes.

Bifrost's own lanes pass `--include-ignored`, so an ignored test still runs
there. Marking a test `#[ignore]` excludes it from the default family lane, not
from Bifrost.

`mise run test:ingress:journey` owns the public HTTPS gateway proof. It needs
`caddy` on `PATH` and fails at once, naming it, when Caddy is missing. Under one
Postgres lifecycle it runs `scripts/server/test-sdk-transport.py gateway`
(Rust, Python and TypeScript application traffic, HTTP/2, terminal gRPC
trailers, trusted and untrusted upstreams), then the ignored
`pg_router_smoke::public_stream_disconnect_releases_its_query` control and
`pg_router_smoke::gateway_stream_disconnect_releases_its_query`. Neither `gate`
nor CI provisions Caddy, so run it after any ingress or streaming change.

`mise run test:gateway:coding-clients <client>` owns the stock coding-CLI proof
for `claude`, `codex` and `antigravity`. It needs the exact CLI version named in
`scripts/server/test-coding-clients.py` and Linux `strace` on `PATH`, and fails
naming whichever is missing, so no routine lane runs it. It traces every process
the client starts and fails on a connection to anything but Wyrd. Against a controlled supplier it completes one
session with a client-initiated summary and interrupts another mid-stream. Run
`claude` after changing native Messages ingress or the Anthropic adapter,
`codex` after changing native Responses or its tool contract, and
`antigravity` after changing native GenerateContent ingress or the Gemini adapter.

## Fixtures and harnesses

By default, `wyrd-dev-fixtures::PgFixture` owns one isolated ephemeral database
per test. Only [eligible Rust SDK journeys](#tenant-isolation-for-rust-sdk-journeys)
may opt into sharing a deployment across nextest processes.
The Compose superuser `wyrd_test_admin` plays the DBA: it alone creates and
drops databases, hands each one to the ordinary `wyrd_platform` login, and runs
the per-database setup in `scripts/postgres/test-database-setup.sql` for the
separate `wyrd_tenant` login. `wyrd_platform` migrates each fixture database,
as `wyrd-server migrate` does; neither serving login can create databases.
`PgFixture::attach` lets child processes reuse the parent's database without
remigration, reseeding, or cleanup authority.

`wyrd-testing` owns `WyrdTestCluster`, production-shaped server and
multi-process fixtures, Forge fixtures, Bifrost telemetry capture, and the
capability-target Bifrost journeys. Do not replace them with globally
serialized shared-container fixtures or in-process engine substitutes.

Storage tests use RustFS, Floci GCP and Azurite. Run `mise run test:storage:matrix`
for local coverage, including GCS XML multipart uploads. The GCS create-only
test runs against real GCS because Floci 0.14.0 ignores the XML
`x-goog-if-generation-match` header. Unit tests never need credentials.

## When a test fails

Every lane runs with `RUST_BACKTRACE=1` and `--no-fail-fast`, and the journey
lanes run all seven capabilities before reporting. You should get the complete
set of failures from one invocation — if you find yourself rerunning a lane to
discover the next failure, something has regressed in the harness.

On a panic inside a journey, the harness also prints what the installed
production telemetry saw: every span the tracer marked failed with its scrubbed
attributes and trace id, the span names that finished, and the non-zero metric
series. This is why an assertion on a number is diagnosable — the span tree that
explains it prints alongside it.

Two things the lanes deliberately do **not** do:

- **Run in parallel.** `--test-threads=1` is forced. The telemetry recorder and
  subscriber are process-global singletons and the capabilities share one
  Postgres lifecycle; more threads produce failures that are artifacts of that
  sharing. Run a lane in the background rather than widening it.
- **Keep the database.** The Postgres fixture is a temp instance torn down at
  the end of the lane, so there is no post-mortem SQL. Anything you need after
  the fact has to be asserted or printed during the run.

## Writing a test

Before adding a test, identify the plausible production regression, the gap
in existing coverage and the cheapest tier that can observe it. Reuse existing
proof first. Extend a case or parameterize related inputs before adding another
setup. Separate cases when triggers, isolation or independent observation
require it. Multiple acceptance criteria can share a journey. An existing
failing test can be the regression test for a fix.

Prove shared behavior at its owner. Exercise caller-specific wiring and outcomes
on each required surface. For example, test filter combinations at the query
owner and the applied filter, visible results and Back behavior in the real
browser. Preserve required negative cases, per-surface journeys, independent
expected values, active measurement controls and read-budget checks under
[repository rules](AGENTS.md#testing). Never remove coverage to shorten a run.

Tests are maintained as product code. A reader must be able to understand the
user behavior, setup, action, and expected outcome in one pass without tracing
through unrelated helpers or knowing the task that introduced the test.

Prefer the most ergonomic public surface that represents how a user actually
works. A test that passes only through awkward setup, private APIs, internal
state inspection, or a test-only workaround is evidence of a product or
harness gap, not a successful user journey. Fix that gap or move the assertion
to the internal tier that owns it.

Follow the `AGENTS.md` code rules, and these rules specifically:

- **A test must assert.** A test that calls another test and prints a marker
  proves nothing, silently pays that test's full runtime a second time, and
  lends its name to behavior it never checks. Eleven such tests existed in the
  redux oracle group and were deleted.
- **A test must not name a plan.** Task, case, and hypothesis identifiers
  (`T13`, `P27`, `D85`, `H1`) are meaningless once the plan closes and send a
  reader hunting for a document that may be private. Describe the behavior.
- **A test must read as behavior.** Keep setup proportional, call the owning
  public API directly, and assert typed outcomes. A helper earns its place only
  when it removes genuine repetition without hiding the action or expectation.
- **A test must demonstrate the intended ergonomics.** Do not preserve an
  awkward public workflow merely because it can be made to pass. Client-facing
  tests are executable examples of the API Wyrd intends users to adopt.

Python tests use top-level `def test_*` only — never `class TestFoo:`.

### Client-facing tests (Rust, Python, TypeScript SDKs)

SDK tests are the product's public examples. Review every client-facing test
against this checklist:

- [ ] **One story per file, one outcome per test.** The test name states what
  the user gets (`agent_answer_passes_its_verifier`). A story uses the same
  file name, test names, and fixtures in all three SDKs.
- [ ] **Checked-in YAML only.** Cards come from `fixtures/cards/<story>/` at
  the repository root. Test code never builds or edits YAML, JSON, digests, or
  URLs.
- [ ] **Deployment-shaped server.** The session `WyrdTestServer` exports its
  address and key the way a deployment's environment does; SDK and CLI calls
  resolve them without arguments. Only a credentials test passes them.
- [ ] **A second principal is an explicit client.** A test acting as anyone
  but the session administrator builds a `WyrdClient` from that principal's
  key and passes it as the surface's one `client` argument; a state acting as
  a Service is created with that client (`WyrdState.from_path(path,
  client=...)`) and starts Bifrost with no identity argument. Server URLs,
  credentials, and gRPC URLs go only to the `WyrdClient` constructor, and no
  test switches principals by editing the environment.
- [ ] **Public surfaces only.** Public SDK modules, the in-process CLI
  functions, exactly the six sanctioned test controls (`flush_bifrost`,
  `wait_for_baseline`, `make_binding_due`, `hold_publications`, and for
  contended process memory `occupy_hosted_memory` with
  `wait_for_hosted_waiters`), the language hooks below, which back approved
  journeys that no public API can drive, and the server's credential
  fixtures for principals that are not Service accounts. A Service or Agent
  runtime key comes from its family's Service account, created through the
  public `Principals` surface holding `workload`, and its client selects the
  workload root; a Role beyond it is assigned through `Principals` and takes
  effect for a client built from the key after the assignment. No private or extension import,
  subprocess, raw HTTP, SQL against server tables, digest computation, YAML or
  JSON parsing of results, sleep, or polling loop.

  Python and TypeScript (camelCase there: `projectUsage`,
  `removeSettledExecutionRow`):
  - `project_usage`: runs the usage projector, which otherwise runs every
    minute, until every published summary is recorded, so a usage read
    reports the rows just accepted.
  - `remove_settled_execution_row`: deletes a settled execution's
    scheduling row, standing in for terminal-state cleanup no production
    owner performs yet, so inspection reads the execution from its retained
    records alone.

  TypeScript only:
  - `backdateUsagePricing`: moves a tenant's pricing revision months
    earlier, standing in for the months a revision waits before it applies.
  - `withdrawPlatformPermission`: withdraws one platform resource from every
    platform administrator's grant, so a live console session is refused
    that capability on its next read.
  - `bifrostReadDecisionCount`: counts a tenant's retained Bifrost read
    decisions; a before/after pair measures the reads a page caused.
- [ ] **Readable without repository archaeology.** The test body shows the
  user action and typed assertion directly. Support code uses domain names,
  stays close to the story, and does not force a reader through generic
  builders, nested wrappers, or implementation-detail fixtures to understand
  the behavior.
- [ ] **Setup is fixtures that return domain objects** (a `WyrdState`, a
  registered Card), not helper functions in the test file. The body acts on
  the SDK and asserts on typed results.
- [ ] **Errors assert one exact catalog code** on the raised `WyrdError`. No
  message matching, no "any of these codes".
- [ ] **Fixed, meaningful names.** No uuid or time suffixes; registering a
  fixture again is idempotent.
- [ ] **Value tables** use `parametrize` / `it.each` / a table loop with one
  assertion shape, never branching inside the loop.
- [ ] **Engine mathematics and internals stay in Rust tests**: PSI bins, SPC
  limits, judge scoring, cache and fence counters, audit staging.
- [ ] **Type-only checks are compile-time**: `expectTypeOf` in `*.test-d.ts`,
  `ty` fixtures outside pytest collection.
- [ ] **Written to be owned.** Fixtures, fixture YAML, `conftest`, and
  `tests/support` are minimal, realistic, typed, and named for the domain.
  Fixture YAML reads as the Card a user would author.

### Tenant isolation for Rust SDK journeys

Only explicitly selected, client-only Rust SDK journeys with the same server
configuration may share one real bound `WyrdTestServer` and one ephemeral
Postgres database. A short-lived parent owns both for one bounded group in
one invocation. Keep each test independently named, selectable and reported
by nextest. A standalone run keeps its own deployment.

- Provision a fresh tenant and Service key for every attempt, including retries.
  Preserve the original principal type and grants. Never recycle a tenant or
  expose keys in logs, reports or a production endpoint.
- Each case must work alone, reordered and alongside its peers. Verify that
  one tenant cannot list or read another's data. No case may depend on another
  case's setup or progress, or force publication for the group.
- Keep dedicated deployments for direct database access, server controls,
  global counters, cold state, pressure, faults, restart and recovery. Retain
  isolation if shared caches or background workers change the proof, or if
  sharing slows the lane.
- Fail the affected selection if shared setup fails. Never silently start a
  replacement server. An ordinary test failure leaves unrelated cases runnable.
  On success, failure or cancellation, the parent reaps its children, shuts
  down the server and releases its database without disturbing other invocations.
  Report cleanup errors alongside test failures.

## Where to look next

- `crates/wyrd/wyrd-testing/tests/README.md` — tier-1 binaries, their modules,
  and how to add a journey.
- `crates/vala/bifrost-oracle/tests/README.md` — the tier-2 rule and its
  subsystem groups.
- `AGENTS.md` — test tiers, coverage requirements and assertion review.
- `benchmarks/README.md` — the benchmark experiments, their records, and
  baselines.
- `mise.toml` — every lane, with a description on each.
