# TASK-003 · system follow-up · acceptance remediation

**FIND-003-2 · PASS for the revised proof.** No new finding within the CSV correction and settlement boundary. This covers revision 2 scenario 2, R5–R6/A3, under architecture/wyrd-design.md:2377–2414 and the previous validated finding. Other coverage carries forward only where unchanged.

Reviewed HEAD f7aedde3cfc531952a18438f234c5457324bf602 with verified binary diff SHA-256 da2706a93d9322cbfc5fba90ed2d825234142543f9e41f97750765c46485ea66. Compared the prior dirty file under /tmp/pc-r2-before03 and unchanged runtime against HEAD. Caller supplied 40-file untracked pin bce4b8b0132e09f1dfcf09043a9f66424ae8bc05cda43ea5570c49ce4d3abae4 excluding review outputs.

| Boundary | Assessment and evidence |
|---|---|
| Authentic but unseen selection | PASS. Server integration pg_citation_index.rs:2785–2822,2831–2963 uses the same long search ID from the current tool result throughout each run. The quote occurs once on line 3, outside that ID's window. Read pieces reconstruct the original. The default source case accepts and records precisely this suffix, excluding an invalid original as the cause. |
| Correction and exhaustion | PASS. The repair branch retains indexed feedback and exact narrowing at 3012–3037. The exhaustion branch always submits only the suffix, including on request eight. Lines 2964–2989 require eight real requests and a nonempty sequence of scrubbed corrections with the previous assistant selection. The first request issues search and read together, so the first answer follows the read turns. Skald loop_runtime.rs:733–754 skips review of the final schema-valid answer. |
| Settlement and recovery of the result | PASS. At 2899–2910 and 2990–3009 the direct outcome must match the independent client wait by execution ID. Both verdicts must be inconclusive, with one canonical line-3 suffix rejection, scrubbed reason and no accepted data, citations or marker. A resolver checking only the original after review would accept the source-valid suffix and fail these assertions. |

Execution limit. Both supplied logs, /tmp/pc03-all.log and /tmp/pg-window-03.log, show the source control passing and the passage selector stopping on unknown citation_precision at line 2888. The repair case runs first, so the exhaustion branch remains unexecuted. This is declaration evidence only. The validator owns exact reruns. Both passage branches require execution on the implementation candidate.
