---
id: TASK-015
kind: implementation
status: proposed
spec: SPEC-platform-console
spec_revision: 7
requirements: [RT-7, RT-4, Q-3, Q-5, AC-1, AC-2]
depends_on: [TASK-012]
---

# Run the published quickstarts

Use 012’s final declaration surface and 004’s evidence routes. Derive snippets and downloads from runnable `examples/`. Reuse the existing setup and language examples, with no parallel snippet source.

**[Focused proof](README.md#focused-checks)** — Board for entry, skip, copy, download and return. Use the existing language example runners including `test:examples` for Rust at integration. Match the actual files and commands against the [twelve paths](../design/new_style/quickstarts/review.md).

## Acceptance

1. **RT-7, RT-4** — Open from sign-in and Home, switch language, skip and resume. Confirm trusted origin and workspace, no embedded credentials, working protected return and sign-out isolation.

2. **RT-7, Q-3** — In clean Rust, Python and TypeScript environments run YAML and native verification without external models. Edit the failing case to pass. Inspect both retained IDs for the correct versions and reopen a shared investigation.

3. **RT-7, Q-5** — In each language repeat Bifrost registration, insert and flush a fresh ticket and read that row. Configure telemetry in a fresh process, emit and shut down. Find that new span in the correct workspace.

## Candidate evidence (base `deb0346c30`)

No migration, new dependency or Cargo feature.

**One source** — `examples/quickstarts/{python,typescript,rust}/` is the starter. `spa/features/guides/starter.ts` bundles those files with `examples/setup-check/*.yaml` and derives the snippets, commands, full-file copy and ZIP from them. Only the README's example server and workspace are replaced, with this console's origin and the session's workspace.

1. **Entry and return (RT-7, RT-4)** — Board `Getting started published files and return`, against the embedded server: sign-in link, protected return, all twelve copied files and run commands, ZIP bytes against `examples/`, no session value in the download, no clipping at 390 px, skip to Home, resume the same guide, and a clean start for the next person after sign-out.
2. **Verification (RT-7, Q-3)** — `test_quickstarts.py::test_starter[python|typescript|rust]`: from a clean directory run the published install, device login and both verification guides. Failed, then the documented edit, then passed. Each retained execution is read back with its named requirement and exact versions (`1.0.0` from YAML, server-assigned `0.1.0` from native). The Board case follows the guide to both results in Verify and reopens one through a short link as another person.
3. **Bifrost and telemetry (RT-7, Q-5)** — same test: register twice, read back each run's new ticket ID, then find exactly one new `hello` span under `hello-wyrd` in environment `development` through the workspace's span search.

**Artifacts** — this commit's production wheel (checked by native module hash), packed npm tarballs and the crate by path, resolved by uv, pnpm and Cargo in place of a registry release. `cargo install wyrd-cli --locked` is the one published command not run: the built `wyrd` is on PATH instead.

**Found by the clean runs and fixed**

| Defect | Correction |
|---|---|
| `state.configure()` failed on every fresh `wyrd-ai[otel]` install: OpenTelemetry 1.46 moved a private class that `wyrd/otel.py` imported. The lockfile holds 1.42.1, so existing tests pass. | The check compares the class name and imports nothing private for logs. |
| `/t/{tenant}/getting-started` returned 404 from the Rust host on direct load. | Route added in `http/spa.rs`, with its unit case. |
| Starter files extracted over edited ones kept the old Rust result: the ZIP dated every file 1980, so Cargo saw no change and reran the stale binary. | The ZIP carries the download time, asserted in `starter.test.ts`; the clean-run copy gets fresh times too. |

**Differs from the mock** — setup exports `WYRD_SERVER_URL` and `WYRD_TENANT` before login, because a saved login supplies credentials but not the server the SDKs call. Programs also print the execution ID, and ticket IDs are new on every run.

**Open for release** — `wyrd-ai` 0.4.2 on crates.io needs `bohmian-parquet-variant` 60.2.0; the registry holds 60.0.0. The Rust run applies the workspace's `[patch.crates-io]`. Until that crate is published, the Rust starter cannot build from crates.io.

**Checks** — `mise run test:quickstarts`; `test:board:ui` filtered to the case above, `Home independent sections and selection recovery`, `Workspace shell keeps navigation` and `Rust deep link, ambiguous cookies`; `ui:check`; `fmt:check`; `py:lints`; `ty check`; `test_observe_surface.py`; `test-detect-changes.sh`; the `http::spa` route test; Clippy with `-D warnings` on `wyrd-rust-examples`, `wyrd-server` and `wyrd-testing --test server_platform`. Clippy on every `wyrd-testing` target reports two `needless_borrow` errors in `tests/server_registry/pg_card_declaration_route.rs`, inherited from the base and unchanged here.
