# TASK-001 remediation review subject

- Repository: `/home/thorrester/Documents/GitHub/wyrd-worktrees/verdict-response-mapping`.
- Original base: `958d367f31700be3a896d9f12a17770afe77a211`.
- Prior candidate: `005fe6dde788ddd8364d5f294b5cbba0ee59655a`.
- Current candidate: `5bb5039c6f36a50b5c0a0f1a33d0885094a3e02a`.
- Latest range: `git diff 005fe6dde 5bb5039c6`; cumulative range: `git diff 958d367f3...5bb5039c6`.
- Prior candidate is an ancestor; no patch correspondence adjustment is needed.
- Original approved packet: `SPEC-verification-agent-evidence-context` revision 6, `tasks/TASK-001-external-mcp-registration.md`, assigned REQ-011/012.
- Prior review and remediation: `../task-001-005fe6dde-20261121/`, stable findings FIND-TASK-001-1 through -4.

## Current authority and evidence

The user supplied the untracked packet and existing uncommitted architecture as authority. They are left intact. The citation scope addition is recorded explicitly in original-task R1.3 as a maintainer decision and reflected in the current owning architecture. It is reviewed as directed work, not relabeled as an independently discovered defect. The current handoff excludes three `verification_capacity` failures and eight saved-login tests requiring an unavailable identity service from remediation scope.

SHA-256 at review start:

| Input | SHA-256 |
|---|---|
| Packet `spec.md` | `84da10fd7c1e15fa019a5607cf43635b5b3fef1f32d6cfef7c17146a386d1fc8` |
| Original task with R1 evidence | `12781888c9723c0ae0f8b98e34fcbf4979c926bc77666ca4fe885f53511e8d70` |
| `architecture/wyrd-design.md` | `84a134c54c0822fd47a8c2c1c002e730c1be8c5d070cd86cfba9693c70c5f88c` |
| `architecture/wyrd-security-posture.md` | `e2710a85f114136cd44366dd28e750c5d27012e8ce78b06ddffe98fca4f8ae28` |
| `architecture/bifrost-design.md` | `7c461b7cec9dfffdfe153ae73361bab923bbd1369ac73fa96e1b94cdde428dfa` |

## Navigation and assignments

- Fresh `r1_security`: prior security findings and impacted credential/destination/token failure paths; `task-review-domain.md`.
- Fresh `r1_citations`: material citation scope addition across Skald, Vala, loader, hosted validation, contracts and SDK/docs consumers; `task-review-citations.md`.
- Fresh `r1_validator`: independent prior closure, applicable repository rules, proof/coverage, all proposals and final reconciled verdict; `findings-validation.md` and `verdict.md`.

Navigation: `ExternalMcp::authorization` now runs the official SDK metadata/configuration/exchange steps on a single discovery; protected-server fixtures contain authority-change and reflected-secret tests. Citation flow spans `Citation` schema and quote validation, loader `quoted`, Skald `review_output` callback/loop, Vala `citation_reasons` and required-citation classification, hosted `TenantEvidence::validate`, then stored canonical results and SDK projections. Existing sharing-policy journeys assert a misquote, correction and retained quote on all three SDKs. This map guides review and is not a coverage claim.

All Cargo-backed commands must run sequentially. The validator has the initial lease. Existing source and generated artifacts are immutable; only review reports and any remediation packet may be written. TDD violations remain separate from behavioral acceptance.
