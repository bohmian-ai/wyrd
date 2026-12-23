# Faster verification roadmap

Status: exploring

**Selected first change — [restore locked CI installation](../../active/ci-locked-setup/design/notes.md).** A fresh runner should reach its intended command with checksum verification enabled. This removes a setup failure before any test optimization is evaluated.

The rows below are independently useful outcomes. Select one change at a time within a row. The order suggests priorities and imposes no dependency between unrelated fixes.

| Outcome | First useful change | What must move together | Status |
|---|---|---|---|
| Reliable CI startup | [Restore clean locked installation](../../active/ci-locked-setup/design/notes.md) | Lock, referenced assets and consuming setup paths | Selected |
| Complete coverage | Restore ordinary Oracle integration discovery | Feature selection, family execution and ignored-lane reconciliation. Fix missing database and example prerequisites independently. | Open |
| Less time waiting on server setup | Fetch the live OpenAPI document once for 22 checks | Preserve labeled failures, live route requests and existing selectors. This can proceed locally independently of CI setup. | Open |
| Faster installed CLI journeys | Reuse Postgres across compatible Python invocations | Preserve fresh installs, empty databases and teardown. Package reuse and shared restart windows can follow separately. | Open |
| Less redundant test code | Retire verified duplicates and consolidate repeated inputs by behavior | Keep each survivor and its proof together. Review disputed groups separately. | Open |
| Faster SDK journeys | Try one compatible framework-owned group | Review the first consumer before expanding. Rust requires a separate four-case pilot with tenant, retry and cleanup proof. | Open |
| Smaller scoped PRs | Route a registry-only test edit without unrelated image builds | Verify the real server target and contrasting image consumers. Correct relocated journeys and shared Bifrost routing at their respective owners. | Open |
| Shorter full runs | Remove repeated SDK and MCP execution and compatible build work | Establish actual ownership and summarize execution before balancing Rust packages across workers. Preserve required results. | Open |
| Demonstrated sub-hour verification | Evaluate the integrated candidate against the [shared targets](design.md#release-and-verification) | Requires complete coverage and actual full workflows. Address the measured last finisher within the agreed budget. | Open |

The [shared design](design.md) preserves the approved scope. After setup, the recommended next change is restoring ordinary Oracle discovery so timing results include the required coverage.
