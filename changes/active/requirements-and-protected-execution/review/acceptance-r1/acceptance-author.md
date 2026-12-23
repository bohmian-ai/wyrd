# Spec 01 · W1–W7 R1 acceptance authorship

**TASKS_PROPOSED.** Independent test authorship only. The maintainer runs focused tests centrally and records results separately. No runtime verdict, production changes or authorization to implement follows from this record. The supplied Spec 01 (SHA-256 `7112736799f7f764553f03ab18f5fc92047220b62b0816ebcbe8d6d064ddf602`) and [validated corrections](../working-tree/W1-W7-R1-requirements-and-protected-execution.md) govern this pass. The packet contains no separate local spec or design file. Retain the existing [remediation evidence and limits](../working-tree/remediation-review.md).

## Source

HEAD `3cd77b26e4386263fc3727d50254f4dce8ec2a96`. Maintainer's dirty starting tree `fcc111aba58dc4b997561f73674a06602b966053320e2168c21922384bbfa033` (107 paths). Test-only candidate `c352deb56fb4c507bd01440876ad60f83661bd943f52d4b2b2c29002e15f1f52` (109 paths). Each uses sorted modified and untracked paths excluding this change's review directory, concatenating each path, NUL and binary SHA-256 into SHA-256. The two additional paths are previously clean integration modules. The other three files were already untracked. Formatting and `git diff --check` completed locally. Diff checks alone omit untracked files.

## Acceptance additions and controls

The following observations extend the original R1 list. The expected failures are predictions pending the central run. Server paths below are relative to `crates/wyrd/wyrd-server/tests/integration/`. Unit assertions are in `crates/wyrd-spec/src/card/verifier/requirements.rs`.

- **REQ-04, W2/W6, F11.** Unit lines 434–484 decode both claim forms, preserve round trips, reject null in either field, both and neither, then require the offending nested option to survive deserialization. An otherwise valid code check controls for unrelated refusal. Expect the generic untagged mismatch on malformed input. Reuse `pg_verification_routes.rs` lines 2611–2630 for actual HTTP field diagnostics, absent refused Cards and valid declarations.
- **REQ-03, W1.** In `pg_openapi_contract.rs` lines 1725–1746 compare the served oneOf length to the registrable catalog, retain Repository, and check both new enum names and corresponding concrete schema alternatives. The earlier 15-versus-17 failure was a stale expectation. Expect success with the served contract. Inspect the stale count in `envelope.rs` separately.
- **REQ-09–11, W4/W5.** In `pg_protected_requirements.rs` lines 571–587 and 758–779 the authorized publisher first publishes the valid private root. A separately named binding replaces only its unmapped fanout check ID with an absent ID. Expect the same safe refusal as an unavailable binding, including on subsequent revoke, without exposing the ID or sentinel. The existing empty-fanout run checks the genuine check with zero occurrences. Expect erroneous success at publication before correction.
- **REQ-02–05, §5.** In `pg_requirements.rs` lines 149–232 the bound SDK resolves a real normalized set. Capture SQLx statements inside the resolver span touching wyrd.cards. One and 500 selections must return the same full manifest with two reads. Adding one direct pin costs 1,001 references after expansion and must refuse after one read. Expect two reads before correction. The controls fail on lost capture. A final stale duplicate must also fail. Inspect accumulation separately for cloning before the guard. Unit lines 371–430 check 500 distinct pins with reversed mapping order, each statement and lineage, then change only the last UID. Retain the existing two-set provenance check. Functional coverage cannot prove indexing or allocation bounds.
- **W6 ordinary compatibility.** In `pg_verification_routes.rs` lines 3090–3105 the queued inline Verifier must retain the literal code reason on its named invocation. Blanket sanitization would lose that reason. Existing direct and queued detail checks compare retained evidence. This does not measure inspection query cost.

## Focused commands

Use the repository server worker and managed database setup. Require all four named cases in each grouped selection and the protected case in its own lane. A missing case, skipped run or fixture failure cannot establish RED or GREEN.

```sh
mise exec -- cargo nextest run --locked -p wyrd-spec --lib --no-tests=fail -E 'test(=card::verifier::requirements::tests::nested_check_diagnostic_survives_claim_selection) or test(=card::verifier::requirements::tests::occurrence_requires_exactly_one_claim_form) or test(=card::verifier::requirements::tests::reversed_bindings_preserve_each_exact_pin_at_the_limit) or test(=card::verifier::requirements::tests::compiles_in_order_and_preserves_sources)'
mise run build:server
mise exec -- scripts/postgres/with-test-postgres.sh -- bash -c 'mise run db:migrate:all:inner && cargo nextest run --locked -p wyrd-server --features test-support --test integration --test-threads=1 --no-tests=fail -E "test(=pg_requirements::external_requirement_pin_does_not_bind_to_submitted_sibling) or test(=pg_openapi_contract::card_contract_publishes_typed_lifecycle_and_problem_shapes) or test(=pg_verification_routes::verdict_declarations_validate_before_persistence) or test(=pg_verification_routes::details_preserve_retained_execution_evidence)"'
mise run test:requirements:protected
```

## Outstanding proof

Reuse R1's prior F01–F11 and E01–E05 observations only at their recorded revisions. Recheck on the accepted candidate. E02 still lacks demonstrated gateway, analytics, export and log coverage with private markers, positive controls, operator access and applicable counts or cursors. No aggregate upstream memory admission, concurrency measurement, invocation lookup cost or fail-closed older-record proof is established here. The selection SQL count cannot detect excess in-memory copies. F09 depends on native lifecycle support. The existing Scribe fixture capacity and Node startup failure, E05 complete affected suites, format, strict lint, isolation and schema checks remain separate. No benchmark or load was generated.
