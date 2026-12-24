---
id: TASK-011
kind: delivery-group
status: superseded
spec: SPEC-platform-console
spec_revision: 6
requirements: [RT-1, RT-2, RT-3, RT-4, RT-5, RT-7, VIS-1, STORE-2, AC-1, AC-2, AC-3, AC-4, AC-5, AC-6, DATA-1, READ-1, READ-2, READ-3, PERF-1, PERF-2, AC-P, AC-I]
depends_on: [TASK-010]
---

# Run the guides and release the Rust-hosted console

> Scope only. [Plan this group as ordered slices](../design/delivery-sequence.md#execution-target-after-approval) before implementation.

Use the integrated candidate through 010, real first-owner entry, the final declarations and all registered routes. Follow the [quickstart matrix](../design/new_style/quickstarts/review.md) and [runtime and deployment](../design/ui-architecture.md#agreed-production-runtime). This group owns onboarding and integrated release verification.

Follow the [task handoff](../acceptance.md#before-starting-a-task) and
[approved requirements](../spec.md). Use the [study assignments](../design/delivery-sequence.md#study-coverage)
and [command key](../acceptance.md#command-key). Record proof in each journey.

Build `spa/features/quickstarts/` in the existing shell. TASK-003B owns distribution removal. This task verifies the integrated installation and closes the [transfer ledger](../acceptance.md#browser-assertion-transfer).

## Acceptance in delivery order

### 1. Start using Wyrd (RT-7)

Use `examples/` as source for credential-free UI snippets and downloads. Run the published files in clean Rust, Python and TypeScript environments via the existing example journeys. Compare YAML and native fail/edit/pass retained IDs, new ticket after schema registration, insert and flush, and a fresh span after configure/shutdown in Observe. Restore a 004 shared investigation and verify sign-out isolation. Check all twelve paths including repeat schema registration. A rendered ZIP proves none of these.

### 2. Verify the single distribution (RT-1/2)

Inventory every rail destination, shared link and callback. Compare anonymous, authenticated and denied deep links. Inspect the manifest, browser dependency graph, generated contracts, compiled SPA, signed bundles, MCP resources and official images. Verify absence of React Router, runtime SSR, Node application server, bundled NGINX, interactive MCP App, external UI exports and executors. Exercise internal rendering, headless discovery and both retained operations. Rerun every transferred browser assertion on this candidate. Missing, skipped or server-only replacements block integrated approval.

### 3. Release the same application (RT-1–3)

Inspect `docker/official/{debian,rocky}`, `deploy/`, `docker-compose.yml`, UI manifests, package scripts, CI and `mise.toml`. Use 003B’s single-process packaging and container harness. Verify clean images, process tree, rotated native certificates after restart, gateway HTTP/2 and authenticated encrypted upstream, sole loopback exception, spoofed proxy and Origin rejection, streaming disconnect and shutdown.

Preserve peer mTLS. Confirm no published UI, interactive MCP bundle, Node executor, SSR files, legacy links or runtime dependencies. Preserve internal rendering and headless journeys. Repeat `mise run test:identity:ui:container` and the release journey against each completed image.

Pass each release image’s immutable ID through 003B’s `WYRD_STARTUP_IMAGE_ID` to both startup and identity lanes. Record the running image ID, direct and gateway entry, cookies, provider continuity across restart, refusal, logout and bounded shutdown on Debian amd64/arm64 and Rocky amd64. Recheck document and referenced hashed asset on each native bundle and image. Exercise an old tab across deployment, including cache revalidation and missing chunks.

### 4. Exercise the integrated installation (AC-1–6)

Run the [four connected journeys](../design/delivery-sequence.md#evidence-that-crosses-workstreams) on the same candidate. Verify every rail destination and its return path against actual data. Repeat onboarding from entry and Home, including skip and protected return. Compare populated results in both themes and narrow layouts. Check OSS commercial silence and simulated recovery alongside GitHub. Repeat release compatibility checks on supported and rejected persisted state. Record exact revisions, commands, failures and limits for independent change review.

## Completion

The clean installation and upgrade checks pass with no runtime Node or bundled NGINX. The three guides produce inspectable results. After the last slice passes, submit the integrated candidate and existing evidence for change review.
