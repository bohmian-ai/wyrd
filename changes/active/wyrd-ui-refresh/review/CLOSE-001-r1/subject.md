# CLOSE-001 review subject

- Repository: `/home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-ui-refresh-CLOSE-001`; branch `close001/integration`.
- Base: `b857207b502a463b5b922ea3687e615afa54c75b`.
- Candidate and initial HEAD: `aa3d20f1e16fa4d2d17180d602222824530a9ea3`; initial working tree clean.
- Range: `git diff b857207b5...aa3d20f1e` (191 files).
- Approved spec: SPEC-wyrd-ui-refresh revision 6, supplied main-worktree authority.
- Candidate task evidence copy is absent. Supplied main task and state records are available; locating newer evidence is pending.
- Writes restricted to this review directory; no candidate/source edits or mutating verification commands.

## Navigation and assignments

| Reviewer | Boundary and navigation | Report |
|---|---|---|
| behavior-rev | Complete requirement matrix, policy lifecycle/cache/admission, contracts/projections and general repository rules. Spec tenant_policy → server TenantPolicies → SQL tenant_policies; consumers Cards/RUM/OTLP/Gateway/verification/publications; admin SQL/server/TS tests. | task-review-behavior.md |
| storage-domain-rev | Physical facts, custody/recovery, usage/storage-time/estimates, retention and read budgets. RecordedObjectStore → server inventory/outbox → Bifrost storage/usage/Forge → UsageReports and policy measurement. | task-review-storage-domain.md |
| gateway-invariant-rev | Concurrent target/action budget state, admission/reservations/settlement, fallback/capture, SDK projections. Spec → invocation/ledger/usage → gateway_admission SQL. | task-review-gateway-invariant.md |
| pr-oracle-system-rev | PR flat history/writer and verification isolation, fifth outbox lane/recovery, Oracle pruning/sort/timeouts and consumers. | task-review-pr-oracle-system.md |
| ponytail-rev (fresh after discovery) | Independently validates coverage and every proposed finding; reconciles verdict matrix. | findings-validation.md |

Domain, invariant and system specialists cover materially changed persistent tenant/accounting data, concurrent quota state, and failure/recovery paths. Separate broad repository and maintainer specialists would duplicate primary coverage; primary retains ownership, maintainability, cross-tier rules and unassigned seams. Validator reassesses applicability.

## Input fingerprints

| Input | SHA-256 |
|---|---|
| `/home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-ui-refresh/changes/active/wyrd-ui-refresh/spec.md` | `97cb7adad4843dd57aaf5ad1675fea25299e0973c9bf0d3ca3691e4126761d86` |
| `/home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-ui-refresh/changes/active/wyrd-ui-refresh/tasks/CLOSE-001-server-storage-foundations.md` | `f95a3a153f958debab802134313cffc88a2c87167a06318ad5d5cd51bc090671` |
| `/home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-ui-refresh/changes/active/wyrd-ui-refresh/closeout-001-state.md` | `f39e71e0622dbe2213d3852cbfdeefb30064dab78d5c7cdc65d1c151f615860d` |
| `/home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-ui-refresh/changes/active/wyrd-ui-refresh/design/closeout-001-disposition.md` | `039c7091beb192463f28ed01fbd437dc12f4a4110a265b004e5379376c26a090` |
| `/home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-ui-refresh/changes/active/wyrd-ui-refresh/design/closeout-001-resource-accounting.md` | `84d667830acc3bfaa4f073ce6d02e762f599ac908d250f4eec32dde75dd568f7` |
| `/home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-ui-refresh/changes/active/wyrd-ui-refresh/design/closeout-001-runtime-sql-proof.md` | `d0b869bcb08585c1da6b7751e225ffd16c7d303849349411429b2bab0e6b54c9` |
| `/home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-ui-refresh/changes/active/wyrd-ui-refresh/design/closeout-001-schema.md` | `2d0be3600cf0914fe7937f79213e7321e13058db9041cb16a833df20e03ad83a` |
| `/home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-ui-refresh/changes/active/wyrd-ui-refresh/design/closeout-001-storage-recording.md` | `0c248ea16660666c51c05fb3d4cfc0266069ba6e4e60e55ff46d53937a8deff8` |
| `/home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-ui-refresh/changes/active/wyrd-ui-refresh/design/closeout-001-tenant-policy-flow.md` | `73964625d7d265b97752afbd2db3514e9720030a04b3133c911ada1ecc03eb93` |
| `/home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-ui-refresh/changes/active/wyrd-ui-refresh/design/closeout-001-tenant-policy.md` | `7eab7bb82f85924ddb3ade6b30f45c5a8d2dfad89714e84e49bb51b369ece653` |
