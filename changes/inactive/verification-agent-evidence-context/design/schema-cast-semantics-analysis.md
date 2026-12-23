# Deep analysis: the complete schema-conversion operation

Status: diagnosis retained. The maintainer subsequently selected the complete
C++ cast semantic port into the existing Arrow Rust dispatcher, approved in
spec revision 12. [The finalized design](schema-cast-root-cause.md) supersedes
the architecture options below; these diagnostics remain historical evidence.
No production or fork source was modified during the analysis.

## Finding in one sentence

Wyrd replaced a complete PyArrow safe-cast operation with a different Rust Arrow
operation, then treated individual numeric checks as if they restored the whole
operation. Conversion policy, evaluation domain, null handling, structural
projection and intermediate casts are separate parts of that semantic contract.
The current implementation and its acceptance plan did not establish all of them.

This is broader than a missing dictionary check. The earlier Wyrd traversal was
a symptom patch. Moving one policy into the correct kernel owner improves
ownership but does not establish equivalent end-to-end behavior.

## Sources and scope of investigation

- Wyrd candidate: 0b29b08c82ceecfaa0573329fafae9ab5dc6cac9.
- Actual managed fork: ede787d7bf407ab4083e656e2859e3154c9bcf1c in
  /home/thorrester/Documents/GitHub/arrow-rs-cast-policy.
- PyArrow 24.0.0, the implementation's recorded reference, executed locally.
- Apache Arrow C++ 24.0.0 original source, linked below.
- Earlier Python table_ipc at d951b2abe used table.cast(schema) before export.
  Shared Rust cast_batch introduced by 2fba87ab3 used cast_with_options with
  safe:false. Current cast_batch calls the fork's new fractional-only entry.

I traced both source implementations and executed small in-process Rust and
Python probes of scalars, dictionaries, slices, null parents, structs, maps,
decimal rescaling, numeric precision and temporal downscaling. I also executed
three public Python SDK→server→Bifrost readback probes. These are diagnosis,
not an exhaustive conformance or performance result. They are not new product
requirements retroactively added to earlier narrow review verdicts.

## 1. The error-ordering difference is fundamental

Current Rust dictionary unpacking is:

    take(cast(dictionary_values), row_keys)

Arrow C++ dictionary-to-plain conversion performs:

    cast(take(dictionary_values, row_keys))

These are not interchangeable when cast can fail. With values [1.5, 2.0] and
keys [1], the first operation errors before selecting the valid row; the second
converts only [2.0]. Existing Rust overflow handling exhibits the same issue:
unused 1e300 still causes an Int8 conversion error even with the legacy cast.
The new fractional policy exposed an already different evaluation model.

This is a partial-operation ordering problem, analogous to evaluating a failing
expression before a filter that would exclude it. Adding more error predicates
at the leaves does not correct the evaluation domain. Fixing one leaf or one
physical representation cannot prove correctness of the composed operation.

Evidence: fork cast/dictionary.rs::unpack_dictionary casts values before take;
Apache Arrow C++ scalar_cast_internal.cc::UnpackDictionary selects before Cast:
https://raw.githubusercontent.com/apache/arrow/apache-arrow-24.0.0/cpp/src/arrow/compute/kernels/scalar_cast_internal.cc

## 2. The numeric flag is not the original safe-cast policy

The fork's CastContext.refuse_fractions affects floating/decimal→integer
conversion. It does not implement PyArrow's other safe-cast policy decisions.
That narrow scope was explicit in the revised task. My earlier claim that it
would make the complete operation work was broader than the implemented policy.

Fresh results, independently compared with PyArrow and public readback:

| Input and target | PyArrow 24 safe cast | Current Wyrd, persisted result |
|---|---|---|
| Int64 9007199254740993 → Float64 | Refuses precision loss | 9007199254740992.0; Run finished |
| Decimal 1.25, scale 2 → scale 1 | Refuses rescaling loss | Decimal 1.3; Run finished |
| Timestamp 1001 ns → us | Refuses precision loss | Timestamp 1 us; Run finished |

These differences also occur in the fork's legacy cast. They are not new
arithmetic failures in integral_numeric_cast. They demonstrate that a complete
safe-operation replacement was never established by the fractional-only change.

Current code paths: cast_numeric_arrays/num_cast for integer→float;
cast/decimal.rs for decimal rescaling; timestamp unit conversion in cast/mod.rs.
C++ has distinct policy decisions for these operations rather than one generic
fractional predicate. Its numeric source checks integer-to-floating range and
floating-to-integer truncation separately:
https://raw.githubusercontent.com/apache/arrow/apache-arrow-24.0.0/cpp/src/arrow/compute/kernels/scalar_cast_numeric.cc

PyArrow exposes separate overflow/truncation/UTF-8 options:
https://arrow.apache.org/docs/python/generated/pyarrow.compute.CastOptions.html
This diagnosis does not infer that every PyArrow cast is mathematically lossless:
Float64 1.0000000001 → Float32 is accepted as 1.0 by PyArrow's safe cast.

## 3. Neither engine has a single obvious logical-selection rule

The source comparison and probes show why I cannot replace the earlier claim
with another untested promise that a generic selection pass fixes everything.

| Case | PyArrow 24 | Current strict Rust Arrow |
|---|---|---|
| Dictionary unused fraction → plain integer | Accepts exact selected row | Refuses unused fraction |
| Same dictionary → integer dictionary | Refuses unused fraction | Refuses unused fraction |
| Dictionary with all-null keys and fractional dictionary value → integer | Accepts null | Refuses dictionary value |
| List suffix slice, hidden fractional prefix | Accepts visible [[2]] | Refuses hidden prefix |
| List prefix slice, hidden fractional suffix | Refuses hidden suffix | Refuses hidden suffix |
| List middle slice, hidden fractional prefix/suffix | Refuses hidden suffix | Refuses hidden backing values |
| Fraction under a null Struct parent | Refuses hidden child fraction | Refuses hidden child fraction |
| Fraction under a null List parent | Refuses hidden child fraction | Refuses hidden child fraction |
| Map suffix slice, hidden fractional prefix | Accepts selected entry | Refuses hidden entry |
| Dictionary<Struct<Float64>> → Struct<Int64> | Unsupported in reference | Strict Rust visits all dictionary children and refuses |

C++ List casting explicitly adjusts the selected child range for nonzero array
offsets; its treatment is not identical for every physical slice layout.
Dictionary-to-dictionary uses a different path from dictionary-to-plain. These
are observed reference semantics, not a claim that those quirks are desirable
or a proposal that Wyrd should invent a stronger universal invariant.

Sources:
https://raw.githubusercontent.com/apache/arrow/apache-arrow-24.0.0/cpp/src/arrow/compute/kernels/scalar_cast_nested.cc
https://raw.githubusercontent.com/apache/arrow/apache-arrow-24.0.0/cpp/src/arrow/compute/kernels/scalar_cast_dictionary.cc

Rust List/Map/Struct helpers convert child arrays using their own physical
ranges/null handling. A parent null does not automatically suppress a child
cast. Masking an unused outer dictionary slot therefore is not proof that an
arbitrary nested value under it will no longer be evaluated.

Python IPC export can normalize a slice and hide a raw-kernel difference. The
public Python sliced-list case already succeeds for that reason. Testing only
after that boundary cannot establish the semantics of the fork's native cast
operation. Conversely, raw-kernel divergence does not alone prove the shipped
Python path fails. Both boundaries must be represented in validation.

## 4. A global policy context can affect unrelated intermediate conversions

Current strict Float64→Timestamp reaches an internal Int64 cast and refuses a
fraction, even though the requested destination is temporal. The legacy Rust
entry accepts/truncates that input; prior PyArrow reports it unsupported.

This is not a newly demonstrated previously-supported Python regression. It
shows that propagating one boolean everywhere determines behavior through
implementation intermediates unless the operation's policy scope is explicitly
defined. A leaf's physical conversion is not automatically the caller's logical
conversion. Correctness cannot be inferred solely from complete forwarding.

## 5. Why another dictionary guard is not a complete remedy

DictionaryArray::occupancy is useful existing machinery, but adding a bitmap
is not a definition of the entire conversion contract. It cannot resolve
numeric precision, decimal rescaling, temporal policy, nested child evaluation,
parent validity and requested-versus-intermediate target semantics.

Likewise, a generic take-all-rows or compaction prepass is not an established
solution. Rust take_dict changes keys while retaining the original dictionary
values, and Struct/list selection follows its own child/validity rules. A forced
whole-table copy would add allocation while still requiring proof of nested
semantics. I will not present either shortcut as a root-cause fix.

## Supported causal chain and stopping point

1. A schema conversion changes or refuses values differently from the previous
   client behavior because the replacement compute operation has different
   safety and evaluation semantics.
2. That happened because sharing Arrow's data format/types was treated as enough
   evidence that Rust Arrow cast was an equivalent replacement for PyArrow cast.
3. Successive remediations corrected individual reported predicates or data
   shapes rather than validating the complete operation before swapping it in.
4. Moving the fraction predicate into the primitive kernel removed duplicate
   Wyrd traversal, but preserved a different physical evaluation order and only
   a subset of the former safety policy.
5. The acceptance work kept narrowing to the last counterexample, with untested
   premises about reference behavior. The positive test results established
   those examples; they did not establish semantic equivalence of the operation.

Stopping point: the missing boundary is the complete source-array + target-type
+ conversion-policy operation, including evaluation and validity. This is the
earliest supported correction boundary. It is not another dictionary branch.

## What a root-cause solution must do

First settle the operation's actual contract, rather than using the ambiguous
word safe. Preserve the prior supported PyArrow operation, or explicitly choose
a different Rust-native contract. Those are materially different decisions.
The former can be tested against the pinned engine; a stronger representation-
invariant logical-values rule would require its own approved semantics because
the reference does not satisfy it uniformly.

The maintainer selected the Rust-only semantic port after considering engine
reuse. The approved direction is now the entire pinned C++ cast operation in
existing Rust Arrow owners, with translated reference tests and identical-input
execution against C++. It supersedes the earlier C++ bridge recommendation and
the fractional-only/dictionary-only corrections. See the finalized design and
R6 task for the actionable scope. No production C++ bridge is authorized.

## Validation that would distinguish a root fix from another symptom fix

Reuse existing test owners and user journeys, but cover the complete approved
conversion contract, not only fraction examples:

- Record each supported source/target conversion class and the selected policy.
  Compare result values, target type, nulls and refusal against the pinned engine
  when reference compatibility is the contract. Do not promise universal
  mathematical losslessness or raw-layout invariance accidentally.
- Represent direct arrays and the real IPC/SDK boundary separately. Include
  alternate dictionary layouts, unused values, null keys, list prefix/middle/
  suffix slices, null parents, reordered fields, maps and nested combinations
  for the approved supported types. Unsupported reference pairs must remain
  labeled unsupported rather than used as proof of compatibility.
- Cover integer/float precision, decimal scale and temporal conversions where
  included by the approved contract, as well as fractions, range and negative
  zero. Existing engine defaults and unrelated consumers must remain intact.
- Require actual public SDK→server→readback for preserved successful values and
  refusal/accepted-prefix completion behavior. Pure numeric kernels cannot
  establish that the complete chosen operation is what the SDK executes.
- Sweep for Wyrd-side conversion traversal, fallback guards and full-array
  round-trip validation. Verify ownership/lifetimes and source compatibility.
  Source-based copy/allocation analysis precedes any performance claim; no new
  benchmark or parallel test framework is authorized by this diagnosis.

## Executed diagnostics and reproducibility

Temporary diagnostics, not production/test-suite additions:

- /tmp/wyrd-cast-root-cause-reference.py; output
  /tmp/wyrd-cast-root-cause-python-output.txt.
- /tmp/wyrd-cast-root-cause-probe (Rust source and manifest); output
  /tmp/wyrd-cast-root-cause-rust-output.txt. The final run used the fork's lock
  as the resolution seed, actual fork paths and Rust 1.98.1, offline.
- /tmp/wyrd-cast-root-cause-public.py; output
  /tmp/wyrd-cast-root-cause-public-output.txt. Public readback of the three
  additional conversion classes used the existing repository test lifecycle.

Commands:

    mise exec -- uv run --project sdks/wyrd-sdk-python python /tmp/wyrd-cast-root-cause-reference.py
    mise exec -- cargo +1.98.1 run --offline --manifest-path /tmp/wyrd-cast-root-cause-probe/Cargo.toml --target-dir /home/thorrester/Documents/GitHub/arrow-rs-cast-policy/target
    mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:all:inner && cd sdks/wyrd-sdk-python && uv run python /tmp/wyrd-cast-root-cause-public.py'

This diagnosis does not amend prior immutable source reviews or claim they
covered a broader contract than they reviewed. No production/fork source was
changed or pushed, no alternative conversion engine was prototyped, and no
benchmark or non-Linux test was run. Existing reproduction evidence supports
the causes above; a new corrective implementation remains unverified.
