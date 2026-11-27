# Review subject

Base: `e4267375016073e74462c74babf1c6be0b6b669a`

Candidate: `c5f915fbcdbda461e997e9751a9779fdcdb12e3e`

Approved: SPEC-tool-discovery revision 2, REQ-030–035. Original task and proof are untracked local documents; frozen by SHA-256 below, not represented as committed candidate content. Unrelated dirty files are excluded from implementation diff.

```text
72209181b2fb92c377d2ec9a54210dd8400ab70d4ff004a07e62676908dda0e5  changes/active/tool-discovery/spec.md
df66086d66e62cde0fa681c12fc99075a5ecda9344af6ec12366b16de81e6358  changes/active/tool-discovery/tasks/TASK-009-compact-mcp-discovery.md
fe91a7a9d507d34de93f401d26a8d7651334fa1a5999b628877d97e8c7b828c1  architecture/wyrd-security-posture.md
ff3eaf52d3ac96a04dd6ee37cec617d023d5e35408d347c1728e6ce84346ca35  changes/active/verification-agent-evidence-context/spec.md
a2026d73340b6a16e2a654c946bfc6e5008432cb2ea817f1eb0349bbaaccfc44  changes/spec-driven-development.md
2a7168ccab42f89589576b21cd25b500a1ec66fcd45be2cd1a58c1050f7ab2e1  TESTING.md
```

Navigation: public handler/catalog `wyrd-server/src/mcp/{mod,discovery,gateway}.rs`; shared mechanics `skald-tool/src/discovery.rs` and contracts `wyrd-spec/src/discovery.rs`; hosted selection `verification/hosted/tools.rs` to `vala-verify/src/blocks/tools.rs` Dispatch/ToolSession, then Skald provider preparation/session journal. Tests: MCP discovery/verification/gateway/query journeys; Vala blocks_agent; Skald session_journal; server hosted artifacts/durable work; Rust/Python/TS fixtures.

## Boundary assignments

- behavior_rev: primary full REQ-030–035/scenario/evidence matrix and unassigned rules.
- domain_rev: public and hosted authorization, tenancy, exact external identity, source revocation, ToolBridge restrictions.
- invariant_rev: hosted dispatch limits/accounting, tracked task lifecycle/cancellation, recording/media, adapters and continuation. Covers system failure propagation in this bounded lifecycle; no separate system reviewer duplicates it.
- repo_rev: shared contract/mechanics ownership and reuse, cross-tier repository rules, docs, generated contracts and SDK consumers. Covers substantial abstraction changes; no separate maintainer reviewer duplicates it.
- ponytail_rev (fresh after discovery): independent coverage, applicability and finding validation.

No SQL production change or migration occurs in the candidate; security reviewer traces existing permission/domain dependencies rather than selecting a separate SQL reviewer. Reported SDK capacity-driver test deletions are an explicit maintainer scope decision. No implementation, staging, commit or merge is authorized by review.
