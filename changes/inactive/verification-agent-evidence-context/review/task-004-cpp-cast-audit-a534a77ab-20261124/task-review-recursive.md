# Recursive and encoded cast discovery audit

## Immutable snapshot and contaminated-run limitation

The live fork checkout changed during this audit. A specialist check observed
HEAD `53ec40ef76b8f674732363ae0c6455c36d2cf3ce`; the root additionally found
uncommitted R8-like edits in `mod.rs`/`list.rs`. The exact compiled input of
those live-checkout probes was therefore not the assigned immutable candidate.
**All initial differential probe results are contaminated and excluded from
candidate evidence**, including known14's apparent agreement and the new
mismatch counts. They must not close, reject or independently confirm findings.
The observed extension-context edits explain apparent known14 agreement, but
that diagnosis is not candidate execution proof.

Root created the detached snapshot
`/tmp/wyrd-cpp-cast-audit-a5c1d8a` at
`a5c1d8aba0c74e5a316ed62646443afb374f5eb9`. This specialist verified that SHA
and an empty `git status --short`. All subsequent fork source reads use this
snapshot only. Original source-line references below name the a5c1d8a contents
and remain valid in the detached snapshot. No live edits were reverted or
modified. The source-backed proposals remain discovery proposals pending
independent validation and clean snapshot execution.

The four temporary runners and startup hooks now accept the snapshot path
(argument 1, or `WYRD_CAST_PROBE_FORK`; default is the detached path above).
Each runner verifies the original candidate SHA and refuses tracked changes
in the reviewed Arrow owners and harness before invoking Cargo. Each startup
hook loads the corpus from that same snapshot. Root owns every Cargo call.
Rerun all four commands below on the snapshot; do not reuse earlier report
contents. Output paths are refreshed by the wrappers.

## Clean snapshot executions received

Root reran the first two diagnostic groups against the detached, clean
`/tmp/wyrd-cpp-cast-audit-a5c1d8a` snapshot at original
`a5c1d8aba0c74e5a316ed62646443afb374f5eb9`. This specialist inspected both
fresh result files and rechecked the snapshot SHA and empty status. Root owns
execution; this specialist did not run Cargo.

| Root result file | Result | Candidate-bound observations |
|---|---|---|
| `/tmp/wyrd-pinned-recursive-audit/report.txt` | Exit 101; 14 executions, 8 mismatches | Cases 0 and 4 reproduce known14; 7–10 reproduce REC-LIST-EVAL; 11 reproduces REC-MAP-SORTED; 13 reproduces REC-DICT-ENCODE index overflow. Cases 1–3,5–6 controls match. Case 12 also matches: logical dictionary equality does not establish identical physical encoding. |
| `/tmp/wyrd-pinned-recursive-audit-extra/report.txt` | Exit 101; 5 executions, 5 mismatches | Cases 0–1 reproduce REC-CHILD-NULLABILITY (Rust InvalidArgumentError against reference success); case 2 reproduces REC-FSL-ZERO (Rust length 0 against reference length 2); cases 3–4 reproduce REC-LISTVIEW-EVAL with the exact predicted values. |

Thus 13 of these 19 pinned executions disagree: two known14 executions and
11 new-case executions. Six source-local new proposal families have at least
one candidate-bound differential mismatch; REC-IDENTITY-DISPATCH and the
additional dictionary Boolean/date/selection cases await their clean reruns.
These runtime observations support discovery; independent finding validation
and stable ID assignment remain outstanding. They do not constitute historical
TDD RED or permanent regression coverage. All earlier live-checkout results
remain invalidated, including earlier apparent known14 agreement.

Assigned specialist: recursive/encoded conversion. Discovery result: **proposed
FIX_REQUIRED**, subject to fresh independent validation. Seven new source-local
proposals below, plus retained FIND-TASK-004-14. Stable new IDs belong to the
validator (starting at 16). This is not the integrated acceptance verdict.

## Subject, authority and evidence boundary

- Wyrd `a534a77abac73fe75a49a718c2229d86a0d07971`; latest range
  `e6c0d31e7..a534a77ab`.
- Fork candidate source snapshot `/tmp/wyrd-cpp-cast-audit-a5c1d8a`,
  `a5c1d8aba0c74e5a316ed62646443afb374f5eb9`; latest range
  `081c0f8..a5c1d8a`, cumulative port
  `ede787d7bf407ab4083e656e2859e3154c9bcf1c..a5c1d8a`.
- C++ `/home/thorrester/Documents/GitHub/arrow-cpp-ref`,
  `31b4b6c0a0a7e7c117312d285541a21446675ec6`; PyArrow 24.0.0.
- Approved working spec revision 13, REQ-006, blob
  `f24867b62bab17da9432c74e2ea6dd2d3b42b389`; finalized design
  `design/schema-cast-root-cause.md`, blob
  `c8ec74c7c295d06a037968738f3fc3d5fda8cf31`.

Read the task-review skill, root instructions, workflow, maintainer style,
agent-doc index/Rust guide, testing map, original TASK-004, R7, and R8's
retained FIND14 diagnosis. Applicable architecture: `wyrd-design.md` log_table
paragraphs at 558 onward and `bifrost-design.md` declared-type boundary at 661
onward. No additional AGENTS files were found under the assigned shared-client
or change paths or either reference checkout. CodeGraph was used before Wyrd
code navigation. Fork source was read directly because it has no index.

REQ-006 explicitly requires the general fork cast operation's dispatch,
options and evaluation semantics; its only exception concerns invalid nonnull
UTF-8. These proposals require no new SDK arguments or Bifrost storage types.
General Arrow boundary defects remain material even for targets Bifrost cannot
store. Wyrd's caller at `crates/shared/wyrd-client/src/experiments/table.rs:225–242`
uses the DataType entry with SAFE and maps failure to stable InvalidInput.

The orchestrator reports a fresh unchanged baseline PASS; see
[execution-evidence.md](execution-evidence.md). This specialist ran **only
PyArrow diagnostics**, from Wyrd via mise, and source inspection. No Cargo,
benchmarks, implementation edits, commits or pushes were run. All reference
outcomes stated below were executed in PyArrow 24.0.0; Rust outcomes began as
source-derived predictions; the clean snapshot execution table above identifies
which are now reproduced and which still await root execution.
At initial inspection the assigned HEADs matched and the fork was clean; later
source movement invalidated live-checkout runtime attempts as described above.

All new cases use SAFE (six flags false). Existing recursive calls retain the
conversion options; the discrepancies concern which input reaches those calls,
representation construction, or dispatch. They do not propose scalar-kernel
changes. Existing option passthrough cases remain useful carried evidence.

## Source-local implementation proposals

Paths prefixed `Rust` are relative to the fork; paths prefixed `C++` are relative
to `cpp/src/arrow/compute/` in the reference checkout. All proposals cite
REQ-006/full-operation evaluation and dispatch.

### REC-LIST-EVAL — INCORRECT: list selection and conversion order remain legacy

**Locations:** Rust `arrow-cast/src/cast/list.rs:133–217,279–343`;
C++ `kernels/scalar_cast_nested.cc:72–130,250–292`.

Two concrete directions expose incomplete reference selection semantics:

1. Build ListArray offsets `[0,1,2]`, string children `["bad","2"]`, slice
   rows `(1,1)`, cast to List<Int32>. C++ succeeds `[[2]]`; its nonzero-offset
   branch slices children before conversion. Rust `cast_list_values` converts
   the complete child array and refuses parsing `"bad"`. LargeList has the
   same discrepancy. Cross-offset-size `cast_list` likewise converts all
   children; the probe checks same-width variants only.
2. Build ListArray offsets `[0,1]`, children `["2","bad"]`, cast to
   FixedSizeList<Int32,1>. C++ refuses Invalid because `CastVarToFixedList`
   casts the full child array before selection. Rust selects `first_pos..cap`
   first and succeeds `[[2]]`. LargeList has the same discrepancy.

This changes success/refusal in both directions for valid physical Arrow
containers. Correction owner: existing list conversion kernels under conversion
context; implement the reference's distinct ordering for each registered path,
including corresponding map slicing where shared. Do not generalize a uniform
"logical values only" policy: it would fix one direction and break the other.
Keep legacy entry semantics unchanged.

Probe: first runner cases 7–10. Permanent closure should preserve physical
children and slices through the C Data Interface, rather than reconstructing
only logical lists. The literal C++ `Slice(offsets[0], offsets[length])` is
part of the pinned behavior; do not silently substitute a mathematically
preferred length while porting it.

### REC-DICT-ENCODE — INCORRECT/MISSING: plain binary/string dictionary targets use value-specific legacy packers

**Locations:** Rust `arrow-cast/src/cast/dictionary.rs:380–524,567–590`
(Date32 branch at 438 onward), called from `cast/mod.rs:1248–1259`;
C++ `kernels/scalar_cast_dictionary.cc:51–87,102–109`.

C++ first dictionary-encodes source strings/binary, casts indices, then casts
the dictionary values using the same context. Rust dispatches by target value
type and casts rows before building/deduplicating a target dictionary.

- Source strings `["0"*i+"1" for i in range(129)]`, target
  Dictionary<Int8,Int32>: C++ refuses Invalid, index 128 does not fit Int8.
  Rust predicts success with 129 rows of integer 1 and one dictionary value,
  because conversion collapses distinct spellings before key allocation.
- `["true",null,"false"]` to Dictionary<Int8,Boolean>: C++ succeeds
  `[true,null,false]`; Rust's target switch has no Boolean packer and returns
  CastError/Invalid.
- `["2024-01-01"]` to Dictionary<Int8,Date32>: C++ succeeds with that date;
  Rust's date branch first tries to cast the original string to Int32 and
  refuses, instead of using string-to-date conversion on encoded values.
- `["1","01"]` to Dictionary<Int8,Int32>: C++ has dictionary values
  `[1,1]`, indices `[0,1]`; Rust predicts values `[1]`, indices `[0,0]`.
  This is supporting physical evidence; the concrete refusal and missing
  supported targets above establish materiality independently of whether the
  comparator considers the two encodings logically equal.

Smallest coherent correction: at the existing dictionary conversion owner,
encode base-binary sources in their source type, then reuse the existing
dictionary-to-dictionary index/value conversion under the full context.
Preserve the C++ index-before-value error order, all-value evaluation for a
dictionary target, and selected-only evaluation for a primitive target. Avoid
adding a parallel collection of Boolean/date-specific packing workarounds.

Probes: first runner cases 12–13; dictionary runner cases 0–3. Its controls
use dictionary keys `[0,null]`, values `["2","bad"]`: primitive Int32 should
succeed `[2,null]`, dictionary Int16/Int32 should refuse Invalid. These controls
protect the already closed selected-dictionary behavior.

### REC-MAP-SORTED — INCORRECT: changing only the sorted flag is refused

**Locations:** Rust `arrow-cast/src/cast/mod.rs:1375–1377` and
`cast/map.rs:21–59`; C++ `kernels/scalar_cast_nested.cc:414–466,506–510`.

Source Map<Utf8,Int32,unsorted> `[[('a',1)]]`, target same key/value types with
`keys_sorted=true`. C++ succeeds with the target map type and the same entry.
Rust registers Map→Map but its only map branch requires equal flags, falls
through and refuses CastError. This input already is sorted; no questionable
assertion about sorting arbitrary keys is needed.

Correction owner: Map→Map branch and existing map conversion constructor;
follow reference target metadata handling in conversion mode without changing
legacy casts. Probe: first runner case 11. Closure should compare actual target
type and entries, not just successful array construction.

### REC-FSL-ZERO — INCORRECT: a zero-width fixed list loses its row count

**Locations:** Rust `arrow-cast/src/cast/mod.rs:1264–1283`,
`arrow-array/src/array/fixed_size_list_array.rs:187–202`;
C++ `kernels/scalar_cast_nested.cc:298–325`.

Source FixedSizeList<Int32,0> `[[],[]]` with no validity bitmap; target
FixedSizeList<Int64,0>. C++ succeeds with length 2. Rust converts the empty
child and calls `try_new`, which infers length 0 when size=0 and nulls=None.
The returned result therefore silently loses two rows. This is separate from
extension empty-input ordering: the parent is nonempty and has no extensions.

Correction owner: fixed-list conversion construction, using the existing
explicit-length constructor and original parent length. Probe: extra runner
case 2. Preserve ordinary nonzero sizes and nullable zero-width parents.

### REC-CHILD-NULLABILITY — INCORRECT: list construction rejects a reference result

**Locations:** Rust `arrow-cast/src/cast/list.rs:279–292`,
`arrow-array/src/array/list_array.rs:235–240`;
C++ `kernels/scalar_cast_nested.cc:108–131`.

Source List<nullable Int32> `[[null]]`; target List<nonnullable Int64>.
C++ succeeds with `[[null]]` and target child nullable=false. LargeList behaves
the same. Rust converts the child then `GenericListArray::try_new` refuses
InvalidArgumentError because a nonnullable field contains nulls. PyArrow
`result.validate(full=True)` also succeeds for the List case; this is not the
invalid-UTF8 exception or an invalid source.

Correction owner: conversion-mode list result representation/construction at
the Arrow boundary, retaining the reference type, values and sound array
invariants. Do not weaken Wyrd registration or globally disable validation, and
do not manufacture a second approved exception. If the existing representation
cannot carry the result, record the exact constraint rather than claim parity.
Probe: extra runner cases 0–1. Struct's explicit nullable→nonnullable null
refusal is a different C++ rule and must remain intact.

### REC-LISTVIEW-EVAL — INCORRECT: Rust follows sizes where the pinned reference follows adjacent offsets

**Locations:** Rust `arrow-cast/src/cast/list.rs:346–403`;
C++ `kernels/scalar_cast_nested.cc:72–130,489–500`.

Build ListViewArray with backing offsets `[0,2,3]`, sizes `[1,1,1]`, children
Int32 `[10,20,30,40]`, then slice rows `(0,2)`, and cast to List<Int64>.
C++ succeeds `[[10,20],[30]]`: registered `CastList<ListViewType,ListType>`
reads adjacent offsets and ignores sizes. Rust gathers by the view sizes and
predicts `[[10],[30]]`. The LargeListView→LargeList variant also differs.

The backing offsets deliberately include the third entry, so C++'s read of
offsets[length] is in bounds. No claim is made about unpadded inputs where
reference reads could go out of bounds. Both shown reference outputs were
executed successfully.

Correction owner: registered conversion-mode listview-source list kernels;
preserve the pinned evaluation semantics without changing legacy listview
casts. Probe: extra runner cases 3–4. Do not declare parity merely because the
Rust output better matches the logical view's intended rows: REQ-006/design
explicitly retain reference container evaluation quirks.

### REC-IDENTITY-DISPATCH — INCORRECT: listview field-name identity reaches unsupported dispatch

**Locations:** Rust `arrow-cast/src/cast/mod.rs:1116–1144`;
C++ `cast.cc:101–119`.

Source ListView<source_name:Int32> `[[7]]`; target
ListView<target_name:Int32>. C++ DataType::Equals considers these types equal,
and CastMetaFunction returns a renamed array view before kernel lookup. Rust
DataType equality includes child field names; it falls through to
`cpp_registered`, which returns false for listview targets, and predicts
NotImplemented. LargeListView has the same problem.

This is an ordinary field-name equivalence issue, with no extension metadata,
no conversion of numeric values, and no empty parent. It is distinct from
known FIND14 and from REC-LISTVIEW-EVAL's registered source→list kernel.

Correction owner: reference-mode type-equivalence/identity dispatch at the
existing cast owner; preserve the requested field descriptors while taking
the reference identity path. Keep genuine unsupported listview conversions
refused. Probe: identity runner cases 0–1.

## Retained FIND-TASK-004-14

Do not renumber or split the extension cause. First runner cases 0–6 cover:
List<tinyint> `[[0,1,3]]`→List<smallint> (C++ TypeError, predicted Rust
success), identical-extension and extension-to-storage controls (C++ success),
empty nested conversion (C++ success), empty Struct<x:Int8>→smallint
(C++ success, predicted Rust NotImplemented), nonempty Struct→smallint and
empty Struct→plain Int16 negative controls (C++ NotImplemented). The pinned first runner now reproduces both mismatches (cases 0 and 4)
and all five controls agree. No rediscovery claim is made.

## Coverage matrix

| Assigned source family | Comparison and result | Remaining limit |
|---|---|---|
| List/LargeList→List/LargeList | Registrations match; selection differs for nonzero parent offsets (REC-LIST-EVAL). Options propagate. | Same-width runtime probes supplied; cross-width discrepancy traced, not separately probed. |
| Variable→fixed list | Full-child cast in C++ versus select/pad-before-cast in Rust (REC-LIST-EVAL). | Null padding and error precedence reviewed by source; not all physical layouts executed. |
| Fixed→fixed/variable list | C++ size refusal and recursive context present; zero-width parent construction loses length (REC-FSL-ZERO). | Sliced FSL backing children may need a focused follow-up if validator finds the array import preserves additional trailing storage. |
| Listview/LargeListView | Source registrations include conversions to ordinary/fixed lists, no nonidentity listview target kernels. Found REC-LISTVIEW-EVAL and REC-IDENTITY-DISPATCH. | No execution on C++ layouts with insufficient offset backing. Fixed-target listview shares reference adjacent-offset logic; not separately exercised. |
| Struct | Compared field selection/duplicate consumption, missing nullable fill, missing nonnullable refusal, nullable-source null check, parent validity and child slicing (`mod.rs:2787–2840` vs C++ `CastStruct`). No additional concrete defect proposed. | Rust constructor implications for unusual nested logical-null representations not exhaustively tested. |
| Map | C++ position-based key/value conversion versus Rust owner; sorted metadata refusal found (REC-MAP-SORTED). Slice evaluation shares REC-LIST-EVAL family. | Map-specific physical-slice runtime probe not supplied. |
| Dictionary→primitive/null | C++ Take before convert matches `conversion_unpack_dictionary`; null target special case and binary-view selection rejection traced. Controls supplied. | No new exhaustive nested dictionary corpus. |
| Dictionary→dictionary / plain→dictionary | Compared index-before-value order and whole dictionary evaluation; plain source takes wrong legacy packer (REC-DICT-ENCODE). | Nested dictionary flatten shortcut traced; no distinct material mismatch asserted without a concrete reproducer. |
| Union / run-end | General cast table has no conversion families; Rust reference registration refuses nonidentity paths before legacy union/run-end helpers. Exact identities take sharing paths. | Source comparison only; no new runtime probe needed for an unsupported-operation proposal. |
| Extension | C++ source/target extension dispatch compared with field wrapper and recursive handoffs. Known FIND14 retained with positive/negative controls. | No new extension finding; dictionary extension identity context remains part of FIND14. |
| Nested nullability/empty identity | Empty registered-kernel short circuit and ordinary unsupported empty refusal retained; REC-CHILD-NULLABILITY, REC-FSL-ZERO, FIND14 distinguish different causes. | No blanket claim of complete parity across all Arrow representations. |

## Exact diagnostic requests and evidence gaps

Run serially from the Wyrd cwd; each wrapper configures the existing interpreter,
sets a `/tmp` startup hook, invokes the unchanged reference test, writes a fresh
report outside the repo, and rejects a missing/wrong selected execution count:

```sh
mise exec -- bash /tmp/wyrd-recursive-audit/run.sh /tmp/wyrd-cpp-cast-audit-a5c1d8a
mise exec -- bash /tmp/wyrd-recursive-audit-extra/run.sh /tmp/wyrd-cpp-cast-audit-a5c1d8a
mise exec -- bash /tmp/wyrd-recursive-dictionary/run.sh /tmp/wyrd-cpp-cast-audit-a5c1d8a
mise exec -- bash /tmp/wyrd-recursive-identity/run.sh /tmp/wyrd-cpp-cast-audit-a5c1d8a
```

Expected selected execution counts: 14, 5, 4, 2. Each directory contains its
`sitecustomize.py` temporary corpus and runner. Root owns Cargo execution;
the clean first14/extra5 results are recorded above; dictionary/identity reruns
remain pending. Earlier live-checkout attempts are excluded. The existing
harness imports fields and physical array data through the C Data Interface,
calls `cast_field_with_conversion_options`, and compares refusal category,
type, length, values and nulls. Temporary probes leave corpus mapping checks and
comparison logic intact, and grant no new exceptions.

PyArrow-only invocations used the pattern:

```sh
mise exec -- env PYTHONDONTWRITEBYTECODE=1 /home/thorrester/.cache/arrow-cast-reference/.venv/bin/python -c '<import temporary hook; iterate corpus.cases(); call pyarrow.compute.cast>'
```

**EVIDENCE_GAP (separate from code proposals):** the unchanged baseline's test
group inventory and 51,095 executions do not assert the above physical and
parameterized cases. Remaining Rust executions must be bound to this candidate
before claiming their reproduced differential proof; permanent regressions at
the same comparison owner are needed for closure. Temporary probes are current
diagnostics, not historical TDD RED. No process/TDD finding is invented here.

The independent validator should reconcile common causes and assign IDs, and
the orchestrator should incorporate root's actual outputs into the shared
execution record. This specialist has not validated its own proposals.
