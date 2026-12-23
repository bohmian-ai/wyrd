# Focused XML validation

**FIND-001-17 confirmed · INCORRECT · REQ-003 · TASK-001 scenario 3.** Reviewed revision 1, cumulative base `7583880a48539519a6f202cf4afb644251ed9981`, prior `c13825683ecca7b86ea45b365fe8aecce3a161de`, candidate `5ece63df5d2212cc757203b31a9360a8bca09458`. Independent source validation only. No runtime measurement or new test execution.

## Why reopen

[REQ-003](../../spec.md#obligations) explicitly requires working and retained memory accounting. [Architecture](../../../../../architecture/wyrd-design.md#agents-tools-and-workspaces) requires bounded process memory and retryable pressure. The [task evidence](../../tasks/TASK-001-server-citation-index.md#L179) discloses that the XML tree is outside the output charge. It grants no exemption for this Wyrd-owned working allocation. The R2 diff changes only the limits derive in the extractor module and routes original inspection through the index. This is a missed original defect. New evidence quantifies a material bypass on an allowed cold build, independently of third-party scratch or allocator overhead. This warrants narrow reopening under `changes/spec-driven-development.md:503–519`.

## Source and consequence

On a cold authorized DOCX, `wyrd-server/src/verification/hosted/index.rs:271–295` starts an empty charge and calls the charged extractor before serialization and publication. In `wyrd-extract/src/extract.rs:176–182,482–491` only the output header is admitted before opening the part. The guard at lines 716–731 bounds archive expansion. At lines 853–859 Wyrd reads the entire decompressed part into a vector. Lines 931–1012 and 1075–1079 build owned nodes, strings and child vectors while that buffer is live. Neither owner receives the ledger. Block admission begins afterward.

A stored ZIP with 262,144 repetitions of `<w:p><w:r><w:t>x</w:t></w:r></w:p>` inside the document body has 8.5 MiB of paragraph XML, about 1× expansion and 256 KiB of text. Even with ordinary package metadata it fits the 20 MiB file, 200 MiB archive, 100× ratio and 10 MiB text limits in `hosted/mod.rs:141–148`. Each paragraph contributes three element slots and one text slot. Every `Child` must hold a `Node` containing a String and two Vec headers, at least 72 bytes on supported 64-bit targets. Thus 1,048,576 live slots alone require at least 72 MiB. With the part buffer the uncharged peak exceeds 80 MiB before counting spare capacity, attributes or string payloads. With 64 MiB left after source acquisition, the shared ledger cannot refuse that allocation. A later output refusal cannot protect this peak.

PPTX uses the same owner for presentations, slides, notes and relationships (`extract.rs:394–417,866–883`), including overlapping live parts. XLSX does not use this tree. Hosted inspection, workspace and evidence consumers also use the charged extractor (`inspection.rs:542–555`, `workspace.rs:1962–1963`, `evidence.rs:1244–1245`). Existing canonical round trips in `extract/tests.rs:617–665` establish fidelity without isolating XML pressure.

## Smallest correction and proof

At the shared parts and XML owner, avoid or admit material Wyrd-owned part buffers and tree capacity before growth, accounting for simultaneous parts until drop. Reuse temporary sibling charges and the existing ledger refusal path. Keep retained output accounting separate. Preserve standalone parsing, canonical shapes and limits. No third-party allocator instrumentation is required.

Use a scaled stored DOCX in the existing charged extraction harness with room for output but insufficient room for the live XML representation. Check retryable refusal, rollback to the caller's starting charge, successful retry and release of temporary memory. Exercise overlapping PPTX parts through the same owner. Check cold refusal leaves no published index and recovery succeeds through the hosted index harness. If intermediate storage is eliminated, demonstrate bounded success under the same pressure instead.
