# TASK-005 invariant boundary review

Subject: base `512b8cbbab58d2043be9fb2c37a1506756d6d189`, candidate `b4e1ed3632c8190681773f67fa1d6f3e615e316b`; actual two-dot diff inspected. TASK-005 was read only at candidate HEAD. This report covers bounded selection correctness, reader/resource lifetimes, continuation and model-visible schemas/media. Authorization, custody and download placement belong to the domain reviewer.

Authority: assigned REQ-013–016 in the committed approved revision-9 spec; TASK-005 names revision 10, while the unrelated working-tree spec names revision 15. The current user's explicit Agent-only surface and accepted-authority decisions control this review. No finding below depends on the conflicting older surface/auth wording. Root AGENTS, agent_docs Rust/maintainer guidance, TESTING, workflow authority and `architecture/wyrd-design.md` Artifact inspection and hosted-capacity sections apply. No source was modified.

## Boundary coverage

| Boundary | Evidence inspected | Result |
| --- | --- | --- |
| Inventory bounds and normal continuation | tools.rs listing plus Python mounted/mixed-format journeys; 50/200 entries and remaining five asserted | Normal path covered; primary reviewer owns complete matrix |
| Image crop/resize and provider transport | loader inspect.rs Image methods, hosted Selection::image, bound_images, remote_output; mounted crop pixel assertions and external oversized-plot readback | Actual native media delivery and ordinary crop/downscale covered; GIF correctness and resource defects below |
| GIF frame selection | loader gif_frame and gif_pages_are_frames, mixed-format journey | Only full-canvas opaque frames tested; disposal defect below |
| CSV/XLSX row and column selection | TableSlice::csv/xlsx, zip_guard, TablePosition; reader tests and mixed-format journey | Ordinary projected cells, source row numbering and continuation covered; unvalidated cursor bounds below |
| Text/document/auto | Selection::text/read/extracted, TextPosition; mixed-format journey pages/HTML/ranges/long-line refusal | Implemented parse/dispatch supports forms that advertised schema forbids; no acceptance proof for honest model discovery of these forms |
| Decoder/resource lifecycle | open -> load/read -> blocking Selection; Loaded charge; process-memory authority | Ledger lifetime/admission defect below |
| Unsupported formats | ReadKind/Selection refuse PDF image and absent TIFF | Explicit refusal exists. No separate defect inferred solely from unsupported conversion wording because REQ-015 explicitly allows reported unsupported formats/routes |
| External MCP | remote_output preserves structured content and bounds media through shared image selector; seven-call journey checks media and upstream pagination | Normal mixed structured/text/media path covered; same image-memory boundary applies |

The recorded scenario commands and GREEN counts were read, and assertions were inspected. I did not rerun builds or journeys: Cargo.toml/Cargo.lock and related workspace inputs have unrelated edits, so a checkout build would not establish execution against the immutable candidate. This is a source-backed review using the candidate's recorded execution evidence, not fresh runtime verification. No benchmark or host-load test was requested or run.

## Proposed blocking findings

### INV-1 — INCORRECT: advertised open schema excludes implemented selections

- Requirement: REQ-015's typed auto/image-page-frame/table-sheet/text selections; root Agent-first contract requires a literal consumer to understand the surface.
- Location: `crates/wyrd/wyrd-server/src/verification/hosted/tools.rs:1383–1417`; registration at 277 and `Builtin::input_schema` at 1065.
- Starting state/trigger: a reviewer discovers a GIF/XLSX/PDF/text Artifact and uses the model-advertised `artifacts.open` schema to choose frame 2, a named sheet, text or auto.
- Expected: these supported typed selections are representable in the advertised schema and description.
- Actual: `selection` is restricted to an object with only `image` and `table`; `image` only allows `crop`, and `table` lacks `sheet`. Every level disallows additional properties. Text and auto are absent, and auto's actual string wire shape is prohibited. The handler contract at registry/inspection.rs:187–196 and 203–272 supports them.
- Evidence/consequence: the scenario-4 fixture scripts these invalid-against-advertisement calls at test_verifier_building_blocks.py:2667–2681, but does not validate them against the provider request schema. An honest model cannot discover/legitimately generate these operations; schema-enforcing providers may reject them.
- Smallest correction: update the existing descriptor from the authoritative typed request shape (or faithfully project it), including description; add a provider-request schema assertion covering the scenario-4 requests, then retain existing downstream pixel/cell/text assertions. No new public surface is required.

### INV-2 — VIOLATION: inspection buffers bypass or prematurely release managed memory charges

- Requirement: REQ-016 existing byte/memory limits; `architecture/wyrd-design.md` hosted capacity at 2741 onward requires one process memory ledger, actual materialized retained bytes charged, and capacity refusal rather than overcommit. Artifact inspection at 2654 also applies budgets at each source.
- Location: hosted/tools.rs:655–712; hosted/inspection.rs:30–33 and image selection; hosted/evidence.rs:102–107 and 628–633.
- Starting state/trigger: admitted reviewers open normal large mounted/downloaded image/table/document files while the shared process ledger is under contention; even a single image can allocate tens of MiB below the 16-megapixel cap.
- Expected: source buffers and decoded/intermediate/returned media remain charged while retained; insufficient capacity follows the existing Busy mechanism.
- Actual: Artifact load returns `Loaded { bytes, charge }`, but open moves only `loaded.bytes` out at line 661, dropping the charge at the end of that match arm while the bytes remain live through selection. Workspace open reads whole bytes with no charge. Decoder/crop/shrink/PNG/base64 buffers are also uncharged; a fixed per-image pixel ceiling is not process admission and does not account concurrent operations. `blocking(None, ...)` supplies a CPU turn, not a byte charge. The source comments explicitly acknowledge the latter omissions.
- Consequence: memory appears available and can be promised again while actual inspection buffers are still allocated; shared-workload capacity guarantees fail. A small result budget does not bound a large decoded input or initial workspace read.
- Smallest correction: keep the existing Loaded charge alive for the source lifetime, and extend the existing managed-memory owner to actual workspace/source/selection/media allocations through release or ownership transfer. Reuse ByteLedger/ByteCharge and existing Busy propagation. Add focused resource tests demonstrating nonzero charge while buffers are retained, refusal under insufficient capacity, and release after success/failure/cancellation; retain a hosted journey that verifies refusal does not send media. No RSS benchmark is necessary.

### INV-3 — INCORRECT: GIF disposal silently changes selected frame pixels

- Requirement: REQ-015 actual selected frame pixels and honest limitations; Image::decode's own contract says each GIF frame is shown as it appears after prior frames are drawn.
- Location: `crates/shared/wyrd-loader/src/inspect.rs:159–201`, especially unconditional accumulation into canvas; hosted Selection::image returns no GIF limitation.
- Starting state/trigger: an ordinary animated GIF uses partial frames and `Background` or `Previous` disposal, then a reviewer opens a later frame.
- Expected: the selected display frame respects disposal, or unsupported rendering is explicitly refused/reported rather than presented as correct pixels.
- Actual: gif_frame always draws prior nontransparent pixels over the one canvas and never consults frame.dispose. E.g. a red patch disposed before a later blue patch remains red in the returned image although it should have been cleared/restored. Result limitations stay empty unless downscaled.
- Evidence/consequence: code explicitly acknowledges ignored disposal at 159–160. Reader test at 574–595 and journey GIF fixture at Python 2628–2635 only use full opaque frames, hiding the defect. A model can judge stale content as belonging to the requested frame with no indication that it was misrendered.
- Smallest correction: honor the GIF decoder's disposal metadata at the existing frame composition owner, or explicitly refuse/report unsupported disposal semantics in the model-visible result. Test partial-frame Background/Previous behavior and a hosted later-frame readback. This does not require supporting another image format.

### INV-4 — VIOLATION: editable cursor bypasses mandatory table row maximum

- Requirement: REQ-016 maximum 200 native table rows, continuation preserves source/query.
- Location: hosted/inspection.rs:193–215 and 512–523 (`TablePosition.limit` decoded directly); normal limit clamp exists only at 208/497.
- Starting state/trigger: a caller/model receives a table cursor (plain URL-safe base64 JSON), changes its `limit` to 201 and submits it alone for a CSV with at least 201 small rows, within the ordinary result-byte limit.
- Expected: untrusted cursor data cannot exceed the mandatory 200-row ceiling; malformed/altered position is refused or validated against the same bounds.
- Actual: decode_cursor authenticates nothing and accepts any deserializable JSON. The cursor path checks only source digest and then uses `position.limit as usize` unchanged. A forged limit yields 201+ rows even though direct `selection.limit` is clamped to 200. The string cursor field remains valid under the tool schema.
- Evidence/consequence: TableSlice::csv iterates until `rows.len() == limit` at loader inspect.rs:343; no downstream 200-row clamp exists. Existing stale-file tests exercise a digest mismatch, not malformed cursor bounds. This bypasses an explicit safety boundary using ordinary permitted tool arguments, irrespective of byte-result checks.
- Smallest correction: validate decoded positions under the same row-limit/invariant owner before reading, with an explicit cursor refusal for impossible bounds; preserve source/query continuity. Add a compact 201-row input test using an altered cursor and assert refusal or at most 200 rows. Cryptographic cursor infrastructure is not required merely to enforce this maximum.

