# FIX_REQUIRED — Requirements and protected execution

The protected route cannot enforce customer rule revocation, and queued execution accepts work before it checks the complete rule selection. Keep the feature disabled pending correction and an integrated rerun.

## Subject and limits

Reviewed the working tree of bohmian-ai/wyrd against base and HEAD `3cd77b26e4386263fc3727d50254f4dce8ec2a96` and the supplied “Wyrd: Requirements and protected execution” text, SHA-256 `7112736799f7f764553f03ab18f5fc92047220b62b0816ebcbe8d6d064ddf602`. Before adding these reports, the 93 modified and untracked files had fingerprint `79b447786ebbcc8bc5943babfebc19e05676c6a76e2161559373840f56cfdba2` (SHA-256 over sorted distinct repository paths from git ls-files -m -o --exclude-standard, each followed by NUL and the binary SHA-256 of its contents). No staged changes.

This is a source review with independent cross-checking and existing run logs. There is no immutable candidate, approved task packet or set of task verdicts to establish acceptance provenance or test-first ordering. No new test runs in this review. The findings below are code-path deductions. The closure scenarios in [the remediation task](W1-W7-R1-requirements-and-protected-execution.md) distinguish them from measured failures. All source locations below are relative to the reviewed repository. Server paths start at `crates/wyrd/wyrd-server/src/`.

## Release blockers

1. **F01 · MISSING · W5, REQ-06, 10–11. Protected runs cannot enforce customer rule access.** `crates/wyrd-spec/src/protected.rs:20` and `components/protected.rs:414–478,495–581` bind a customer subject to a fixed private run. The request and publication lack customer rule and set pins. The projection discards the upstream execution ID and generates a public one with no durable link. A caller retaining subject access and publication eligibility can still read the projection after losing a selected rule. A private service principal cannot establish the caller's rule authority. The integration test revokes publication instead. Preserve the approved customer selection and a restricted execution link, then enforce current source grants on each relevant operation.

2. **F02 · INCORRECT · §5, REQ-03–05. Queued admission happens too early.** `components/verification/service.rs:1037–1109` stages inputs under run authority. `verification/submissions.rs:279–307` resolves the parent pair and `crates/wyrd/wyrd-sql/migrations/20261221000002_requirement_readiness.sql:4` omits rule and set dependencies. The worker first compiles them at `verification/runner.rs:799–819` using accepted authority. A caller missing member access can get queued work and persisted inputs before an eventual failure. Direct execution checks earlier at `service.rs:790`. Require complete authorization and readiness before staging or accepting work. This finding concerns admission, with no demonstrated unauthorized engine execution.

3. **F03 · INCORRECT · REQ-06, 11–12. The raw output exposes the source digest under different grants.** `components/cards/requirements.rs:382` populates the configuration digest and `verification/results.rs:345–360` serializes the full requirements into Bifrost execution outputs. `crates/vala/vala-bifrost-redux/src/oracle/mod.rs:4666` scopes verification rows by execution parent. A reader retaining applicable parent and sensitive-output privileges has no equivalent rule check on this path after rule revocation. Keep the digest behind source authorization. This concerns the digest, with no evidence of plaintext rule disclosure.

4. **F04 · INCORRECT · REQ-09–10, 13. Protected credentials expire in service.** `components/protected.rs:118–144,177–195` reads the two token files once and reuses those bearer values indefinitely. The default tenant access lifetime is five minutes in `crates/wyrd/wyrd-auth/src/issuance.rs:71`. Rotating the files leaves a running replica using expired tokens. Publication, inspection and execution then return unavailable. Renew or safely reload the separate credentials.

5. **F05 · MISSING · REQ-09. Exact protected run grants cannot be assigned.** The run check at `components/protected.rs:495` names a public UID excluded from ordinary Cards by publication at lines 359–371. Exact role validation at `crates/wyrd/wyrd-auth/src/roles.rs:62,91–96` uses only ordinary Card identities from `crates/wyrd/wyrd-sql/src/queries/cards/get.rs:44`. This forces broader grants covering sibling versions. Recognize exact published identities for the relevant operation only.

6. **F06 · REGRESSION · REQ-09, §2. Revoking a failed publication can reserve an ordinary Card.** At `components/protected.rs:351–380` only enablement locks and checks the name. Both branches call the upsert at `crates/wyrd/wyrd-sql/src/queries/protected.rs:45`. After an ordinary name collision, revocation can insert a disabled reservation even though publication never succeeded. `components/cards/service.rs:1895–1910` then rejects a fresh same-pin declaration of the existing ordinary Card. Revoke only an existing matching publication under the same lock.

7. **F07 · INCORRECT · REQ-05. Mapped checks disappear from stored-spec consumers.** The traversals in `crates/wyrd-spec/src/card/verifier/mod.rs:133–178` visit ordinary requirements only. Registration can create a baseline for a compiled mapped drift check at `components/cards/service.rs:1947`, but `verification/fitter.rs:375` looks it up in the uncompiled spec and cannot find it. That can leave the Verifier unready. See also `components/cards/resolve.rs:516,608` for group outputs and baseline validation and `crates/wyrd-spec/src/graph/composition.rs:315` for Agent traversal. Use a common traversal for both authored forms.

8. **F08 · INCORRECT · REQ-05–06, §5. Projection changes execution semantics.** `crates/vala/vala-verify/src/blocks/engine.rs:3136–3168` replaces every referenced reason with the outcome name and drops detail. A later check consuming the previous verdict reason at `crates/vala/vala-verify/src/blocks/scope.rs:356` can change its decision solely because the statement became a reference. Server drift counts at `verification/engines.rs:76` also consume detail. Preserve native values for evaluation and apply access policy before disclosure or persistence.

9. **F09 · MISSING · REQ-06–07, 11. History has a separate lifetime.** The SQL migrations ending in `000001_requirement_history.sql:3` and `000003_protected_executions.sql:15` create independent JSON copies without a native expiry or purge connection. `crates/wyrd/wyrd-sql/src/queries/requirement_history.rs:25,81` reads these independently of native retention. Conversely, `components/cards/requirements.rs:96,205,329` requires active sources for history and statement restoration, potentially hiding otherwise retained results. Use native retention and historical grant rules, independently of new-run readiness.

## Additional corrections

10. **F10 · INCORRECT · REQ-06–07. Repetition can make results unreadable.** At `components/cards/requirements.rs:317–329` every occurrence contributes all source references before the 10,000-entry cap at line 55. A hundred checks on one rule selected through a hundred single-member sets produce 10,100 lookup entries for 101 pins. Deduplicate identical complete pins before bounded lookup while validating all distinct assertions.

11. **F11 · DRIFT · REQ-04, §7. Generated types accept invalid authoring.** The decoder in `crates/wyrd-spec/src/card/verifier/mod.rs:814–860` requires exactly one form. Derived schemas and `sdks/wyrd-sdk-ts/wyrd/src/card-types.ts:10759` make both properties optional and permit a null reference. Publish mutually exclusive forms from the schema owner and regenerate clients.

## Acceptance matrix

FAIL includes missing proof. PASS is limited to the indicated scope of available evidence.

| Obligation | Implementation and verification evidence | Result |
|---|---|---|
| REQ-01–02, W1 core | Requirement and set specs, typed slots, registration and PostgreSQL composite and sibling tests | PASS for exercised cases |
| REQ-03, W1 access | Registry visibility is exercised. Queue admission misses the same checks, F02 | FAIL |
| REQ-04, W2 | Runtime decoding and round trip covered in part. Generated contract contradicts decoding, F11 | FAIL |
| REQ-05, W2 | Composite selection tested. Mapped consumers and native reason semantics diverge, F07–08 | FAIL |
| REQ-06–07, W3 | SQL occurrence and paging tests cover duplicate inserts. F01, F03, F08–10 and E01 remain | FAIL |
| REQ-08, W3 | Native identity exists. Isolated set-only and version-only changes and interruption proof incomplete, E01 | FAIL |
| REQ-09, W4 | Allowlist and wildcard checks exercised. Exact grant and collision paths fail, F04–06 | FAIL |
| REQ-10–12, W4–5 | Isolated origin and allowlisted projection exercised. F01, F03–04, F09 and E02 remain | FAIL |
| REQ-13 | Trust, providers, injection, operators and sentinel limits documented in architecture/protected-execution.md | PASS for documentation |
| REQ-14, §2, W6 | Rollout gate and unchanged PR example exercised. F06 and E03 remain | FAIL |
| §5, W7 | Native decision cases partly exercised. F08 and E04 remain | FAIL |
| §§7, 9 | Generated surfaces and focused checks exist. F11 and E05 prevent acceptance | FAIL |
| §§1, 9 exclusions | No new hosted review policy, catalog, billing, certification or benchmark deliverable identified | PASS |

## Verification limits

Existing logs in `/tmp/wyrd-req-tests-last.log` show five selected requirements tests and five unchanged PR example tests passing, with 661 filtered out in each run. The unfiltered spec and engine logs show 880 passing plus three failures and 111 passing plus three failures respectively. Failures concern citation precision, abstention and policy fixtures. Integration Clippy flagged four truncating casts in pg_citation_index.rs. A filtered pass does not clear those checks. No equivalent clean-base run establishes attribution. See E01–E05 in the remediation task for outstanding evidence. No release approval, code changes or deployment occurred in this review.
