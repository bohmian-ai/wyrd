# Test suite and gate runtime

Status: finalized

This is the original design supporting revision 2. Use the [initiative roadmap](../roadmap.md) for current work and the [shared design](../design.md) for delivery decisions.

## Problem

Developers wait for repeated builds, deployments and real-time journeys after the Rust crate and feature changes. The [source inventory](inventory.csv) found 10,387 declarations across Rust, Python and JS/TS. Only a fraction require a live server. Test count alone cannot tell us which work controls completion.

## Desired outcome

The maintainer chose **under 60 minutes for a warm local full gate and end-to-end full CI**, including CI queueing and setup. Report cold local builds separately. Preserve observable behavior across all shipped surfaces. The maintainer confirms the current runtime exceeds the hour. No baseline run is needed. Acceptance requires **three consecutive successful warm local full gates and three consecutive successful full CI runs**, each strictly below 3,600 seconds. Count all required jobs through the last required check. Missing coverage invalidates a run.

The maintainer also set a **10–20% repository-wide test reduction target**. Track the net change in source declarations and independently collected cases separately. The [expanded reduction audit](reduction.md) maps 1,042 potential cuts out of 10,387 declarations, including 52 outright retirements and 990 consolidations. This estimate depends on coverage review. Preserve required proofs if the count falls short.

## Constraints and non-goals

Preserve actual server, repository Postgres, SDK, browser, packaging and platform boundaries where promised. Retain tenant isolation, statement and index proofs, fault handling, eventual visibility, restart, capacity and duration-sensitive behavior. Keep scheduled qualifications and live credentials in their existing scopes. The design and specification introduce no new benchmark, migration or production behavior.

## Architecture and end-to-end flow

A developer runs the existing full gate or a scoped task. CI uses the same task owners, selecting affected consumers on scoped changes and every required lane on full runs. Each checkout prepares compatible builds once. The runner starts the services required by the selected journeys, keeps fixtures within the lifetimes below and reports failures through cleanup. Compare executed cases against the expected coverage before evaluating elapsed time.

### 1. Outright test deletions

The maintainer agreed to [retire 37 whole tests and three parameter rows](retirements.md) subject to confirming that each surviving proof protects the same behavior. The [second pass](reduction-candidates.csv) found 15 further whole-test candidates for the same review. Keep disputed cases. Keep the three disputed SQL cases and the fixed trace key counts. Remove [eight Rust SDK reruns](sdks.md#eliminate-repeated-work-first) and one MCP rerun only in the aggregate while preserving scoped and standalone selection.

### 2. Test consolidation

[Start with eight integration groups](journeys.md) that can take 45 server starts to nine. The broader list could take 162 starts to 59, including the first eight. These groups account for 98 fewer named tests. The [additional cases](reduction.md#where-the-cuts-come-from) could remove 892 more declarations by sharing assertions and setup. Each survivor owns a coherent journey or value table and its named assertions. Keep full process isolation for recovery, telemetry, cold state, pressure and global counts. Retain the exact trigger when migrating a selector.

### 3. Harness and setup reuse

[Python and TypeScript](language-journeys.md) can potentially share 35 starts across seven deployments while retaining individual test names. [Fixture ownership](fixtures.md) stays local to the shortest safe lifetime. Docker is normally per wrapped command. [Installed CLI](other.md) is the first infrastructure priority given its prior 28m10s result. Reduce 11 Compose projects to two, three packed TS installs to one and six dispatch windows to two while preserving fresh processes, empty databases, CLI migrations and real restart behavior. Keep these units separate from server starts.

**[Server reuse](harness.md) is opt-in for independent client-only Rust SDK journeys.** A short-lived parent starts one real bound Wyrd server and owns its database for a selected group. Each nextest process receives a fresh tenant and Service key for its attempt. The parent shuts down the server after the group exits. A standalone test can still start its own server. Four support desk cases could use one deployment. Ten more may fit the same configuration. Four Experiment tracking cases could use a second deployment. Together that would take 18 starts to two. Across all three SDKs and journey consolidation, the [combined estimate](journeys.md#full-candidate-inventory) is **215 starts to 68, or 147 fewer** if all candidates qualify. Keep server-control and global-probe tests independently deployed.

### 4. Monorepo best practices

[Route by actual consumers](monorepo.md#routing-after-the-crate-split). Preserve full coverage and standalone commands. Share compatible build prerequisites, maintain one local Cargo owner and repair locked tool setup. Resolve the [Oracle feature gap](bifrost.md#establish-what-runs-first) and fail explicitly on missing required database connections or fixtures. A skipped case earns no time saving.

### 5. CI workflow after the crate split

**Scoped changes.** Classify the input before traversing dependencies. An analytics test runs against its real server without triggering unrelated images. A moved browser or image journey still reaches every environment that executes it. Shipped server and explicit packaging inputs retain the affected builds. Check what Bifrost verification actually covers before using the shortcut for a shared crate such as the outbox. Compare scoped jobs and executed cases against independently identified consumers.

**Full changes and nightly.** [Partition Rust family work](workflow.md#distributing-rust-family-tests) by package across compatible existing workers. Keep each required case once per environment, the same gate assignment on both workflows and nightly's additional checks. A missing partition must fail the run. Balance by last required finish including queue, setup, builds and cleanup. Narrower PR selection cannot establish the full CI target.

## Evidence and rationale

- [Workflow history and census](workflow.md) distinguishes older CI observations, current static evidence and unknown runtime. The successful October full PR took 72m39s. Its Rust journey job took 68 minutes. The December run failed in tool installation before testing.
- The 24 direct Postgres wrappers in the declared local gate include 11 in one task. Docker is normally scoped to the wrapped command. Template cloning avoids repeating migrations, but the advisory lock covers the copy and each independent server still opens its own pools and starts application services. Measure clone waiting, copy, boot, body and drop separately before changing synchronization.
- [Per-file inventory](inventory.csv) includes hypothetical single-file CI impact. Of 284 Rust test files outside src, 142 individually select both image families. This is a PR iteration opportunity, not a forecast of the fraction of PRs affected.

## Decisions and alternatives

**The maintainer chose opt-in tenant isolation for client-only Rust SDK journeys.** A bounded group may share one real server and database. Every test attempt, including a retry, receives a fresh tenant and Service key. Keep independent nextest names, selection and reporting. Database-per-test remains the default. A case must stay isolated if sharing caches, background work or deployment state could change what it proves.

**CI spending.** Optimize the existing runners first. The maintainer agreed to one additional runner for installed CLI journeys if the combined worker still exceeds its budget. Include the added queue, build and setup time when evaluating the split. Further spending requires a separate decision.

Keep reuse bounded to one invocation. A persistent pool would require resetting listeners, tenants, evidence, queues, snapshots and telemetry. Avoid global parallelism, automatic retries to green, per-package test-count quotas and migrating build systems. Consider narrower clone locking only after phase timings show material waiting.

## Standards conflicts

[AGENTS.md](../../../../AGENTS.md) forbids weakening tests to pass a gate. Any retirement requires explicit coverage mapping and review. [TESTING.md](../../../../TESTING.md#L351) requires one SDK outcome per test and mirrored stories. Keep separately named outcomes. The [fixture rule](../../../../TESTING.md#fixtures-and-harnesses) retains one database per test by default and now records the [approved Rust SDK exception](../../../../TESTING.md#tenant-isolation-for-rust-sdk-journeys). Keep the Cargo serialization rule and every required full-gate check.

## Implementation checks

Verify that [sharing a server](harness.md#keeping-independent-rust-test-processes) saves enough startup time to cover linking, discovery and tenant provisioning. Use the first post-change full runs to identify the slowest local phase and last CI job, and to determine whether the installed CLI runner is needed. Keep cases isolated if reuse weakens their proof or slows the lane.

## Handoff

[Specification revision 2](../requirements.md) is approved. The [reduction audit](reduction.md), [retirement map](retirements.md), [journey inventory](journeys.md), [fixture rules](harness.md#eligibility), [CI routing](monorepo.md#routing-after-the-crate-split) and [workflow acceptance criteria](workflow.md#proof-of-an-hour) support planning. The precise package assignment depends on compatible environments and observed completion times.

This revision records the design and required evidence. It changes no workflow or test implementation. The routing simulations and Cargo feature checks establish selection behavior only. No baseline or full gate was run.
