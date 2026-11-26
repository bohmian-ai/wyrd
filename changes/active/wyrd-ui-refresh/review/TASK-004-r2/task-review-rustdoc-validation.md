# Focused documentation validation

Disposition: CONFIRMED, residual FIND-TASK-004-7.

Subject: detached candidate 4184fb76f0f58fe3fe2fb90e34187a866e241a36; cumulative base 133a30034328be11a255e18d28c4d5dec1db5a24; prior candidate 34e9401cf19acca6fc9cc3745f428a412f081f86. This check is restricted to the three proposed documentation omissions in crates/vala/vala-bifrost-redux/src/usage/tests.rs. No additional discovery or runtime judgment is made.

## Authority and scope

Root AGENTS.md, Code, requires every new or changed Rust item to document possible panics with a Panics section and expressly blocks merge for missing rustdoc. agent_docs/rust.md:233-241 explicitly includes private helpers, test helpers and tests, and states that possible panics have a Panics section. The prior FIND-TASK-004-7 and TASK-004-R1-accounting-and-proof.md:118-127 already require the task's changed items to carry applicable Errors/Panics documentation. Both helpers are new in the cumulative task diff; the shredded-Variant test is newly added in remediation. This is incomplete closure of the existing mandatory gate, not a new product expectation or a subjective style recommendation. The proportionality rule does not require added runtime machinery here; a documentation-only correction suffices.

## Independent source check

CodeGraph supplied the current helper source and its caller relationships before direct diff inspection. The cumulative diff and prior-to-candidate diff establish task ownership and the new regression test.

| Item and location | Source-proven panic condition | Existing documentation | Result |
|---|---|---|---|
| batch, usage/tests.rs:38 | RecordBatch::try_new at line 48 returns an error for inconsistent fixture fields, array types or row lengths; expect panics. | Intent at line 37; no Panics section. | CONFIRMED |
| bytes_of, usage/tests.rs:52 | meter_rows fails or returns no metered summary at lines 59-60, or its entry count differs from one at line 61. | Intent at line 51; no Panics section. | CONFIRMED |
| shredded_variants_count_as_their_reconstructed_json, usage/tests.rs:332 | JSON conversion, shredded-layout construction or shredding fails at lines 339-344, or measured bytes differ from 30 at line 348. | Behavioral intent at lines 329-330; no Panics section. | CONFIRMED |

The helpers serve the meter's fixture construction and exact byte assertions. Their caller already relies on these fixture invariants, so the missing content can describe those existing invariants directly. The new test demonstrates the shredded-Variant regression through conversion, shredding and the shared meter. No numerical or functional defect follows from these documentation omissions.

## Smallest closure

Add accurate Panics sections to these three touched items, stating their existing fixture or assertion failure conditions. Preserve code and assertions. Source review establishes documentation closure; run the affected format and documentation/lint checks without introducing production changes or manufacturing historical test failures. Cargo was not run during this independent source-only check, preserving the shared sequential command lane.
