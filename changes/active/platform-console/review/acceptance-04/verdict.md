# TASK-001 · revision 4 · ACCEPTANCE_FIX_REQUIRED

The [behavior review](task-review-behavior.md), [deployment review](task-review-repo.md) and [independent validation](findings-validation.md) narrow both existing findings. Keep the task proposed. No product implementation or later task is released.

For Wyrd HEAD `72a548213f7b9a7476c654f0959038dda77a04fe` the [task evidence](../../tasks/TASK-001-transport-host.md#acceptance-correction--review-04) records the starting and test trees, test delta and commands. Including that evidence gives tree `3fed4e3aa18e665033a517d3105d39480dc3c3cf` with binary SHA-256 `f1f2be23239c7e5d7d9ca883d94239ba132ddccea25ac2d6f69b6ac9b9f6ccd9` against HEAD, excluding review 04. The behavior reviewer examined `ceb8f13a`. The subsequent 36 lines added only gateway controls, covered by the deployment reviewer and validator. No production changes were included.

Fresh Astra reviewers covered behavior, tenant selection, probes and client/deployment boundaries. A separate validator checked all proposals and prior closure. Existing domain and system review applies to untouched production ownership, with no new state or recovery logic to assign separately.

## What is established

Local HTTP clients reached both selected ports, wrote and read distinct rows and failed on refusal without dialing the other observed listener. CLI, retained MCP discovery and execution readback passed. The new tests caught unscoped browser, analytics and MCP upload paths, absent grant data and incorrect public-origin behavior. The controlled directory, seeded plan, submission counts and trusted-address checks passed. The shared drain test covers shutdown with work outstanding. The synthetic consumer cancellation and PostgreSQL LISTEN checks do not establish public stream cancellation.

REPO-3 closed after validation. The exact peer selector in [validation](findings-validation.md) ran one test and passed in 32.392 seconds (nextest run `7bf911a1-9d20-483a-90d7-4fb27eed90d1`). The production peer service was absent on the public listener and refused clients lacking a member certificate. The final tree and checksum matched the review pin.

## Remaining proof

- FIND-001-1, B2–3. Observe the machine exchange's typed workspace and first product call from a real saved login. Check mounted and retired operations against a pre-cutover method/path inventory independent of the candidate document. Demonstrate that dropping an operation fails.
- FIND-001-1, REPO-1–2. The gateway health checks passed with trusted TLS and rejected untrusted upstream TLS. All nine HTTPS SDK cases failed before gRPC observation. Use an isolated trusted client environment and per-request observations or a fresh gateway per case. Prove an actual public stream delivers before completion, then disconnect and observe owner cleanup alongside a drained control.
- FIND-001-3, B1. Drive the product SQL comparison with a successful real inventory plus authenticated fallback. Demonstrate rejection of missing inventory and extra directory work. Discovery currently fails before that assertion.

Only the absent native shared TLS listener qualifies for deferred execution. Verify one direct Rust authority before and after external rotation and restart, including unchanged-certificate rejection. Keep the next review focused on the missing observations and affected controls. Preserve the passing evidence above.
