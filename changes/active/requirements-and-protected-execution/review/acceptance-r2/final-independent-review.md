# Spec 01 R2 final independent source review

**The direct-source revocation finding is addressed in the current source.** The combined candidate still requires central execution evidence. This is a static review. No builds or tests were run by this reviewer. Central runtime results and the final candidate fingerprint are separate evidence and remain pending here.

## Scope and method

I reviewed Spec 01, the R1 findings and validation, the R2 author record, the current requirement loader and SQL, result projection and history handling, Oracle restrictions and cache keys, protected execution and publication paths, and the changed owner and integration tests. I inspected the source independently and made no production or test edits.

## Finding

### R2-FINAL-01 · Direct responses could restore a revoked statement

The earlier candidate restored statements from the compiled snapshot after awaiting the engine without refreshing authority. The current `run_direct` refreshes the authenticated principal after the await, rechecks `verifier:run` for the exact Verifier, and uses `authorize_compiled_requirements` to check the exact compiled rule and set pins before staging or returning the result. Both HTTP and MCP pass the authenticated token wrapper to the execution owner. An unavailable source or expired authority causes refusal. This addresses the source finding by inspection.

The new `direct_execution_rechecks_source_after_sandbox_wait` test holds the sandbox admission gate after compilation, waits for an actual sandbox waiter, revokes only the source role, then releases the gate and checks refusal without the statement or reason. Authorized runs before revocation and after regrant are controls. Runtime execution of this test remains pending in this review.

The adjacent run-grant recheck uses the same refreshed caller and the original exact Verifier scope. A failed check returns refusal before result staging or delivery. The gated test revokes only source access. A run-grant-only revocation during the wait has no separate executed test in this review.

## Narrow source observations

- `retained_output` constructs the same field projection as `redact_output` for outcomes with at least one registered lineage. It clears registered statements and digests, replaces reasons with outcome labels, removes captured values and derived evidence, and strips citation text, step output and call provenance. The stored check, lineage identities and ordinary inline statements remain for authorized inspection. The equivalence test checks the constructed outcome fixture with one registered lineage and an inline control. Its fixture has no steps or evidence, so it does not independently exercise every populated field.
- The stored output marker is present when any executed requirement has lineage. The Oracle rewrite masks the entire `output` Variant on non-SYSTEM scans for marked rows, before user expressions and parent-row restrictions. It walks subqueries as well as ordinary plan inputs. SYSTEM retains the original output for the server's source-authorized inspection. Optimized logical and physical cache keys distinguish SYSTEM from other readers, while the pre-bind template is rewritten for the current caller. Ordinary unmarked output stays queryable. Mixed deployments with an intermediate writer that omitted the marker are outside this proof.
- The checkpoint restriction checks projected and pushed-filter access to `execution_events.value` after logical optimization, including subqueries, and rejects non-SYSTEM access. Metadata reads remain available under existing row and table authority. The owner test includes wildcard, quoted-name, predicate and subquery controls. Runtime optimizer behavior and same-query cache warming still depend on central execution evidence.
- The loader limits set members in the scoped SQL before returning complete bodies, then checks selected expansion and bounded member iteration before the second lookup. Exact historical UID pins are stored independently, with preferred active identity used for unpinned lookup. The test seeds reused identity and covers same- and separate-batch resolution. The query's historical selection and visibility controls need the central PostgreSQL results.
- The queued integration test exercises actual downstream native-reason echo, authorized and revoked history and output access, and checkpoint restrictions. The publication test covers retained values, files, earlier URLs and revoked source grants. The protected journey covers scoped credentials and revocation during remote inspection. The direct tests check an authorized registered response and an inline control, plus the gated source-revocation path described above.

## Maximum registered-check comparison

`maximum_registered_checks_execute_like_inline_checks` registers 1,000 distinct rules with at most eight fixture writes in flight, then creates a registered Verifier and an inline Verifier with the same 1,000 assertion checks and input. Both executions must return a passed verdict and 1,000 passed checks in ID order. The registered result also checks each exact rule pin. The count matches both the selection and expanded-check limits. The fixture uses a 240-second execution timeout and no prewarmed Python workers. This is a bounded maximum-size behavior test with a meaningful inline control. It does not measure latency, heap use or SQL counts, and it does not verify that the asynchronously staged result was retained. It also does not compare the returned statement text for each index. Runtime success remains subject to the central run. The shared response helper caps the response body at 1 MiB, so any future expansion of the result shape may require revisiting the fixture cap.

## Limits

These observations do not certify the combined implementation. The central runs must establish compilation, SQL behavior, DataFusion rewrites, served API behavior and test execution for the final pinned source. The R2 author record identifies additional unproven feedback, telemetry, exports, cancellation races and memory bounds. The broader R1 E01–E05 scope remains subject to its original evidence limits. No release approval follows from this review.
