---
id: TASK-006
kind: implementation
status: superseded
spec: SPEC-test-gate-runtime
spec_revision: 2
requirements: [REQ-04, REQ-05]
depends_on: []
---

# Retire the reviewed duplicates without losing an assertion

Start with the 37 `original/delete` rows in the [candidate ledger](../../../initiatives/test-gate-runtime/research/reduction-candidates.csv) and the three additional [SDK parameter rows](../../../initiatives/test-gate-runtime/research/sdk-retirements.md). Use the owner and survivor pairs in the [retirement review](../../../initiatives/test-gate-runtime/research/retirements.md) and its linked server, verification, Bifrost, SDK and UI reviews. This task owns only that initial set. Expanded deletions stay with their owner groups.

## Acceptance

1. **A maintainer removes a redundant deployment or database fixture (REQ-05).** Begin with the routed HTTP, gRPC and verification proofs under `crates/wyrd/wyrd-testing/tests/`, then the Vala fixtures. Match both sides by input, actor, feature, target and assertions. Exercise the survivor through the original real boundary. Require the protected status, body and error metadata, actual downstream result for a minted token, tonic feature coverage, and refusal actors where applicable. A survivor that accepts an arbitrary server error, discards a failed join or skips a missing service cannot justify deletion. Preserve callers of exact selectors. Keep all three disputed SQL cases even after DSN repairs.
2. **A maintainer removes duplicate or ineffective local checks (REQ-04, REQ-05).** Inspect each remaining row at its linked owner. Show the retained literal, byte-array decode, lowercase encoding and negative ID cases in `crates/wyrd-spec/src/vala/`. Keep the three fixed key counts. For construction-only, self-counting or layout checks explain why a real regression could pass. For SDK, UI and docs rows verify the stronger check is collected with the same inputs. Keep disputed cases and mirrored stories. Report net deletions and parameter rows separately, including retained candidates and reasons.

Record the exact surviving selections and assertion locations in these entries. Use the matching `mise run` lanes from `test:wyrd`, `test:vala`, `test:shared`, `test:skald`, `verify:bifrost`, `py:test:unit`, `ts:test:unit`, `ui:check` and `docs:test`. Apply `fmt:check` and `lints` for Rust and the affected language format, lint and type checks. Preserve passing proof for every removed assertion or leave it in place.
