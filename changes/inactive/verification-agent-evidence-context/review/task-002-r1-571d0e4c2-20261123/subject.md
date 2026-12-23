# TASK-002 first remediation review subject

- Repository: `/home/thorrester/Documents/GitHub/wyrd-worktrees/verdict-response-mapping`.
- Fixed candidate: `571d0e4c242d90896fa9c7c475152a149627cd34` (initial HEAD).
- Remediation starts: `57cb468b7f1771a56414c935938673d11f394f5d`, inclusive.
- Remediation baseline/parent: `a7338de8c08ca55fe88c287f2ec573bb2e74a620`.
- Prior reviewed candidate: `5f1b600a656332403d2a8639998e25a6105d8c71`.
- Original task base: `12c424aeb439ed209a5df845d7bf772ad8410486`.
- Prior review: `../task-002-5f1b600a6-20261122/` (verdict and findings-validation).
- Remediation/evidence: `../task-002-5f1b600a6-20261122/TASK-002-R1-content-identity-and-proof.md` (supplied working-tree version).
- Contract: supplied `../../spec.md`, revision 9 approved, REQ-010/013; original task `../../tasks/TASK-002-agent-tool-sources.md`.

## Review scope and correspondence

Read `git diff a7338de8c 571d0e4c2` for the remediation delta, `git diff
5f1b600a6 571d0e4c2` for prior-candidate affected paths, and the original base-to-
candidate range when needed for context. TASK-003 integration is an intervening
merge already identified in the remediation baseline. Do not restart TASK-003
review or unrelated discovery. Carry forward prior source-backed acceptance
evidence where changed dependencies/authority/assertions do not invalidate it.
Production crates, SDKs, fixtures and docs initially match the fixed candidate.
Supplied working-tree task/spec/architecture edits are read-only authority and
evidence. Review reports only may be written in this directory.

The maintainer explicitly waived benchmark work for this change packet and
remediation on 2026-11-23. FIND-TASK-002-9 is withdrawn/waived, not measured.
Do not reinstate it from older memory or spec wording. Findings 1–8 remain the
closure subjects. Preserve original and remediation TDD violations independently
of behavioral acceptance. No commits, pushes, source fixes or new implementation
are authorized by this review.

## Navigation map and assignments

- Selection/docs: `wyrd-spec/src/card/agent.rs` selected/McpSelection/ToolId.
- Mixed content: hosted `tools.rs` Invocation::remote/remote_output and registered
  MCP/provider journey assertions.
- Exact identity: external MCP registration UID comparison and delete/redeclare
  journey; existing tenant/connection/audit owners remain relevant.
- Session repair: SessionTurn.exchange/SessionExchange, loop append and replay,
  session conversion/journal assertions, public re-exports and session adapters.
- Public surfaces: Rust/TS root exports, type assertions, Python and TS real
  hosted journeys and their controlled MCP fixtures.
- Recovery proof: hosted registered-source retry and stopped-worker/replica
  recovery journey; per-attempt scope wording in architecture and projections.

One fresh ponytail-rev owns focused findings 1–8 closure, affected callers and
unchanged proof validity, repository/SDK rules, assertions and evidence, and the
integrated recommendation. One session specialist separately inspects the
material public session-memory shape/grouping change and affected adapters,
failure/cancellation and replay. Any genuinely new finding requires a separate
independent focused source check; the coordinator does not self-validate it.

No broad rediscovery or automatic benchmark is needed. Ask the coordinator
before Cargo; all Cargo-backed work in the shared checkout runs sequentially.

## Initial supplied-document SHA-256 fingerprints

- Spec: `249d6a54b92797b350f995211e40e810425f2b741f313069a58e0fa3fc64fff8`.
- Original task: `39de2c469c2f05e1442060053186d15de1e2cd913b2020a9ef5360cdf0683c33`.
- Task index/waiver: `421fd7820ee9438da80f01d5b4e2a250cf661b028dc2f8d6bade641e8426a1a1`.
- R1 task/evidence: `61e5975d5a29135c030fb28f28250dc5c2ca636d79365f1dac4b8d286e1af5a8`.
- Wyrd architecture: `3b3941b8a0353bbca355c92ddd1a8c22e1b0ea49eb1c699647cd7366af1c0174`.
- Security authority: `e5f246477c5516ed976f82450cc21b61891a8ca7c234250efc7aeaca457bcb0d`.
