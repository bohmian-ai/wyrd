# task-review-domain-security.md

**Recommended disposition: FIX_REQUIRED — verification evidence**

Reviewed `ea2c9e59e...17b387824` against platform-console spec revision 4. Excluded the maintainer-directed lint change in `1817809c0`.

## Boundary assessment

| Boundary | Assessment |
|---|---|
| RT-4 browser sessions | Existing journey evidence identified |
| RT-6 recovery and key retirement | Existing CLI and HTTP evidence identified |
| ADM-1 grant compilation | Shared catalog and enforcement tests identified |
| STORE-2 historical access | Revocation and retained-history tests identified |
| READ-1–3 catalog budget | Assertions verified at 1 and 50 bindings |
| PERF-2 Oracle | Candidate-specific execution evidence missing |

## DOMAIN-01 · P2 · EVIDENCE_GAP

**Authority:** `spec.md:199–202`, `acceptance.md:355–356`.

**Location:** `crates/vala/vala-bifrost-redux/src/oracle/planner.rs:103`, `profile.rs:296`, `mod.rs:4744`.

The candidate changes Oracle’s parent-scope classification. These changes introduce no visible PostgreSQL, Scribe, object-storage or Vault waits. However, TASK-002’s recorded verification at lines 152–168 does not establish that the existing warm Oracle measurement ran against this candidate.

`crates/wyrd/wyrd-server/tests/integration/pg_principal_roles.rs:3592–3681` already supplies the cold lookup, warm-cache and submission controls.

**Minimal correction:** Run and record `pg_principal_roles::console_transport_controls` against the pinned candidate. No production change or benchmark is requested.

## Catalog budget

`pg_principal_roles.rs:2020–2202` verifies measured-subject cardinality, compares bearer and cookie requests against their authentication baselines, asserts zero handler SQL and Bifrost submissions, and compares grant snapshots. The recorded execution reports PASS.

## Review limits

This is a read-only evidence and implementation assessment. I did not rerun the tests or independently investigate security bypasses. Consequently, this report cannot certify the full requested security boundary. The proposed finding requires independent validation under `$wyrd-task-review`.

No files were modified.