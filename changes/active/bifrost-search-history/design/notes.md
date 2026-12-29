# Share repeated sequences in declared Variant fields

Status: finalized

[Specification](../spec.md) · [Search initiative](../../../initiatives/bifrost-search/design.md) · [Table policy](../../../initiatives/bifrost-search/interfaces.md#generic-table-policy) · [Delivery order](../../../initiatives/bifrost-search/roadmap.md)

**Let a storage caller encode repeated ordered values once and reopen
any selected row exactly.** Gateway requests, Agent messages and
replayed tool interactions are the first workloads. The same code must
work on an unrelated sequence of workflow steps. The first result is
an in-memory component in `bifrost-storage`. No table starts using it
in this change.

## What qualifies

Any table can supply a **Variant** column and a declared path to an
ordered array. Use the empty path for the root or literal object keys for
a nested value. A dotted OTel name is one key. Accept a native Variant
array or a Variant string containing a valid UTF-8 JSON array at that
location. A plain UTF-8 column, typed List or List of Struct, scalar value
or series of separate event rows stays on its existing path.

| Example supplied to the component | Declaration | Result |
|---|---|---|
| Trace `attributes` | `["gen_ai.input.messages"]` | Captured input, including replayed tool interactions. |
| Gateway `request_payload` | `["messages"]`, `["contents"]` or array-valued `["input"]` | Managed request histories in the first storage release. |
| Custom `events.context` | `["steps"]` | Repeated workflow steps without roles, text fields or trace IDs. |
| Custom `revisions` | `[]` | The Variant value itself holds the ordered array. |

The caller declares eligibility once per definition. Managed table owners
supply defaults. Custom tables opt in through versioned layout policy at
integration. This component receives resolved field IDs and paths directly.
No scan for likely histories, per-row flag, conversation ID or inference
from neighboring rows. A declaration permits sharing. The encoder decides
whether it pays for each bounded region. Search is separately selected.

For rows A, AB and another AB, keep five uses and three row endpoints.
Opening A must stop there. If B is a tool result, a retry containing B
must retain its own evidence. A standalone tool execution span remains
an independent row. The trace reader orders those rows when requested.

## Follow one recorded call

The [OTLP fixture](../../../../crates/wyrd/wyrd-testing/tests/bifrost/otlp/support.rs#L147)
records this value as a string under the literal key `gen_ai.input.messages`.

```json
[{"role":"user","parts":[{"type":"text","content":"summarize the canonical ledger"}]}]
```

[Trace projection](../../../../crates/vala/bifrost-storage/src/tables/traces/projection.rs#L534)
keeps it in `attributes`. The [Variant writer](../../../../crates/vala/bifrost-storage/src/vortex/variant/writer.rs#L49)
and [reader](../../../../crates/vala/bifrost-storage/src/vortex/variant/reader.rs#L91)
already separate storage children. They have no representation for a
shared sequence of messages across rows. [Span detail](../../../../crates/wyrd/wyrd-server-analytics/src/observe/sql.rs#L1746)
returns the attributes that the [inspector](../../../../crates/wyrd/wyrd-server/wyrd-ui/spa/features/trace/SpanInspector.tsx#L522)
opens. If a second call appends the answer, the first call must still
end at the user's question. The second call's answer must never appear
in the first. The inspector and capture contract stay unchanged.

## Follow one gateway request

A [captured gateway request](../../../initiatives/bifrost-search/telemetry.md#gateway-request-histories)
already reaches Bifrost as a redacted Variant. Supply that same shape to
this component. A request that repeats tool arguments and adds a result
must reopen with its exact recorded IDs and payload. An earlier request
must end before that result. Keep gateway data restricted within its
deployment scope. The table owner supplies eligible paths. No provider
dispatch, capture policy or response parsing belongs in the codec.

## Boundary with search

Expose bounded build and selected replay through the
[storage crate root](../../../initiatives/bifrost-search/crates.md#cross-crate-contracts).
Keep references and frames private in `vortex/variant/history`. Reuse
workspace Zstd and existing reservations. No new crate, fork pin, catalog
lookup or dependency on execution. The Vortex fork supplies reusable
physical primitives only if an integrated reader needs one.

- **Source owner.** Supply ordered elements at the declared path. An
  adapter may identify ordered subparts by source range and opaque
  security class. Without a trusted split, treat the whole element as
  restricted. Never guess a role from a provider or column name.
- **Storage.** Preserve exact elements, their order, boundaries and
  every use. The codec understands neither message roles nor tool IDs.
  Distinct calls with equal arguments must keep their original envelopes.
- **Message search, separately.** The [message extractor](../../../initiatives/bifrost-search/telemetry.md#the-supported-shape)
  owns semantic classification, decoded text and occurrence coordinates.
  The index owns reverse mappings. Exact evaluation also works over
  canonical values. Neither operation is required for storage savings.

## What a region owns

Fix tenant, table, immutable output, field, path and any source-supplied
access boundary for each sharing dictionary. Never share references
across regions, fields, security classes or representations. Several bindings in one row share one
residual for unrelated data. End the region before a scope change.

1. **Preserve the whole value.** A null column, missing path, explicit
   null, empty array and unsupported value stay distinct. Keep unbound
   fields and outer validity once per row, even with several bindings.
   Native identity uses [Variant types](../../../../architecture/bifrost-design.md#storage-format-and-variant),
   exact scalar values, nesting, array order and resolved object names.
   Equal parts share even if dictionary IDs or their widths differ.
   Rebuild valid metadata on replay. Never equate native values and JSON
   strings. Keep the latter's original byte slices, including escapes,
   whitespace, unknown fields and number spelling.
2. **Keep evidence intact.** Retain unknown keys, IDs, names, original
   arguments and results in their element or part. Keep unclassified
   bytes restricted. An outer user role cannot downgrade a nested tool
   result. Preserve malformed or unsupported values canonically. Invalid
   Variant storage fails. Never fetch referenced objects or undo redaction.
3. **Reuse only exact content.** Verify equality on hash hits. Intern
   parts independently so a changed envelope can still reuse unchanged
   payloads. Compare flat ordered element references with
   [prefix reuse](../../../initiatives/bifrost-search/telemetry.md#reversible-local-sharing).
   A prefix edge includes its parent, element and preceding JSON gap.
   Keep a terminal per row and binding, including retries and internal
   nodes. With flat references keep the row's ordered range instead.
4. **Close and read.** Use independent Zstd frames targeting 64 KiB.
   Chunk large values and isolate large tool results and restricted
   classes. Walk selected references iteratively. Gather needed frames
   once per selected batch, validate bounds, lengths and parent links
   and replay in source order. Fail corrupt selected reads without
   partial results. A frame can contain adjacent bytes. Never assemble
   sibling rows or retain a second full value through an input slice.

## When sharing pays

Evaluate each eligible region deterministically within the grant. Skip
sharing without exact reuse. Account for repeated payload bytes avoided and all additional
storage, including references, separators, residuals and frame overhead.
Keep ordinary encoding on a tie, insufficient savings or inability to
establish benefit within budget. A count of repeated values alone cannot
establish compressed savings. Compare actual retained bytes against the
equal-granularity control below. The four-way comparison is component
evidence. Production writes emit only the chosen representation.

Admit prefix encoding only if it beats flat references on retained bytes
or demonstrably reduces selected replay work at the same fidelity and
read granularity. Measure work by decoded bytes and references visited.
Otherwise keep flat references. Decide before freezing the physical layout.
Do not ship two shared formats just to run this comparison.

## Capacity and failure

The caller supplies a `CancellationToken` and a fixed byte allowance backed
by its [existing reservation](../../../../crates/vala/bifrost-storage/src/resources/mod.rs).
Reserve canonical output first. Within that allowance fix the working and
retained-output budgets before building. Charge actual backing capacities,
including temporary growth, parsing, compression, close and replay scratch.
Count caller-owned input once. A sealed result stays charged to output
until dropped. A retry recovers the working budget only. Identical inputs,
policy and grant must give identical boundaries and fallback decisions
without sampling free pod memory.

Scan JSON with original byte spans, charged state and the [interruption
bounds](../../../initiatives/bifrost-search/operations.md#one-authority-and-one-resource-owner)
even within one long string. A whole-value parse before the first check
cannot meet that bound. Check variable-width work at least every 64 KiB.
Release temporary charges on every exit.

Keep source values until commit. Try a row's bindings in declared order.
If one cannot fit beside preceding rows, undo the tentative row, close
those preceding rows and retry the whole row once in an empty region.
In an empty region keep each binding that fits, leave any that do not
fit canonical and continue in order. If X and Y each fit alone but only
one fits together, X wins when declared first. Commit the row once.
If optional close fails admission, return the uncommitted rows canonically.
Mandatory allocation failure, corruption and cancellation abort the
operation without returning partial results.

## What proves the optimization

Use small, deterministic in-process checks at the storage owner. No timers,
workload runner or test-only encoder. Drop inputs and the builder before
replay. Compare every selected value with independently held expectations.

**Count actual bytes.** Use a fixed sequence of 16 calls, each appending
one distinct one-part message with about 4 KiB of varied, reproducible
text. Keep each earlier message and its preceding gap byte-identical.
Include unrelated attributes. Freeze the input independently of the codec
and use a grant large enough for one region. Compare the very same rows.

- **Equal read granularity.** Compress the canonical Variant metadata, values, validity
  and offsets in row order with the same Zstd settings and 64 KiB frame
  target. Pack across rows so compression can exploit repetition. Count
  actual compressed lengths, excluding unused capacity. Decode and compare
  with the original rows.
- **Whole-segment comparison.** Compress those same canonical bytes as
  one Zstd level 3 frame. Check replay and record its size separately.
  The [compact writer](../../../../crates/vala/bifrost-storage/src/vortex/mod.rs#L1031)
  can exploit repetition across many rows. This comparison catches
  savings that disappear when ordinary compression sees a longer history.
  Real file measurements remain necessary.
- **Flat references.** Intern exact parts and elements once and store
  ordered references for each row, including gaps and boundaries.
- **Prefixes.** Reuse the same parts and elements, replacing repeated
  reference sequences with shared edges and row terminals.

For both shared candidates count all retained allocations after close,
including full backing capacity, dictionaries, headers, frames, topology,
residuals and exceptions. Count each allocation once. Reconcile with the
reservation independently and report peak scratch separately. Verify
exact replay for all four representations.

Require the selected shared result to be **smaller than the 64 KiB
control** on the growing fixture. Report all four byte counts and the
prefix decision. All 16 histories fit one region. Verify 136 uses, 16
distinct payloads entering shared compression once each and 16 row
endpoints. For the prefix candidate expect 16 non-root nodes and at
most 15 stored inter-element gaps for 120 uses. Distinct high-entropy
elements with no reuse must select ordinary storage. Include a weak
repeat where overhead outweighs reuse to catch a frequency-only rule.

| Focused check | Failure it exposes |
|---|---|
| Replay the captured OTel JSON string, native gateway `messages`, `contents` and array `input`, and unrelated workflow steps through the same operations. Include two paths, missing, empty, null and escaped data. | Dependence on one schema, duplicate residuals or lost representation. |
| Use a tool loop with parallel calls, a retry under a different ID, a large result repeated inside a user message and a changed envelope. Supply classified ranges and also exercise the restricted default. | Merged identities, reordered results, lost part reuse or restricted bytes in ordinary frames. Semantic recognition is tested separately by the adapter owner. |
| Reuse A, AB, ABC, ABD, BD and AB. Isolate C as a large tool result and D as unrelated multi-frame data. | Recover 13 uses including B in five rows. Reading both AB rows skips C and D and decodes only required frames once. Reading each branch must exercise its skipped frames. Corrupt selected references or frames must fail. |
| Compare equal native elements under shifted dictionary IDs and different names or types under forced hash collisions. Repeat identical text across scope boundaries. | False equality, missed reuse or references crossing boundaries. |
| Check fit, rollover, oversized data, close refusal and competing bindings in both orders. Cancel during a large string and replay. | Lost or duplicated rows, unstable fallback or leaked charges. |

## Delivery boundary

This change ends at the in-memory storage operation. No append work,
production writer or reader wiring, registration, SQL, SDK, public switch,
migration, reindex job or benchmark. There is no cutover here. It can run
alongside search-text before OLAP handoff. Keep server journeys, actual
range reads, publication and Forge rewrites for [integration](../../../initiatives/bifrost-search/roadmap.md#earliest-benefit-for-agent-telemetry).

Component evidence covers only in-memory bytes and replay work.
[Integrated qualification](../../../initiatives/bifrost-search/qualification.md#agent-telemetry)
must measure actual compressed files, publication, selective reads and
settled bytes after Forge. Rebuild references from surviving rows on
each rewrite. The first production storage milestone requires [gateway
acceptance](../../../initiatives/bifrost-search/qualification.md#gateway-storage)
alongside trace access and custom opt-in. The in-memory checks alone
cannot close that obligation.
