The root cause is that **data ownership and memory admission are separate contracts**. Producers return ordinary allocations, while callers independently decide how much to charge and where to keep the `ByteCharge`; Rust therefore permits sharing the data without sharing its charge. R1 corrected one producer’s lifetime, R2 corrected another producer’s size calculation, and R3 exposes the unchanged ownership model.

This violates the shared-ledger rule that retained bytes remain unavailable to other work and ownership transfers incur no second charge ([architecture:2451](../../../../../architecture/wyrd-design.md:2451)). REQ-019–020 require these views and references to use existing admitted resources ([spec:393](../../../../../changes/active/verdict-response-mapping/spec.md:393)).

The following locations refer to current candidate `48115fed5`.

**The ownership trace explains all three rounds.**

| Allocation | Creation, retention and release | Where the charge lives |
|---|---|---|
| Encoded input JSON | `stage_json` admits the encoded length, builds the bytes, and puts both into `Body::Encoded`. Installation borrows the bytes and then drops the body. | Beside the bytes in the same owning value. This is the sound local pattern. [workspace.rs:320](../../../../../crates/wyrd/wyrd-server/src/verification/hosted/workspace.rs:320), [workspace.rs:491](../../../../../crates/wyrd/wyrd-server/src/verification/hosted/workspace.rs:491), [workspace.rs:858](../../../../../crates/wyrd/wyrd-server/src/verification/hosted/workspace.rs:858) |
| Mounted input metadata | Placement stores path keys, cloned source sets and selection pointers in `Workspace.inputs`; archive members use the same owner. These survive until workspace destruction. | No corresponding metadata-memory charge. Scratch charges cover file contents on disk. [workspace.rs:908](../../../../../crates/wyrd/wyrd-server/src/verification/hosted/workspace.rs:908), [workspace.rs:1029](../../../../../crates/wyrd/wyrd-server/src/verification/hosted/workspace.rs:1029) |
| Input evidence units | `units_of` reads source bytes, parses/extracts units, adds citations through `cited`, and calls `held`. Selected JSON additionally prefixes pointers. Unsupported located formats use `whole`. Readers hold the returned value during rendering or matching. | Source bytes have a local charge; R1 added a separate representation charge to `HeldUnits`. That charge now survives the consumer. [workspace.rs:1763](../../../../../crates/wyrd/wyrd-server/src/verification/hosted/workspace.rs:1763), [workspace.rs:1842](../../../../../crates/wyrd/wyrd-server/src/verification/hosted/workspace.rs:1842) |
| Extracted evidence units | `extract` reads the source, builds `ExtractOutput`, writes its JSON, creates cited units, then registers an `ExtractedView`. R2 obtains its representation charge through `held`, **then destructures that owner** into separate units and charge fields. | `ExtractedView` owns the charge; its independently reference-counted unit array owns the data. [workspace.rs:1920](../../../../../crates/wyrd/wyrd-server/src/verification/hosted/workspace.rs:1920), [workspace.rs:1993](../../../../../crates/wyrd/wyrd-server/src/verification/hosted/workspace.rs:1993) |
| Extracted-view readers | `units_of` clones only `view.units` and returns `HeldUnits { _memory: None }`. `fs.write`, digest mismatch after `code.run`, or workspace destruction removes the registration. | Removal drops the charge even while readers retain the array. This is R3. [workspace.rs:1810](../../../../../crates/wyrd/wyrd-server/src/verification/hosted/workspace.rs:1810), [workspace.rs:1831](../../../../../crates/wyrd/wyrd-server/src/verification/hosted/workspace.rs:1831), [workspace.rs:2159](../../../../../crates/wyrd/wyrd-server/src/verification/hosted/workspace.rs:2159) |
| Issued references | Read/search calls `Workspace::issue`; `EvidenceReferences::issue_with` clones each shown citation into a shared `Vec`. References survive view invalidation and resolve to pinned originals. | The accumulated charge belongs to `Workspace.issued`; the citation vector belongs to a separate `Arc<Mutex<_>>` in `EvidenceReferences`. [workspace.rs:1304](../../../../../crates/wyrd/wyrd-server/src/verification/hosted/workspace.rs:1304), [blocks/tools.rs:451](../../../../../crates/vala/vala-verify/src/blocks/tools.rs:451) |
| Frozen publication contents | `snapshot` charges file lengths before reading and returns `(Frozen, charge)`. The publication caller retains the charge while uploading files. | Separate tuple elements maintained correctly by the current caller, but freely separable; `Frozen` also derives `Clone`. [workspace.rs:1139](../../../../../crates/wyrd/wyrd-server/src/verification/hosted/workspace.rs:1139), [workspace.rs:2404](../../../../../crates/wyrd/wyrd-server/src/verification/hosted/workspace.rs:2404), [publications.rs:158](../../../../../crates/wyrd/wyrd-server/src/verification/hosted/publications.rs:158) |

`whole` and `cited` themselves return an uncharged `Arc<[Unit]>`, making admission a later caller responsibility ([workspace.rs:2487](../../../../../crates/wyrd/wyrd-server/src/verification/hosted/workspace.rs:2487)). The two owning types explicitly institutionalize the exception: `HeldUnits` says a registered view holds its charge elsewhere ([workspace.rs:658](../../../../../crates/wyrd/wyrd-server/src/verification/hosted/workspace.rs:658)).

Concurrency makes that exception unsafe. Reads/searches run without the writer lock; extraction and writes take it. Blocking-work tracking preserves the workspace and work permit, but adds no representation-memory ownership ([tools.rs:345](../../../../../crates/wyrd/wyrd-server/src/verification/hosted/tools.rs:345), [tools.rs:441](../../../../../crates/wyrd/wyrd-server/src/verification/hosted/tools.rs:441)).

The tests missed the common invariant because they exercised successive allocations rather than ownership transitions. The R2 test’s reader is already dropped before it drops the workspace ([tests.rs:941](../../../../../crates/wyrd/wyrd-server/src/verification/hosted/workspace/tests.rs:941)). The reference test even keeps `references` alive while asserting that dropping the workspace returns its entire charge ([tests.rs:1858](../../../../../crates/wyrd/wyrd-server/src/verification/hosted/workspace/tests.rs:1858)).

**Further instances exist, with different levels of consequence.**

- **Allocation precedes admission.** `held` receives an already built array. Selected JSON parsing, leaf strings, prefixed pointers, ordinary input extraction and extracted-view construction allocate before their representation charge is attempted. Extraction likewise builds `ExtractOutput` before growing its temporary charge. A Busy result can therefore arrive after the memory peak it was supposed to prevent. Locations: `workspace.rs:1773–1785`, `1797–1803`, `1842–1854`, `1922–1939`, `1998`.
- **File-mode reads have no workspace memory admission.** `text` reads the entire file into a `String`; `read` additionally materializes owned line units, and search does the same through `lines`. Pagination limits returned JSON, not those full-file allocations. Locations: [workspace.rs:2210](../../../../../crates/wyrd/wyrd-server/src/verification/hosted/workspace.rs:2210), `1431–1432`, `1616–1619`.
- **Reference storage has the same detached lifetime model.** The collection can outlive its workspace, and its public issuance method does not require admission. The current Agent path resolves references before session teardown, so I am **not claiming a sustained production escape through that path**. The ownership hazard is nevertheless real. Its `Vec` spare capacity is also absent from the per-citation estimate. Locations: `workspace.rs:741`, `1310–1323`; `blocks/tools.rs:457`, `481–486`; [agent.rs:542](../../../../../crates/vala/vala-verify/src/blocks/agent.rs:542).
- **Retained metadata is omitted.** Input-map entries, extracted-view map keys/nodes, and frozen-tree filenames/directories have no corresponding charge. A directory containing empty files still retains substantial tree metadata while its content-byte charge can be zero. Locations: `workspace.rs:908–914`, `2018`, `1180`, `1197`, `1208–1213`.
- **Other omitted workspace allocations:** collected result trees (`workspace.rs:2553–2584`), directory walks (`2370–2393`), the archive copy buffer (`1037`), and cached empty-root paths (`78`, `531–533`). These differ in duration and size; they should not all be assigned R3’s severity.
- **Frozen values remain a latent lifetime hazard.** The current publication caller keeps the charge, but the API permits retaining or cloning contents independently. I found no current caller exercising that escape.

**The smallest structural correction is to make admitted data one indivisible owner.**

For evidence units, merge the responsibilities into:

```text
Arc<EvidenceUnits {
    units: Box<[Unit]>,
    charge: ByteCharge
}>

ExtractedView {
    digest,
    units: Arc<EvidenceUnits>
}
```

Replace `HeldUnits` and the separate `ExtractedView._memory` with this owner. Return the same charged handle from both input materialization and extraction; readers clone that handle. Expose borrowed units, with no method returning a separately owned backing array or stripping its charge.

Invalidation then removes access to provenance but merely drops one owner. The last reader releases the allocation and its single charge. Multiple readers incur no duplicate charge.

This ownership pattern already exists locally: `ChargedRange` keeps bytes and their reservation together, and cache readers retain that owner through `Bytes::from_owner` ([range_cache.rs:31](../../../../../crates/vala/vala-bifrost-redux/src/storage/range_cache.rs:31), [range_cache.rs:81](../../../../../crates/vala/vala-bifrost-redux/src/storage/range_cache.rs:81)). Reuse the pattern without importing the Bifrost owner.

Apply that **same ownership rule** to the other demonstrated boundaries: put reference admission beside the vector inside `EvidenceReferences`’ shared state, remove `Workspace.issued`, and return frozen contents with inseparable admission ownership. One Arc adjustment fixes R3; it cannot honestly eliminate these sibling escapes unless their ownership boundaries also change.

Construction must also move behind the admitted owner. Its builder reserves capacity before allocating or growing buffers, and every producer uses it. Wrapping an already allocated value fixes lifetime only.

Tests should pin these transitions:

1. Hold multiple readers across `fs.write` invalidation and digest-based invalidation; memory remains charged once until the final reader drops.
2. Drop the workspace before its final reader; charge remains.
3. Preserve input-unit lifetime and null/empty-leaf accounting.
4. Retain a cloned reference collection after workspace release; its citations remain charged.
5. Refuse growth before allocating the next batch; leave no published output or registered view.
6. Exercise file-mode reads and empty-file publication trees under insufficient memory.

**Per-unit heap estimates contribute to the problem, but are not required by the authority.**

Today `held` sums logical string lengths and tuple sizes. That misses capacities and temporary representations, duplicates the slot per unit, and determines admission only after building everything. The extraction temporary charge additionally substitutes encoded JSON size for heap size.

A simpler conventional approach is **capacity accounting at backing-buffer or batch boundaries**: reserve before growth, charge allocated capacity, and keep the reservation with the shared batch. Store the source identity once per batch. Stream file-mode lines instead of materializing a complete line collection.

A packed text buffer plus locator/offset records would simplify accounting further, but is a larger representation change. I would start with the indivisible owner and admitted builder; neither a guessed source-size multiplier nor a workspace-lifetime reservation closes all these gaps.

Open risks: this enforces ownership and controlled buffer growth, not exact allocator/RSS accounting. Parser/extractor internals still need bounded temporary workspace or budget cooperation; an outer wrapper cannot enforce their allocations.

Read-only analysis completed; no files edited, commits or pushes. Tests and memory measurements were not run, and no production OOM is claimed.