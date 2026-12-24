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
