# Spec 01 closeout recheck

**FIX_REQUIRED** · December 22, 2026

Two additional protected-result checks failed twice on the [previously accepted candidate](independent-closeout.md). The earlier review covered source revocation, subject retirement and overlapping execution requests. Those checks did not exercise these two cases. Reopen implementation acceptance pending the focused corrections below.

## 1. Concurrent protected reads can exhaust the application pool

With eight Wyrd application connections, a single protected result read returned HTTP 200 and the expected rule UID. Four simultaneous GET requests for that same result all returned HTTP 503 with `WYRD_REGISTRY_503_REGISTRY_UNAVAILABLE` after 5.006–5.007 seconds. The second run sampled PostgreSQL one second into the wait. Two sessions were idle in transactions after selecting the protected projection. A subsequent sequential GET succeeded with the original projection.

The [result handler](../../../../../crates/wyrd/wyrd-server/src/components/protected.rs#L776) retains its tenant transaction while awaiting the manifest. For a nonempty selection the [resolver](../../../../../crates/wyrd/wyrd-server/src/components/cards/requirements.rs#L259) acquires another connection from the same pool. Readers can hold the remaining connections while waiting for a second one. Long-lived listeners also use connections. A separate two-connection startup attempt never reached readiness and supplies no read-path evidence.

Pass the existing tenant connection through result authorization, including source resolution and the publication check. Preserve the current tenant and grant checks. Add a concurrent read regression with a nonempty selection, the normal eight-connection pool and a successful sequential control. Require all four reads to return the same authorized projection without raising pool limits or timeouts.

## 2. Retiring a pinned rule hides retained protected results

An authorized administrator published a binding with one exact customer Requirement, executed it and read the expected projected rule UID. The native Card deletion route returned HTTP 200 and the rule became `deleted`. With the same token, subject and enabled publication, the previous result then returned HTTP 400 with `WYRD_SPEC_400_VALIDATION`. A new execution correctly failed. No grant or publication was revoked.

The [protected result read](../../../../../crates/wyrd/wyrd-server/src/components/protected.rs#L784) calls the same active-only resolver used for admission. The [retention contract](../../../../../architecture/protected-execution.md#L71) permits authorized historical reads against exact tombstones. The existing [subject retirement check](../../../../../crates/wyrd/wyrd-server/tests/integration/pg_protected_requirements.rs#L2420) covers a different branch.

Use the historical source lookup for result reads only. Authorize every pinned rule and set against current grants, retain exact UIDs even after name reuse, and keep active-only checks for publication and new work. Add rule and set retirement cases, compare the full retained projection, then revoke source access and require refusal. The reproduction directly exercised deletion of a single rule. Set retirement and deprecation require separate coverage.

## Evidence and scope

- Base `3cd77b26e4386263fc3727d50254f4dce8ec2a96`. The 131-path source fingerprint remained `aae6e06f32cd6cd24967c749d45d6ec8759939f750712340e6c871381929c37d`, excluding review records.
- The unchanged test binaries passed 31/31 in one serial run, including all five pull request examples. Both migrations passed. The earlier Python timeout did not recur. The checkpoint controls passed. The full repository suite was outside this recheck.
- The baseline CLI and Python SDK again listed ordinary Cards and rejected mixed listings. The existing rollout checks through forward recovery passed. The default-feature candidate binary had SHA-256 `375401448db47f112f9a21b779e833c9b2098a0862bac7fc0edb1d218e03544e`.
- The additional probes used a temporary copy of the rollout harness, disposable PostgreSQL 17, the real public server and a loopback fixture replaying an actual inline Verifier Card and native execution response. The probe logged HTTP observations, so its process exit code alone does not indicate acceptance. The four reads ran inside a single functional check. No simultaneous build or other test lane ran.
- Local evidence is in `/private/tmp/wyrd-closeout-recheck-31.log`, `/private/tmp/wyrd-closeout-recheck-probe.log`, `/private/tmp/wyrd-closeout-recheck-history.log` and `/private/tmp/wyrd-closeout-recheck-control.log`. The last probe is in `/private/tmp/wyrd-closeout-recheck-control.py`. These temporary files may expire.

No production code or repository tests changed during this review.
