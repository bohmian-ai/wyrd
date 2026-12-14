# Independent validation of TASK-001-R6

I checked all five discovery reports against the [immutable subjects and authority](verdict.md), including both direct diffs, the prior download caller, Monty’s direct backend and checkout, the process ledger, Vala’s stop observer, the actual tests and the recorded executions. This is a fresh assessment. Paths under hosted refer to `crates/wyrd/wyrd-server/src/verification/hosted/`.

## FIND-001-21 · INV-1 CONFIRMED · INCORRECT

Wyrd design 3104–3142 and code mode REQ-029 require charging parent-held data during waits and immediate Busy on refusal. Under R6 stage 2, run `Path.read_bytes()` on an admitted file while another operation takes the lane freed for host IO. Monty `monty-fs/src/direct.rs:35–52` and `common.rs:41–64,108–145` check a mount-local ceiling. Checkout returns an owned result at `monty-pool/src/checkout.rs:1269–1297`. The new path at hosted `sandbox.rs:596–645,999–1021` puts that result in the resume future **before** waiting for CPU. The previous combined operation serviced the mount inside the runnable turn.

The charge at lines 495–506 covers inputs. PID telemetry at 911–924 covers the worker. Parent allocator observation cannot reduce `ByteLedger::available` or refuse this new buffer (`wyrd-runtime/src/resources.rs:98–130`). Multiple waiting reads can therefore spend the same capacity, and Python can receive a result that should have stopped Busy. The lane and cancellation tests park before the read, leaving the completed reply unobserved. Charge the actual retained reply to the operation through its parent lifetime and discard on refusal before resumption. Keep the workspace unlocked during lane admission. Verify queued retention, release, and refusal with a real mounted read.

## FIND-001-22 · SYS-1 CONFIRMED · REGRESSION

R6 stage 3 preserves retry and evidence REQ-014 requires verified placement and cleanup. For a permitted download with room and a valid destination, private file creation can fail transiently, for example on inode exhaustion. At the base, hosted `evidence.rs:454–457` mapped creation through `stage_failed` and `tools.rs:672–675` through `blocked`. At the candidate `workspace.rs:2974,2647–2651,3391–3393` maps creation through `failed`. The preparation return at `tools.rs:668–676` bypasses `blocked` and `invocation` at 1940–1945 has no cause. Vala `vala-verify/src/blocks/tools.rs:961–979,1140–1144` only stops on a typed cause here. The caller can continue with an ordinary tool failure instead of a retryable host stop.

No publication or leaked split charge follows from this failure. Restore the typed retryable cause at the creation boundary using the existing host-stop mapping. Preserve caller validation, Busy and digest handling. Exercise failed private create and successful retry on a charged workspace. Measurement, digest and rename failures occur at different points.

## FIND-001-23 · B2 CONFIRMED · EVIDENCE_GAP

R6 stage 3 and evidence REQ-014 require cancellation-safe custody for streamed and cached downloads. In hosted `workspace.rs:2804–2813` the awaiting transfer retains an Arc. Another travels with the descriptor through `evidence.rs:150–170,483–555,915–957,1439–1470`. That ownership appears sound. Cancellation while the write is parked is what leaves the worker solely responsible. A waiter-only guard would permit early cleanup and scratch reuse while the descriptor was still open.

The digest test at 1616 awaits the entire transfer. The cancelled open at 1497–1553 exercises input custody, the generic chunk test at 1709 checks memory, and `workspace/tests.rs:2278,2594` exercise preparation or already closed staging. None removes the transfer waiter during a download write. Use the existing write barrier and charged evidence harness on both branches. A cached case requires a listed extractable source admitted by `source_cell` at 753–767, unlike the digest fixture. Observe exclusion, charge, absent destination, cleanup and exact retry. Test evidence alone can close this gap.

## FIND-001-24 · M1 CONFIRMED · VIOLATION

AGENTS.md and `agent_docs/rust.md:233–241` require field rustdoc and material async invariants. Hosted `workspace.rs:2552–2555` omits documentation for both create fields. Publication and download provenance at 2704–2769 use the logical destination separately from the host target and validation argument. `evidence.rs:502–511` names two callers but omits how initialization already writes the file, how a cache hit writes it separately, and what survives waiter cancellation. That distinction determines whether retry can safely reuse capacity after partial progress. Document those fields and the shared transfer, cleanup and retry contract. Check the docs against both branches. No runtime change is required here.

## FIND-001-25 · B1 CONFIRMED · VIOLATION

Monty AGENTS.md:1063–1074 requires the owning README and Rust quickstart for Rust API changes. The fork exposes `OsFunctionCall::write_payload_bytes` in `monty-types/src/os.rs:278` and `MountAccess` and split checkout operations in `monty-pool/src/checkout.rs:273,1185–1323` and `lib.rs`. Neither crate README nor `docs/quickstart/rust.md` changed. Its OsCall row at 118 gives only combined service or manual resume. A host following that surface lacks the sequence needed to relinquish CPU during IO and transfer guard custody. Document classification, owner lifetime, uncovered calls, cancellation and resume on the applicable surfaces. Verify the documentation in Monty and maintain a single reviewed fork revision across Wyrd pins. No new fork behavior follows from this finding.
