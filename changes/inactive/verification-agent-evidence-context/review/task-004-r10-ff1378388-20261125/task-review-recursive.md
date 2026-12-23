# TASK-004 R10 recursive/comparator specialist review

Discovery disposition: **proposed FIX_REQUIRED**, pending independent validation.
One concrete implementation proposal concerns UTF-8/capacity refusal ordering.
One narrower evidence proposal concerns the explicitly assigned run-end-encoded
null-field example. This is a specialist report, not the integrated verdict.

## Immutable subject and authority

- Wyrd candidate `ff137838838bdc2a80622c41654a5f32ae859d48`; R10 base
  `d4c763475`, R9 base `520357872`.
- Arrow candidate `ba5f9c27d4dccaf7e8fbcf88f023d06077ce3d9a`; R10 base
  `95cf6fc8b5008433fc973e120b235d70b3466fa3`, R9 base
  `53ec40ef76b8f674732363ae0c6455c36d2cf3ce`.
- Wyrd production pin `2cbf7f09cd9702dc5261420d5aa67e202d4031f5`.
  `git diff 2cbf7f0 ba5f9c2 --name-only` contains only
  `arrow-pyarrow-testing/tests/cast_reference.rs` and its `corpus.py`.
  Production sources are identical across those two commits.
- Approved working spec revision 15, verified with `git hash-object`:
  `fb62d3ee64fe40572bd29cb33fcd73fc5cd09389`, REQ-006/009.
- Local Arrow C++ reference `/home/thorrester/Documents/GitHub/arrow-cpp-ref`,
  `31b4b6c0a0a7e7c117312d285541a21446675ec6`; executed PyArrow 24.0.0.
- Original TASK-004; R9 packet and validated recursive findings in
  `review/task-004-cpp-cast-audit-a534a77ab-20261124/`; R10 packet and audit in
  `review/task-004-r9-full-cast-audit-95cf6fc-20261125/`.

Read the task-review skill, supplied/root AGENTS, workflow, maintainer style,
testing references, agent-doc index/Rust/errors guides, architecture authority
map, Wyrd log_table ownership and Bifrost declared-type boundary. No additional
AGENTS files exist under the assigned shared-client/change directories.
CodeGraph preceded Wyrd source navigation. Arrow has no index and was read
directly. Only this report was written; no Cargo, production edits, commits,
pushes, benchmarks or remote research were performed by this specialist.
Working documents are intentionally dirty and supplied as authority; they do
not change the immutable production subject. Arrow HEAD remained the candidate
and clean when checked.

## Navigation and bounded coverage

Wyrd `experiments/table.rs:225` calls the one SAFE DataType conversion and
maps failure to `WYRD_EXPERIMENT_422_INVALID_INPUT`; equal schemas share the
batch. R10 changes its test and dependency pins, not the publication pipeline.
The field-aware Arrow entry delegates to `cast_field_with_context`, then the
existing dispatcher and recursive list/map/struct/dictionary owners. The two
opt-in entries map constructor `InvalidArgumentError` to `CastError` through
`invalid_result`; legacy entries do not.

| Assigned area | Source/assertions/evidence | Assessment |
|---|---|---|
| R10 scenario 4, extension registration | `mod.rs:1026` rejects unregistered storage targets before empty/identity evaluation. C++ `scalar_cast_internal.cc:289–309` installs null and extension kernels together. ExtensionStorage has 7 executions, no mismatches; all extension registries have 308 passing executions in `g-ext.txt`. | PASS for executed ListView/LargeListView/Dictionary→Null and ordinary storage control. Union/REE/Null-storage cases remain explicitly source-only, not claimed executed. |
| Affected R9 FIND-14 context | Existing list/map/struct recursive field handoffs remain; the new guard is inside conversion mode. Extension source/target metadata and ordinary empty unsupported controls retain the prior dispatch boundary. | Carry forward prior closure and extension rerun; no new context defect found. |
| R10 scenario 5, fixed-list selection | `FixedSizeListArray::from(ArrayData)` at `fixed_size_list_array.rs:483–493` slices child storage. Four exact approved results in ApprovedExceptions compare `[[1]]`, target descriptor included, against C++ Invalid. | PASS under revision 15; this supersedes the original full-child obligation, not an implementation workaround. |
| R9 FIND-16/18/19/21/22 | List selection/map conversion owners are unchanged by R10; ListSelection 17, NestedTypes 25, DictionaryEncoding 38 executions pass in the independent full report. Fixed-list explicit length and C++-equal relabel remain. | Carry forward prior closure. Preserve prior pointer-offset/list-view and physical-layout limits below. |
| Dictionary compatibility, R10 scenario 6 | `dictionary.rs:334–359` checks incompatibility before the view-selection refusal, retaining Null handling and selected-value conversion. ErrorCategories includes string/binary-view dictionaries and Null-typed struct fields. | PASS for the diagnosed error-category fixes. |
| FixedSizeBinary capacity, R10 scenario 6 | `mod.rs:3648` implements Binary Invalid and view CapacityError; sparse corpus covers unsliced and last-row slices. | FAIL on combined invalid UTF-8 plus excessive view offset: REC-R10-UTF8-CAPACITY below. |
| R10 scenario 7 nullability | `mod.rs:936` maps constructor refusal to Invalid; Null-typed struct values count their length at `3058`. List/LargeList, map and dictionary-null examples are exercised and exception-marked. | PASS for exercised cases; the explicit REE-null example has no executed candidate proof: REC-R10-REE-PROOF below. |
| Exception exactness | `cast_reference.rs:108,176,234`; `corpus.py:184,2140`; `harness.py:149–174`. Approved successful arrays compare exact datatype and logical ArrayData equality. Refusal exceptions require C++ success and Rust Invalid. Translation failures remain failures. | PASS for the actual marked inputs. No blanket category waiver found. Logical equality is not physical-layout equality. |
| REQ-009 delivery and legacy behavior | Production Wyrd behavior unchanged in R10. Arrow guard/capacity/category changes are conversion-only. Main reports shared selector, journeys and fork suite green. | Preserve prior integrated evidence; no claim to independently execute journeys or every legacy input. |

This review did not restart the complete operation audit. It examined the latest
diff, affected R9 owners, R10 scenarios 4–7 and the comparator change.

## REC-R10-UTF8-CAPACITY — INCORRECT

**Authority:** REQ-006 requires the pinned operation's evaluation/refusal
semantics; R10 scenario 6 owns FixedSizeBinary capacity and error categories.
None of revision 15's exceptions permits CapacityError instead of Invalid for
invalid bytes under SAFE. The invalid-UTF8 exception also specifically requires
Invalid, not an arbitrary refusal.

**Locations:** Arrow `arrow-cast/src/cast/mod.rs:2159–2173,3648–3684`;
C++ `cpp/src/arrow/compute/kernels/scalar_cast_string.cc:496–505,532–540`;
permanent corpus `arrow-pyarrow-testing/tests/cast_reference/corpus.py:2125–2137`.

**Starting state/trigger:** A valid FixedSizeBinary array with width `1<<20`,
length 2049, no nulls, a data buffer of the required length, and first byte
`0xff`. Cast SAFE to Utf8View. A sparse file supplies the buffer; only the
first byte needs writing. The invalid data is valid binary input.

**Expected:** C++ validates UTF-8 before checking the last view offset and
returns Invalid. **Actual, source-traced:** Rust first casts to BinaryView,
where `conversion_fixed_size_binary_capacity` returns OffsetOverflowError;
the subsequent BinaryView→Utf8View validator is never called. The comparator
maps that error to ArrowCapacityError. The same ordering exists in the Wyrd
production pin, since the final commit changes only comparison files.

**Executed reference evidence:** Local PyArrow 24.0.0 returned:

```text
binary_view ArrowCapacityError Failed casting from fixed_size_binary[1048576] to binary_view: input array too large for efficient conversion.
string_view ArrowInvalid Invalid UTF8 payload
```

Main executed the exact differential command below against the candidate.
`/tmp/wyrd-r10-review-capacity-probe.log` and
`/tmp/wyrd-r10-recursive-capacity.txt` confirm **1 of 2 executions mismatches**:
BinaryView agrees on ArrowCapacityError; Utf8View returns Rust
ArrowCapacityError (`Offset overflow error: 2147483648`) against C++ Invalid
(`Invalid UTF8 payload`). This specialist inspected both outputs; main owned
the Cargo execution. The failure is behavioral, not compilation or setup.
There is no pending Rust execution for this finding. R10 itself records the
ordering limit, but that limit is not an approved exception. The permanent
capacity fixtures contain zeros only, so their green result cannot disprove
this path.

**Consequence:** The fork's general opt-in operation exposes the wrong public
refusal category for supported binary input. This does not claim publication
of bad data or a distinct Wyrd error code, since Wyrd maps both refusals to its
stable invalid-input code. The general Arrow operation is explicitly in scope
even for representations outside Bifrost's stored types.

**Smallest correction:** At the existing conversion-only FixedSizeBinary→string
owner, preserve C++ validation-before-view-capacity order while retaining sound
Rust strings and legacy behavior. Add the identical sparse invalid-first-byte
case beside ErrorCategories with BinaryView as a control. Do not add an
exception, populate a 2 GiB value, or change the comparator to hide the category.

## REC-R10-REE-PROOF — EVIDENCE_GAP

**Authority:** R10 scenario 7 explicitly includes a struct field holding a
dictionary **or run-end-encoded null**, under REQ-006's approved nullability
exception. Runtime proof and source proof must be distinguished by the review
skill. This finding proposes proof only, not a production change.

**Location:** `corpus.py:2140–2150` exercises dictionary-null fields but no REE
field. ExtensionStorage separately excludes REE storage because of the FFI
boundary; that exclusion does not execute the nullability branch.

**Concrete example:** Struct field `a` contains RunEndEncoded<Int16,Int32>
with run ends `[1,2]`, values `[1,null]`; both struct rows are valid. Target
has the identical REE type but `a` is non-nullable. Executed PyArrow accepts
`[{a:1},{a:null}]` with the requested non-nullable field. Rust source predicts
Invalid: the identity child conversion is followed by
`StructArray::try_new_with_length`, whose `struct_array.rs:169–178` checks
`logical_nulls()`, and `invalid_result` maps its constructor refusal.

**Missing proof/consequence:** No permanent REE case or candidate-bound Rust
execution of it was found in the supplied evidence. General passing counts do
not establish it. This is not a claim that the implementation is wrong.

**Smallest correction:** Supply a focused native Rust assertion of Invalid for
this exact valid-parent example using the existing conversion entry and safe
REE constructor, paired with the local reference result below; importing it
through PyArrow is unnecessary if that boundary cannot carry it. Record the
actual test selector after adding it; do not invent a currently nonexistent
test name or require production churn. Validator should independently assess
whether existing equivalent-family proof already suffices before retaining
this evidence proposal.

## Comparison precision, totals and recorded limits

Read `/tmp/wyrd-r10-review-reference.{log,txt}` produced by main: **55,007
executions, zero mismatches, 137 approved differences, 54,870 agreements**.
The implementation's `full15.txt` has the identical total. These are executions,
not distinct C++ tests, independent causes, or exhaustive parameter coverage.

The 137 approved differences break down as 96 invalid-UTF8, 17 unrepresentable
local-time, 7 undefined Decimal64 shift, 6 wrapped zoned years, 4 non-nullable
null results, 4 fixed-list selection, and 3 bundled-zone differences.
Successful exception arrays appear only on the Decimal64 and fixed-list cases,
with variants disabled and explicitly supplied expected values/types. Thus the
new `excepted` branch allowing success against C++ refusal is bounded by actual
case annotations and exact approved output, rather than allowing any success.
None of the new cases involves extension output identity. The unchanged
top-level extension comparison is separate from logical ArrayData equality.

Preserve the recorded limits: the comparator does not establish child values
under null wrong-length lists, retained unselected fixed-list child storage,
or dictionary-of-list source item names. Prior list slicing uses buffer
pointer offset to approximate the C++ parent offset; view final-offset
approximation and padded reference fixtures remain recorded limits. Union,
REE and Null extension storage remain source-only. The sliced FSB→Binary/Utf8
case is excluded because C++ produces wrapped invalid offsets; only views are
compared there. None of these is silently counted as newly executed proof.

## Historical TDD assessment

The supplied R10 `red-ExtensionStorage.log` has the expected 6/7 behavioral
mismatches; `red-ErrorCategories.log` has 14/16; `red-ApprovedExceptions.log`
has 13/33 (10 approved differences already recognized); `red-NestedTypes.log`
has 2/25. These are behavior RED, not compile/setup errors. Corpus commit
`7ea3343` precedes the corresponding production fixes. Their GREEN reports,
and the final independently run comparator, support R10's recorded test-first
sequence for these affected cases. The revision-15 fixed-list change is a
comparison/approved-contract change, with no production fix to stage after RED.

Preserve the recorded **R9 identity-dispatch TDD violation**: identity code was
written before its corpus rerun. Current success cannot repair that history.
The two new proposals above are review observations, not historical RED.

## Exact diagnostic commands

All Cargo execution belongs to main and must remain serial. The following
command executes only the two new capacity-order cases against the immutable
candidate using the existing comparator; it changes no repository source.
Main executed it: two executions, BinaryView agreement and Utf8View category
mismatch, as predicted. The two output paths are recorded above.

```bash
mise exec -- /home/thorrester/.cache/arrow-cast-reference/.venv/bin/python - <<'PY'
import os, pathlib, subprocess, tempfile
root = pathlib.Path('/home/thorrester/Documents/GitHub/arrow-rs-cast-policy')
with tempfile.TemporaryDirectory(prefix='wyrd-r10-recursive-') as d:
    pathlib.Path(d, 'sitecustomize.py').write_text(f"""
import sys
sys.path.insert(0, {str(root / 'arrow-pyarrow-testing/tests/cast_reference')!r})
import corpus
import pyarrow as pa
import tempfile
def probe():
    w, n = 1 << 20, 2049
    with tempfile.NamedTemporaryFile() as f:
        f.write(b'\\xff')
        f.truncate(w*n)
        f.flush()
        with pa.memory_map(f.name, 'r') as m:
            a = pa.Array.from_buffers(pa.binary(w), n, [None, m.read_buffer(w*n)])
            for i, t in enumerate([pa.binary_view(), pa.string_view()]):
                yield 'CapacityUtf8Order', i, corpus.exact(a, t, 'oversized FSB with invalid first byte')
corpus.cases = probe
corpus.unmapped_tests = lambda: []
""")
    py = '/home/thorrester/.local/share/uv/python/cpython-3.14-linux-x86_64-gnu'
    env = dict(os.environ, PYO3_PYTHON=py+'/bin/python3.14',
        LD_LIBRARY_PATH=py+'/lib', PYTHONDONTWRITEBYTECODE='1',
        PYTHONPATH=d+':/home/thorrester/.cache/arrow-cast-reference/.venv/lib/python3.14/site-packages',
        CAST_REFERENCE_REPORT='/tmp/wyrd-r10-recursive-capacity.txt')
    subprocess.run(['cargo', '+1.98.1', 'test', '--locked', '--test', 'cast_reference',
        'cast_matches_arrow_cpp_reference', '--', '--exact', '--nocapture'],
        cwd=root/'arrow-pyarrow-testing', env=env, check=True)
PY
```

Exact reference-only REE probe (executed with the same interpreter directly
after `mise exec` failed with an invalid `orca-linux.AppImage` shim; no Cargo
was run to work around that setup error):

```bash
mise exec -- env PYTHONDONTWRITEBYTECODE=1 /home/thorrester/.cache/arrow-cast-reference/.venv/bin/python - <<'PY'
import pyarrow as pa, pyarrow.compute as pc
r = pa.RunEndEncodedArray.from_arrays(pa.array([1,2], pa.int16()), pa.array([1,None], pa.int32()))
s = pa.StructArray.from_arrays([r], names=['a'])
t = pa.struct([pa.field('a', r.type, nullable=False)])
o = pc.cast(s, t, safe=True)
print(pa.__version__, o.to_pylist(), o.type)
PY
```

Observed: PyArrow 24.0.0, `[{'a': 1}, {'a': None}]`, requested non-nullable
REE field. The capacity reference-only probe used the same sparse-file shape
as the differential command, with `mmap.ACCESS_READ` and `pa.py_buffer`;
its observed statuses are recorded above. The now-executed capacity defect
and separate REE proof proposal require independent validator disposition,
not a fresh operation-wide audit. No capacity probe remains pending.
