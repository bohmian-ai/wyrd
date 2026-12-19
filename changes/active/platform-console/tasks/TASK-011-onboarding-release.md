---
id: TASK-011
kind: implementation
status: proposed
spec: SPEC-platform-console
spec_revision: 4
requirements: [RT-1, RT-2, RT-3, RT-4, RT-5, RT-7, VIS-1, STORE-2, AC-1, AC-2, AC-3, AC-4, AC-5, AC-6, DATA-1, READ-1, READ-2, READ-3, PERF-1, PERF-2, AC-P, AC-I]
depends_on: [TASK-010]
---

# Run the guides and release the Rust-hosted console

Use the integrated candidate through 010, real first-owner entry, the final declarations and all registered routes. Follow the [quickstart matrix](../design/new_style/quickstarts/review.md) and [runtime and deployment](../design/ui-architecture.md#agreed-production-runtime). This task owns onboarding, removal of remaining obsolete artifacts and integrated release verification.

Follow the [task handoff](../acceptance.md#before-starting-a-task) and
[approved requirements](../spec.md). Use the [study assignments](../design/delivery-sequence.md#study-coverage)
and [command key](../acceptance.md#command-key). Record proof in each journey.

## Acceptance in delivery order

### 1. Start using Wyrd (RT-7)

Use `examples/` as source for credential-free UI snippets and downloads. Run the published files in clean Rust, Python and TypeScript environments via the existing example journeys. Compare YAML and native fail/edit/pass retained IDs, new ticket after schema registration, insert and flush, and a fresh span after configure/shutdown in Observe. Restore a 004 shared investigation and verify sign-out isolation. Check all twelve paths including repeat schema registration. A rendered ZIP proves none of these.

### 2. Retire the previous distribution (RT-1/2)

Inventory live navigation from every rail item, shared link and callback in the embedded application. Compare anonymous, authenticated and denied deep links and ensure no page calls a removed host. Inspect `wyrd-ui/package.json`, `react-router.config.ts`, `vite.config.ts`, `app/server/`, package exports, MCP resources and executor entry points. Remove remaining React Router, SSR, Node server, interactive MCP App, bundle, executor and external UI publishing paths. Keep React, Vite, internal reusable components, headless MCP discovery and both retained operations. Move retained human journeys to Rust before removing obsolete launch and publishing checks. No aliases or deleted behavioral coverage.

### 3. Release the same application (RT-1–3)

Inspect `docker/official/{debian,rocky}`, `deploy/`, `docker-compose.yml`, UI manifests, package scripts, CI and `mise.toml`. Replace SSR and NGINX launch and restart assumptions in `identity_ui_e2e.rs`. Verify clean images, process tree, rotated native certificates after restart, gateway HTTP/2 and authenticated encrypted upstream, sole loopback exception, spoofed proxy and Origin rejection, streaming disconnect and shutdown.

Preserve peer mTLS. Confirm no published UI, interactive MCP bundle, Node executor, SSR files, legacy links or runtime dependencies. Preserve internal rendering and headless journeys. Repeat `mise run test:identity:ui:container` and the release journey against each completed image.

Update `scripts/server/{startup-common,test-startup-identity}.sh` and the container selector to test each actual image ID. Remove the unconditional Debian rebuild and provider forwarding that starts Node from the product image. Keep provider forwarding in test infrastructure. Record the tested image identity and exercise human entry, restart, refusal and logout on Debian and Rocky.

### 4. Exercise the integrated installation (AC-1–6)

Run the [four connected journeys](../design/delivery-sequence.md#evidence-that-crosses-workstreams) on the same candidate. Verify every rail destination and its return path against actual data. Repeat onboarding from entry and Home, including skip and protected return. Compare populated results in both themes and narrow layouts. Check OSS commercial silence and simulated recovery alongside GitHub. Repeat release compatibility checks on supported and rejected persisted state. Record exact revisions, commands, failures and limits for independent change review.

## Completion

The clean installation and upgrade checks pass with no runtime Node or bundled NGINX. The three guides produce inspectable results. Submit the whole task for implementation review, then the integrated change for change review.
