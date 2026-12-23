# TASK-005-R1 reader and resource review

Immutable prior candidate: `b4e1ed3632c8190681773f67fa1d6f3e615e316b`.
Candidate: `2461eb4c8bd63fa960c3633ee1ce826a5a5cd581`.
Inspected `git diff b4e1ed363 2461eb4c8`, which includes the first fix commit
`1c6ea93bf`; TASK-005 was read at the candidate. Cumulative original base is
`512b8cbbab58d2043be9fb2c37a1506756d6d189`.

This specialist owns closure of FIND-TASK-005-1 through -5 and the materially
changed reader/resource paths. Domain/citation/retention boundaries belong to
the separate reviewer. No reviewed source was modified. CodeGraph was consulted
before targeted source tracing. Prior validation and R1 remediation supplied
the original finding scope; unaffected download custody is carried forward.

Authority: committed approved spec revision 9 REQ-015–016, the original task's
revision-10 assignment and current maintainer decisions (Agent-only tools;
accepted authority until deadline, grant revocation effective next run), root
AGENTS, Rust/error/agent-surface and maintainer guidance, TESTING, and the
Artifact inspection/hosted capacity sections of architecture/wyrd-design.md.
The unrelated dirty spec and workflow are not a new behavioral authority for
this pinned candidate. No historical RED or benchmark is required.

## Closure assessment

| Finding | Changed owner and inspected proof | Assessment |
| --- | --- | --- |
| FIND-TASK-005-1 | Hosted descriptor now advertises auto, image page/crop, table sheet/columns/limit/cursor and text page/start/limit/cursor. `open_descriptor_accepts_every_typed_selection` validates the actual descriptor against accepted request shapes, including all source variants and invalid combinations. The mixed-format hosted journey sends supported selections through real server/provider capture. | CLOSED at this boundary. |
| FIND-TASK-005-2 | `Invocation::open` now keeps `Loaded.charge` with source bytes through the blocking read, and `Workspace::opened` charges bytes before reading. Working selection charges and Busy negatives were added. However returned content outlives its charge, and PDF parsing/decoder materialization still bypass or exceed admission; see retained cause below. | NOT CLOSED. |
| FIND-TASK-005-3 | Shared `gif_frame` applies prior frame Background/Previous disposal before drawing the next frame. The reader test includes partial frames and both disposal methods; the hosted journey decodes later-frame pixels from the captured provider request. | CLOSED for the prior ignored-disposal defect. |
| FIND-TASK-005-4 | Decoded table/text positions now validate start and the same 1–200 page bound before reading. The 201-row reader test rejects edited limit/position and verifies ordinary continuation; hosted mixed-format journey includes edited-cursor refusals and existing stale-file/projection continuation assertions. | CLOSED. No cryptographic cursor demand. |
| FIND-TASK-005-5 | Shared Image now renders one PDF page with hayro and decodes one TIFF image with tiff; MediaFormat/ReadKind/descriptor project them. Reader tests inspect pages, invalid page and pixel limits. Hosted journey receives PDF page-2 red/white pixels, TIFF page-2 cropped blue pixels, exact digest/selection and missing-page refusal. | Named visual capability implemented; resource correctness remains FIND-TASK-005-2, not a duplicate format finding. |

Actual assertions inspected include `gif_frames_honour_partial_frame_disposal`,
`tiff_pages_are_images`, `pdf_pages_render_to_pixels`, hosted descriptor/cursor/
selection-memory tests, workspace retained-source-charge test, the cramped-host
no-image integration test, and
`test_artifacts_open_reads_bounded_pages_frames_sheets_and_text_ranges`.
TASK-005 records 70 loader, 55 hosted and 22 Artifact integration passes plus
focused Python passes. These are recorded implementation executions; this
review did not rerun Cargo or claim fresh runtime evidence. In particular, the
memory tests' assertions do not establish the full lifetime invariant below.

## Retained existing cause — FIND-TASK-005-2

Classification: **VIOLATION**, incomplete correction of the existing finding.
No new product obligation or new finding number is proposed.

**Requirement:** REQ-016 constrains inspection by existing memory limits.
`architecture/wyrd-design.md` hosted capacity requires one process ledger, no
double promise, actual retained buffers charged, and Busy on capacity refusal.
The R1 task explicitly requires charges through actual ownership lifetimes.

**Starting conditions and trigger:** a reviewer opens a normal supported image,
text or table under concurrent process demand; a PDF may be large even if the
selected page is small. The read returns content that remains live until model
request construction/use. A 16-bit RGBA TIFF is also explicitly supported.

**Expected:** source, decoder/materialized working buffers and returned media/
content remain accounted while retained, with admission before allocation and
ownership transfer rather than releasing capacity while bytes remain live.

**Observed incomplete paths:**

1. `hosted/inspection.rs:128–132` holds image `_working` only inside image();
   table/text do the same at 211/313. It drops at read return while `Selected`
   retains the resulting media, rows or text. `hosted/tools.rs:757–791` then
   receives Selected, may issue references and serialize its content, and
   returns ToolOutput without transferring a charge. ToolOutput's shared type
   has only value/media. `vala-verify/src/blocks/tools.rs:966–1016` caps encoded
   output and computes its digest, then carries those same bytes/media into
   Delivery; it supplies no managed-memory transfer. The new
   `selections_charge_working_memory_only_while_they_read` test itself asserts
   ledger usage is zero at `inspection.rs:817–821` while `read.media` is still
   present. Thus the test documents the remaining lifetime violation rather
   than proving returned content remains charged.

2. `Selection::image` calls `Image::dimensions` at inspection.rs:115–119
   before admission at 128. For PDF, `Image::dimensions` calls
   `Image::pdf` (`wyrd-loader/src/inspect.rs:46–49,254–256`), which clones the
   complete source via `bytes.to_vec()` and parses it. Those allocations occur
   before the working-memory charge, and pdf_render reparses/clones afterward.
   The original source charge correctly stays alive now, but does not account
   for another materialized source and parsed document. A small output pixel
   count/result cap does not bound those buffers.

3. The fixed decoder reservation of `pixels * 8 + 2 * result_max_bytes`
   (inspection.rs:128–132) does not cover explicit supported decoder buffers.
   In `Image::tiff_decode` (inspect.rs:363–371), a 16-bit RGBA decoding result
   holds 8 bytes/pixel of U16 samples while conversion collects a simultaneous
   4 bytes/pixel U8 vector. That is already 12 bytes/pixel before later encoding,
   versus the reservation's 8 bytes/pixel; two small result envelopes do not
   cover a normal large TIFF difference. GIF composition similarly can retain
   decoder frame, canvas and Previous restore canvas together. These are real
   supported materializations, not an RSS or allocator-overhead objection.

**Consequence:** the process can admit another operation against capacity still
occupied by the first read, or allocate working buffers beyond its admitted
charge. The new source lifetime fixes and cramped-ledger test do not establish
the mandatory shared-memory property.

Focused independent follow-up confirmed another instance of the same lifetime
cause. `ExternalFiles::get` (tools.rs:1848–1860) clones an `Arc<Vec<u8>>`, while
the `ByteCharge` remains separately owned by the map's `Admitted` entry
(1767–1776). External open passes `charge: None` and only the cloned bytes into
the blocking worker (688–705,757–770). If the attempt is cancelled, the session
can drop its Invocation/map while the already-started worker keeps the bytes;
the settlement registered at tools.rs:324–327 retains only TaskTracker and waits
for the worker, not the external map or its charge. The unit test at
tools.rs:2083–2098 explicitly keeps the returned Arc in `bytes`, drops `mine`,
and asserts zero ledger usage while the Arc's source bytes still exist. This is
confirmed source ownership evidence, not a fresh runtime execution. Keep the
charge within the shared source ownership transferred to the worker, and test
that dropping the map/attempt does not release capacity until its last source
reader ends. This remains FIND-TASK-005-2 rather than a new issue.

**Smallest correction boundary:** finish the existing managed-memory ownership
path across selection, hosted output and its actual consumer lifetime; admit
PDF parsing/source copies and decoder materializations before allocation.
Reuse ByteLedger/ByteCharge and existing Busy propagation, transferring charges
with retained values rather than adding another resource subsystem. Do not
require another format, RSS benchmark or arbitrary reserve multiplier.

**Observable closure:** owner tests must hold returned selected/hosted content
and observe a corresponding nonzero charge until it is dropped/transferred;
cover successful release and failure/cancellation. Exercise supported PDF
parsing and 16-bit TIFF decoding with insufficient capacity so no unadmitted
working allocation/content proceeds; retain a hosted Busy negative proving no
image reaches the model. Use the existing in-module loader/hosted owners and
the real hosted Artifact integration fixture. Confirm actual names and run
focused exact nextest selectors through mise; no broad suites are required.

## Review limits

Candidate HEAD remained `2461eb4c8bd63fa960c3633ee1ce826a5a5cd581` at completion.
No builds were started, so no concurrent Cargo work or fresh runtime claim is
involved. This report does not reopen unrelated original-task behavior or
request new benchmarks. The fresh validator must independently validate the
retained cause and reconcile the complete review matrix.
