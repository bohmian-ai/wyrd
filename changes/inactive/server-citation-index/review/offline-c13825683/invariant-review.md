## Invariant review — verified-source cache

**FIX_REQUIRED** — one proposed blocking finding for independent validation.

Reviewed `7583880a…c13825683`, focusing on `751cf414…c13825683`, against approved spec revision 1, REQ-001–003 and TASK-001 scenario 3.

### INV-01 — VIOLATION — Cached mounts bypass working-memory admission

[Evidence staging](crates/wyrd/wyrd-server/src/verification/hosted/evidence.rs#L435) writes cached bytes directly through Tokio `File::write_all`. Unlike the [download path](crates/wyrd/wyrd-server/src/verification/hosted/evidence.rs#L822), it obtains no working-memory charge. Tokio 1.52.3 copies the input into a separate buffer of up to 2 MiB per writer (`src/fs/file.rs:752`, `src/io/blocking.rs:224–230`).

**Reproduction:** Warm an extractable source, exhaust the remaining process ledger while leaving scratch available, then mount it again concurrently. Each cached mount can allocate its own write buffer despite exhausted memory. The retained source charge covers only the original allocation.

This violates REQ-003 and [workspace admission authority](architecture/wyrd-design.md#L3140). Preserve source reuse while accounting for the additional write buffer through completion or avoiding that copy. Verify refusal, recovery and charge release using a shared, constrained ledger.

### Remaining coverage

- **Authorization and integrity pass.** Resolution precedes reuse, Artifact permissions are rechecked, File aliases retain format checks, and publication follows length and digest verification ([evidence.rs:612–646](crates/wyrd/wyrd-server/src/verification/hosted/evidence.rs#L612), [755–854](crates/wyrd/wyrd-server/src/verification/hosted/evidence.rs#L755)).
- **Contention and cancellation.** `OnceCell` permits retry after failed or cancelled initialization. Empty cells retaining their execution-local admission allowance are a cache-efficiency tradeoff, not a demonstrated correctness defect.
- **Evidence.** [Concurrent mount assertions](crates/wyrd/wyrd-server/tests/integration/pg_citation_index.rs#L1265) establish one GET. [Projection pressure and drop assertions](crates/wyrd/wyrd-server/tests/integration/pg_citation_index.rs#L1459) establish source-charge lifetime. The [cancellation test](crates/wyrd/wyrd-server/tests/integration/pg_citation_index.rs#L1967) observes the index ledger, while its [reader uses a separate ledger](crates/wyrd/wyrd-server/tests/integration/pg_citation_index.rs#L971). It cannot establish source-charge release during cancellation.
- **Wait audit.** No additional PostgreSQL, Scribe, Vault or object-storage wait identified. The shared downloader removes the separate metadata HEAD.

Source-only review. No edits, tests, delegation or live calls performed.