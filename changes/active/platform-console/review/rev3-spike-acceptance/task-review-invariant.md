# Invariant review · acceptance mode

Reviewed the revision 3 milestone in citation-engine f48f35987 WORKING_TREE, packet SHA-256 841d367dea936630bd2461ebc16b8a523fcf434003e8c04d8541acaba6e22f39 excluding review, against platform-console-spike 2e3712c5b. All proof is planned. No execution or TDD history assessed. Paths below are relative to the spike UI unless specified.

Traced TASK-001 §§2–6 and TASK-002 §§3–5,9 through URL selection, loadExecution fanout, preview and feedback, history and member routes, independent support and Live, scoped trace/log detail and the combined read ledger. The compact click and trace budgets distinguish browser, upstream and internal work. The planned delayed-response controls cover stale detail and support. The following gaps affect acceptance under “Decision-complete tasks” and “Executable acceptance” in changes/spec-driven-development.md.

## I1 · EVIDENCE_GAP · REQ-028, AC-022, INV-005

TASK-001:146–191 directs the reader to page latest members without pinning or repeating history. The board's two generations each bind only pr-review (server tests/integration/identity_ui_e2e.rs:1110–1134). The dev control enforces exactly one binding (scripts/dev/review_repository.py:83–115). packages/ui/src/lib/observe.ts:1861,1932–1950 returns a cursor only above 50 members in **one** generation. Neither fixture reaches More members. Even with enough rows, app/components/repositories/ReviewSets.tsx:241–250 passes page.review.generation for both pager actions, which app/lib/repositories-host.ts:62 turns into set. A passing pinned-page check could skip the new latest fetcher entirely.

Specify a real multi-page generation and its producer, keeping the original two generations for pin/latest. Drive More then First through the rendered controls, preserving input.generation only for pinned navigation. Assert the unpinned browser URL, exact generation and cursor on the child request, changed member IDs, no history read, and pinned navigation separately. Provide a real continued history input for the history-cursor check too.

## I2 · EVIDENCE_GAP · REQ-030, AC-024

TASK-001:230–246 tests hover, focus and scroll separately and directs reuse of app/lib/board.ts:198–234. That hook stores a single reading flag. Focus a row control while hovering an unscrolled list, then move the pointer outside without blurring. onPointerLeave sets reading to false even though focus remains inside. The next real arrival can replace the focused row. All three isolated checks could pass. Add this overlap to the held-arrival test, require stable rows and a distinct pending count until release or Resume, and preserve active interaction reasons in the existing hook. Verify scope change actually releases the hold while a reason was active.

## I3 · EVIDENCE_GAP · REQ-027, AC-021

TASK-001:92–102,136–142 lists running, approval, downloads and cursor links for reruns but supplies only a compact recording-session loader test and direct rows plus a settled dev report. The direct Verifier has one assertion (server tests/integration/identity_ui_e2e.rs:1030–1066), the board has no workers (spike-checks.md, Test protocol), and a settled PR does not establish a pending approval. Calling shouldRevalidate and loader on constructed URLs cannot detect a rendered control dropping producer identity, a missing download or a broken approval action. Specify where to obtain the running and approval states and a paged publication or attempt, then drive the actual controls and assert selected IDs, downloaded content, persisted approval outcome and cursor restoration through Back. Preserve the separate compact and cancellation controls.
