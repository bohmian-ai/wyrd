# Focused independent validation: multi-batch partial failure

Subject: prior candidate `d951b2abe590bd1cb81a956d6ac4d2b21c669fe3` →
candidate `fc92e09b240376abe909276141663b95d487f7b2`.
HEAD and inspected source remained the candidate. No product source was changed.

**CONFIRMED — INCORRECT**, at the new TypeScript multi-batch adapter's failure
boundary. The successful multi-batch path fixes the old single-batch rejection,
but repeated shared single-batch calls do not preserve the logical call's partial
failure state. This is a concrete implementation path, not just a demand for
another test.

## Authority and scope

Approved REQ-006 (`spec.md:237–241`) states that multi-batch calls are not atomic,
accepted batches survive partial failure, and that failure remains explicit and
cannot silently become successful finished completion. The same requirement is
present in the reviewed candidate's revision-9 spec. The public `logTable(Table)`
method is one multi-batch call even though its native adapter invokes the shared
single-batch method several times. Earlier FIND-TASK-004-3 and R1 explicitly retain
this partial-failure behavior while completing Table support.

Root/TS AGENTS, TESTING, maintainer style, spec-driven authority/scope rules and
the task-review skill were applied. CodeGraph was consulted before tracing
source; targeted reads filled omitted symbols. No new product semantics or
whole-call rollback/replay guarantee is inferred.

## Supported trigger and caller-to-result trace

Use a valid same-schema Arrow Table with two nonempty Utf8 RecordBatches:
the first has one ordinary short string; the second has one string larger than
the configured Bifrost message ceiling. With default options, this is a string
larger than 4 MiB. This is an ordinary supported Arrow type with an intentionally
refused value size, not malformed IPC, concurrency misuse, host load or a new
required unlimited-row-size promise.

1. TS public `ExperimentRun.logTable` serializes that Table as one IPC stream.
   Native `table_batches` (`native/src/experiments.rs:57–78`) preserves its two
   RecordBatches. The new `log_table` loop (`:668–677`) sends each with
   `run.log_table(&name, batch, layout.take()).await?`.
2. The first shared `ExperimentRun::log_table` call durably appends its row and
   successfully reports its count before returning. Shared
   `crates/shared/wyrd-client/src/experiments/mod.rs:1001–1046` performs this
   append/report workflow.
3. On the second call, the local `offset` starts at zero again (`:1009`). The
   single oversized row reaches `Bifrost::write_batch`; the producer-independent
   path is `bifrost/facade.rs:764–774` → `bifrost/handle.rs:277–287` →
   `wyrd-queue/src/sealed_sender.rs:89–99`. Encoding rejects the frame before
   transmission. The default ceiling is `wyrd-queue/src/config.rs:112`,
   `4 * 1024 * 1024`; experiment output connections use
   `BifrostOptions::default()` (`experiments/mod.rs:1117–1120`).
4. `WyrdQueueError::PayloadTooLarge` maps to `ClientPayloadTooLarge`, HTTP 413
   (`wyrd-queue/src/error.rs:122–124`). The shared table method only halves an
   oversized slice when it has more than one row (`experiments/mod.rs:1018–1022`),
   which cannot help this singleton.
5. The shared failure branch (`:1024–1031`) records a writer failure only if
   `offset > 0 || !refused(&error)`. Here offset is zero and `refused` is true
   for 413 (`:1315–1316`). It returns the error but leaves `writer.failed` empty.
   That is correct when the first slice of an entire call was refused and
   nothing in that call landed; the TS adapter loses that condition across
   RecordBatch boundaries.
6. The native loop propagates the second error without marking the accepted
   prefix incomplete. If the application catches the rejection and later ends
   normally, shared `ExperimentRun::end` (`:1196–1226`) sees no writer failure
   after drain and submits `finished`. The accepted first batch is retained and
   reported as the complete output total, with no indication that the logical
   two-batch call was incomplete.

The explicit initial `logTable` rejection does not satisfy the separate promise
about subsequent successful finished completion. If it did, the existing shared
`offset > 0` failure marking would be unnecessary: it deliberately protects that
same invariant for slices of a single RecordBatch. No other consumer of this
adapter preserves logical-call failure state after the `?` return.

## Consequence, correction boundary and proof

A scientist can catch a table publication error, finish successfully, and later
read a finished/complete Run containing only the first part of the table. The
failure was shown once, but the completion no longer carries it, contrary to
REQ-006. Successful two-batch and zero-row journeys do not exercise this path;
the implementation evidence explicitly records no later-batch refusal test.

The smallest correction belongs at the existing shared table/writer operation
and its native adapter: preserve whether any batch of this logical call was
accepted, and propagate a later refusal into the shared completion-failure
mechanism. Reuse shared append/report/auth/transport ownership. Keep first-batch
definitive refusals recoverable, keep accepted rows, and do not add atomicity,
rollback deletion, implicit whole-call replay, or a second SDK lifecycle engine.

Closure should drive an actual TypeScript SDK/server/Postgres call whose first
batch is accepted and later batch is definitively refused, assert that accepted
rows remain, and assert that normal end cannot report finished success after the
partial failure. Preserve the successful multi-batch and typed empty paths and
the existing first-refusal continuation behavior. A bounded oversized singleton
can trigger the existing production refusal without a new fault hook; an
existing deterministic dependency fixture is also appropriate if it preserves
the real native/shared boundary.

This focused check performed source/contract validation only; no runtime failure
reproduction, build or test execution is claimed. Source establishes a concrete
failure branch and missing state propagation. The separate runtime-proof gap
does not replace that implementation diagnosis. Stable finding numbering and
prior-FIND-3 closure disposition remain with the main validator.

Skipped runtime checks and broad gates; no product files were changed. The
remaining risk is falsely successful completion after partial Table acceptance.
