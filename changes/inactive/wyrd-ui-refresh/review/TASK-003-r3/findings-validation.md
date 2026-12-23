# TASK-003 r3 findings validation

PASS

Candidate: 4e35358b7409e414e309fa2030c5f93a3920a6f0.
Prior candidate: 1ca8045d7b6c155ad6387d9438d431d29d31eb96.
Cumulative task base: bcf54e2bcf82007d0e020af2151313c19cdea55d.
Approved contract: SPEC-wyrd-ui-refresh, spec.md revision 4.
Original task: changes/active/wyrd-ui-refresh/tasks/TASK-003-saved-analytics.md.
Remediation: review/TASK-003-r2/TASK-003-R2-query-proof-and-python-shapes.md.

This focused remediation review independently checks the two remaining r2
findings and affected paths in git diff 1ca8045d7 4e35358b7. The prior candidate
is an ancestor, so no rebase correspondence is needed. The merged r2 records
are context, not implementation changes. The maintainer-designated revised
wyrd-task-review skill governs this review. Population union, rejected FIND-10,
and narrowed FIND-13/15 remain settled. Discovery was not restarted.

## Finding closure

### FIND-TASK-003-13 — CLOSED

The previously confirmed EVIDENCE_GAP is remediated within REQ-011, S04c and
implementation-plan.md Maintainer hard rule 2's narrowed count requirement.

The real browser journey at
crates/wyrd/wyrd-server/wyrd-ui/src/lib/ui-pages.integration.test.ts:4540
now receives the existing server fixture. Its two saved charts use identical
SQL and bindings. The counter at line 4567 explicitly selects ui.tenant, the
tenant seeded by the browser fixture at lines 207-229, rather than the
server's default tenant. Actual cumulative Bifrost counter deltas assert:

- Opening the dashboard with both panels adds one read, line 4585.
- Changing to the 15-minute range adds one read, line 4595.
- Moving, resizing and adding a panel in the unsaved draft adds zero reads,
  line 4610.

The existing HTTP execute and browser /run assertions remain. Saved layout
assertions at line 4621 now also verify the resized height and the resulting
position of the added panel. Existing stale-save, draft retention, duplicate
and unshared-reader assertions remain intact.

This is the connected production browser/BFF/server path. analyticsTap at
line 4518 forwards actual requests and responses; it does not fabricate
results. The ui fixture starts the production BFF against WyrdTestServer and
repository Postgres. The added probe argument at
sdks/wyrd-sdk-ts/native-testing/src/lib.rs:135 parses DataTenantId and delegates
to the existing tenant-specific owner. Omitting it preserves the original
default-tenant path and sibling Service count callers. The regenerated
sdks/wyrd-sdk-ts/testing/native.d.cts:133 projects that optional argument.

The unchanged counter owner at
crates/wyrd/wyrd-testing/src/server.rs:2506 settles staged audit writes before
counting retained bifrost.query.read_decision rows. retained_audit_rows at
line 2360 excludes the inspection principal, preventing counter reads from
counting themselves. Thus the assertions measure Bifrost reads rather than
only HTTP requests. The task's r2 remediation evidence records the exact
focused Dashboard command selecting one passed test and 40 skipped tests,
with the same 1/1/0 deltas. That supplied execution evidence and inspected
assertions close the gap. No cancellation or supersession proof is added to
the accepted scope.

### FIND-TASK-003-15 — CLOSED

The previously confirmed VIOLATION is remediated within REQ-030 and the Python
directory's precise-stub rule, limited to shapes added by this task.

sdks/wyrd-sdk-python/python/wyrd/analytics/__init__.pyi:382-444 now declares:

- Required grant subject and level, optional include_dependencies, and the
  existing auth.BindingSubject account/group discriminated union.
- Optional copy revision/title/association and required maintainer requests.
- Revision summaries and their list envelope; reference entries, including
  the literal wire key from, and visible/hidden reference envelope.
- Explicit access grants and access envelope with optional association.

The revisions, copy, references, access, grant, revoke and set_maintainer
signatures at lines 524, 553, 580, 593, 606, 623 and 637 use those declarations.
Required keys, nested members, wire names and discriminants match
crates/wyrd-spec/src/analytics.rs:1041-1051, 1089-1134 and 1184-1230.
BindingSubject reuses its existing owner at
sdks/wyrd-sdk-python/python/wyrd/auth/__init__.pyi:91. The integration test at
sdks/wyrd-sdk-python/tests/integration/test_saved_analytics.py:96 now types
its grant subject accordingly, preserving its runtime value and assertions.

The unchanged PyO3 analytics owner decodes these requests into the Rust wire
types and serializes responses into Python values; no runtime model or
durable behavior is introduced. Genuinely open result values and problem
details remain open as the narrowed ruling permits. The task records passing
py:lints and py:typecheck, including correction of the test subject caught by
typechecking. No fixture framework or production changes are needed.

## Regression scope and carried evidence

The remediation changes only the connected browser assertions, test-only
tenant probe and its generated declaration, authored Python stub and one test
annotation, plus evidence/review records. No production server, client runtime,
wire owner, authorization, storage, query planner or UI behavior changes.
Affected probe consumers retain the optional-argument default, and Python
signatures preserve existing method names and wire semantics. No new wait is
added to a production execution or query path.

Prior r2 source-backed acceptance remains applicable: governing revision 4,
population ruling, production dependencies and previously accepted assertions
are unchanged by this range. Population and FIND-1 through FIND-9, FIND-11,
FIND-12, FIND-14 and FIND-16 stay closed; FIND-10 stays rejected. The existing
Service count and four-read-cap evidence is preserved. No new material
defect, affected-boundary gap or speculative correction was retained.

Authority checked for this scope includes root and SDK AGENTS.md,
changes/spec-driven-development.md, agent_docs/maintainer-style.md,
agent_docs/rust.md, TESTING.md, the original task and r2 remediation, the
approved requirements, implementation-plan.md rulings, Saved analytics in
architecture/wyrd-design.md, Saved analytics access in
architecture/wyrd-security-posture.md and Oracle population ownership in
architecture/bifrost-design.md. Unchanged primary/specialist evidence from
the prior rounds is carried forward rather than rediscovered.

## Verification limits

The supplied candidate lint evidence at
/home/thorrester/Documents/GitHub/wyrd-worktrees/review-TASK-003-r3-lints.log
ends with completed workspace/server Clippy commands and exit 0.
git diff --check 1ca8045d7 4e35358b7 passes. HEAD remained the candidate above.

Fresh attempts of the exact focused Dashboard command, mise run py:lints and
mise run py:typecheck stopped before tests/checks executed: mise could not
create its trusted-config symlink under
/home/thorrester/.local/state/mise/trusted-configs while parsing
mise.local.toml, reporting Read-only file system (os error 30). No fresh runtime
pass is claimed. Acceptance uses the supplied task execution evidence and
independent source inspection within the explicitly allowed sandbox limit.
No setup workaround, benchmark, broad journey suite or source edit was made.

Both remaining findings are closed. No validated blocking finding remains.
