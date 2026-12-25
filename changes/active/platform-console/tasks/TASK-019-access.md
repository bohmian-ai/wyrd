---
id: TASK-019
kind: implementation
status: proposed
spec: SPEC-platform-console
spec_revision: 7
requirements: [ADM-1, ADM-2, RT-6, AC-5]
depends_on: [TASK-012]
---

# Assign scoped access and manage members

Use 012’s permission vocabulary with 002’s catalog and compiler. Apply the same compiler to `create_service_principal` and assignment. Supply access counts and invitations to 025.

**[Focused proof](README.md#focused-checks)** — Library checks for grant contribution. Focus `server_platform/pg_principal_roles`, Identity enrollment and Board. Reuse explicit grant and credential ceiling cases.

## Acceptance

1. **ADM-1** — Preview applicable and excluded operations for workspace and resource scopes including family, version, destination and connection. Reject empty assignments in browser and server. One cold catalog read, none for preview or fresh reuse.

2. **ADM-1** — Change a grant and observe affected results invalidate. Compare Card-only, execution-only, combined and denied callers on scoped lists, counts, direct reads, downloads and SQL. Keep audit independent.

3. **ADM-2, RT-6** — Invite, enroll, approve CLI access, select and suspend a member. Create a Service account with credentials alone or one scoped role. A family restriction grants nothing. Show the key once. Invalid assignment leaves no principal or key. Refresh affected counts once.

## Execution evidence

Base `deb0346c38a7da16f13c6062bcd4b80e992b8890`. No migration and no API route was added. The server already owned roles, assignment, account creation, invitations and suspension. It now also serves the three new pages as documents and accepts a create-only role write.

| Item | Proof |
| --- | --- |
| 1 | `A viewer reads People on the next request after an administrator grants a scoped role`: define a role, preview it at workspace, family, version, destination and connection scopes with no request sent, hold back an assignment that grants nothing, and read the catalog once in the whole session. `spa/lib/access.test.ts` covers the preview rules. `pg_principal_roles::account_creation_grants_only_what_its_scope_takes`: the server refuses the same empty assignments, and destination and connection scopes grant only their own operation. |
| 2 | The same Board case: one binding write rereads that person's access and the directory once each and nothing unrelated; the viewer's next request shows the members, and removing the grant refuses it again. Existing `pg_principal_roles` cases compare Card-only, execution-only, combined and denied callers over lists, counts, reads, downloads and SQL. `console_card_execution_split_and_revocation` adds audit-only and execution-plus-audit callers: `audit:read` opens no Card or execution, and reopening another caller's retained query needs both it and the query's own sources. |
| 3 | `the administrator invites a teammate who enrolls and approves a CLI sign-in`: invite through People, a link shown once, enroll, approve the CLI, select and suspend, and the CLI token is refused. `Service accounts are created with or without one scoped role and refresh their counts once`: credentials alone, a family restriction that is refused a Card read, one scoped role, a refused target that leaves no account, one POST and one directory GET per creation, keys shown once and kept nowhere, and suspension ending the key. The server case above checks that a refusal leaves no key row. |
| VIS-1 | `Access studies hold at 1280, 1440, and 390 in both themes`, compared with `design/new_style/{people,roles,service-accounts}`. |

The comparison found three defects, now fixed: a long key prefix ran out of the inspector and hid the part that tells keys apart, API keys sat below Roles for a Service account, and the New role inputs were misaligned. The study case now fails if the key section overflows.

Differences kept from the studies: search takes a whole username or email because the directory matches exactly, roles show the server's own descriptions, and sidebar entries wait for the pages that own them.

The Identity journey first failed because the server answered `404` for a direct load or reload of People, Roles and Service accounts. `SpaAssets::router` now serves all three, covered by `misses_invalid_slugs_and_unembedded_builds_never_return_html`.

### Round 1 corrections

| Finding | Correction | Proof |
| --- | --- | --- |
| Concurrent role creation could overwrite permissions | New role sends `PUT` with `If-None-Match: *`. The server inserts only if the name is free and otherwise answers `409 WYRD_SPEC_409_CONFLICT`; the earlier availability read is gone. A `PUT` without the header still creates or replaces, so SDK, CLI and MCP callers are unchanged. | `competing_role_creation_keeps_the_first_bundle`: a create meets an uncommitted competing insert, waits, gets `409`, and the first permissions stand. The viewer Board case checks the message and that no availability read is sent. |
| Role pickers stopped at 50 roles | The People filter and every grant form share `useRoleChoices`, which loads one page and the next only on "More roles". | `Role pickers reach roles past the first page of 50`: with more than 50 roles, the filter and the Invite form each send one read, then one more on request, and can choose the last role by keyboard. |
| Audit independence lacked proof | No behavior change. The permission matrix now includes audit. | `console_card_execution_split_and_revocation`, described in item 2. Existing `bifrost/oracle/profile.rs::profile_history_requires_reader_authority_and_current_source_rights` covers the same rule at its owner; it was not rerun. |

| Check | Result |
| --- | --- |
| `mise run dev:journey -- server_platform 'test(pg_principal_roles)'` | 30 passed |
| `flock /tmp/wyrd-identity-providers.lock env WYRD_UI_FILTER='the administrator invites a teammate' mise run test:identity:ui` | passed |
| `mise run ui:check` | 112 passed; two earlier runs hit the boundary test's 5 s limit under host load |
| `flock /tmp/wyrd-identity-providers.lock env WYRD_UI_VISUAL_OUT_DIR=/tmp/t019-shots WYRD_UI_BOARD_FILTER='A viewer reads People\|Service accounts are created\|Access studies hold\|Settings security studies\|Secrets adds' mise run test:board:ui` | 5 passed at `bc95c8665` |
| The same lane after the corrections, filter `A viewer reads People\|Service accounts are created\|Role pickers reach\|Access studies hold` | 3 passed; `A viewer reads People` failed because Chromium logs the intended `409`. With that one message expected, it passed alone |
| `mise run dev:journey -- server_transport 'test(pg_openapi_contract)'` | passed |
| `mise run codegen:check` | passed |
| `mise run dev:test -- wyrd-server 'test(misses_invalid_slugs_and_unembedded_builds_never_return_html)'` | passed at `bc95c8665` |
| `cargo clippy --locked -D warnings` for `wyrd-spec --all-targets`, `wyrd-server --lib --tests` | clean at `bc95c8665` |
| The same for `wyrd-sql`, `wyrd-server-platform`, `wyrd-server-mcp` (`--lib --tests`) and `wyrd-testing --lib --test server_platform` | clean |
| `cargo clippy` for `wyrd-testing --all-targets` | fails in untouched `server_registry/pg_card_declaration_route.rs:4687,4734` (`needless_borrow`) |

Reads for 025: `accessCountsQueryOptions` and `invitationsQueryOptions` in `spa/lib/queries.ts`.
