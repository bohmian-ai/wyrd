# Independent execution evidence

Reviewed Wyrd `ff137838838bdc2a80622c41654a5f32ae859d48`, production Arrow pin
`2cbf7f09cd9702dc5261420d5aa67e202d4031f5`, and comparator candidate
`ba5f9c27d4dccaf7e8fbcf88f023d06077ce3d9a`. The latter differs from the production
pin only in `arrow-pyarrow-testing/tests/cast_reference.rs` and its Python corpus.
Approved working specification revision 15 has Git blob
`fb62d3ee64fe40572bd29cb33fcd73fc5cd09389`.

R9's reviewed task/evidence blob is `a8b0834ec989410f406e68a1a841ace38e660a7e`;
R10's is `1e270fb63855c714eaf56adc440ca4c19473deaa`. The pinned local C++ checkout
is `31b4b6c0a0a7e7c117312d285541a21446675ec6`. Source HEADs and authority hash were
rechecked unchanged after the executions; the Arrow checkout is clean and the
five changed Wyrd production/dependency/test files match the candidate commit.
Unrelated dirty files, including the uncommitted approved packet, were preserved.

## Executed during review

- `CAST_REFERENCE_REPORT=/tmp/wyrd-r10-review-reference.txt mise exec -- /home/thorrester/.cache/arrow-cast-reference/run.sh -- --nocapture`: PASS, 55,007 executions, 137 approved exceptions, zero unapproved mismatches. Test passed in 2.26 seconds. Log: `/tmp/wyrd-r10-review-reference.log`.
- `mise exec -- bash -c 'cd /home/thorrester/Documents/GitHub/arrow-rs-cast-policy && cargo +1.98.1 test -p arrow-cast --all-features'`: PASS, 429 unit tests and 15 documentation tests. Log: `/tmp/wyrd-r10-review-arrow-tests.log`.
- `mise exec -- cargo nextest run --locked -p wyrd-client --lib -E 'test(=experiments::table::tests::a_cast_follows_the_arrow_cpp_safe_cast)'`: PASS, one test. Log: `/tmp/wyrd-r10-review-shared.log`.
- `git diff --check`: PASS for the working packet.
- Python focused publication journey: PASS, one test in 14.07 seconds. Log: `/tmp/wyrd-r10-review-python.log`.
- Rust focused publication journey: PASS, one test in 7.190 seconds. Log: `/tmp/wyrd-r10-review-rust.log`.
- TypeScript focused publication journey: PASS, one selected test, 7.926 seconds. Log: `/tmp/wyrd-r10-review-ts.log`.
- `mise run check:deps`: PASS. Log: `/tmp/wyrd-r10-review-deps.log`.
- `mise run check:workspace-hack`: PASS, no operations to perform. Log: `/tmp/wyrd-r10-review-hakari.log`.
- Both exact fork selectors below: PASS, one selected test each. Logs: `/tmp/wyrd-r10-review-decimal-selector.log` and `/tmp/wyrd-r10-review-zone-selector.log`.

```sh
mise exec -- cargo +1.98.1 nextest run --manifest-path /home/thorrester/Documents/GitHub/arrow-rs-cast-policy/Cargo.toml --locked -p arrow-cast --all-features --lib -E 'test(=cast::tests::test_conversion_cast_decimal_extreme_scales)'
mise exec -- cargo +1.98.1 nextest run --manifest-path /home/thorrester/Documents/GitHub/arrow-rs-cast-policy/Cargo.toml --locked -p arrow-cast --all-features --lib -E 'test(=cast::tests::test_conversion_cast_empty_zone_is_no_zone)'
```

Each journey uses `mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc`
with `mise run db:migrate:all:inner` followed by its focused runner:

```sh
cd sdks/wyrd-sdk-python && uv run python -m pytest -q -m integration tests/integration/test_experiment_tracking.py::test_a_trial_publishes_outputs_and_links_cards
cargo nextest run --locked -p wyrd-ai --test integration -P journey --run-ignored=all -E 'test(=experiment_tracking::a_trial_publishes_outputs_and_links_cards)'
cd sdks/wyrd-sdk-ts/wyrd && pnpm exec vitest run tests/integration/experiment-tracking.test.ts -t "^a trial publishes outputs and links Cards$"
```

The review reran journeys using the existing Python and Node native builds;
it did not rebuild them. R10's implementation records the rebuilds before its
journey executions.

The first fork-suite invocation ran `mise` directly from the fork and failed
before Cargo with an invalid AppImage shim. Running through Wyrd's `mise`
environment and changing directory inside it resolved this setup failure.
It is not evidence of a production defect or a historical TDD RED.

## Focused refusal-order diagnostic

After the recursive specialist proposed a concrete combined-failure case, the
orchestrator executed its exact diagnostic command through
`mise exec -- bash /tmp/wyrd-r10-review-capacity-probe.sh`. The command is recorded
in `task-review-recursive.md` and changes no repository source. It uses a sparse
read-only buffer with width `1<<20`, length 2049 and first byte `0xff`.

Result: **one mismatch in two executions**. FixedSizeBinary→BinaryView agrees;
FixedSizeBinary→Utf8View returns Rust CapacityError versus C++ Invalid. No approved
exception applies. Logs: `/tmp/wyrd-r10-review-capacity-probe.log` and
`/tmp/wyrd-r10-recursive-capacity.txt`. Cargo's exit 101 is the expected
differential assertion, not a setup failure. The outer Python wrapper exits 1.

Extracting the report's diagnostic initially used bare `python`, which is not
installed. Repeating that extraction with `mise exec -- python3` succeeded.
This setup correction did not change the probe or any production source.

## Scope and limits

Linux x86_64 only. No benchmark or broad integrated gate was requested or run.
Historical TDD claims require the original RED logs; these passing reruns do not
establish test-first history. Review reports assess the actual assertions and
approved exception handling separately from the passing execution totals.

## Validator read-only execution

The independent validator launched no Cargo process. `mise exec -- python3`
read the raw review and original `r10/red-*.log` files, checked the approved
spec blob (`fb62d3ee64fe40572bd29cb33fcd73fc5cd09389`), and verified Arrow
HEAD `ba5f9c27d4dccaf7e8fbcf88f023d06077ce3d9a` with a clean tree. Raw results
matched the totals above. The initial `mise exec -- python` failed because
that executable is unavailable; the python3 rerun succeeded. This was a probe
setup failure, not a behavioral RED.

A separate reference-only probe ran through
`mise exec -- env PYTHONDONTWRITEBYTECODE=1 /home/thorrester/.cache/arrow-cast-reference/.venv/bin/python`
and observed PyArrow 24.0.0:

- `['0.' + '0'*130, None]` to Decimal128(10,2): `[0.00, None]`.
- `1e-300`, `1e-2147483648`, `1.5e-2147483647` to that type: ArrowInvalid.
- FixedSizeList `['1','x']` of width 1, sliced to its first row, to
  FixedSizeList<Int32,1>, List<Int32> and LargeList<Int32>: ArrowInvalid.
- Timestamp(s,+05:30) at 2^50, 2^62 and -2^62 to Utf8: successful wrapped
  strings, respectively `9438-07-28 309237645312:27:04+0530`,
  `26826-01-29 1281068485312525:15:04+0530`, and
  `-22887-12-03 -1281068485312490:15:04+0530` (nulls retained).

These corroborate the approved exception/reference classifications; they do
not independently execute Rust. Current Rust proof remains the orchestrator's
candidate-bound comparator and selectors. The validator also read both exact
selector logs (`/tmp/wyrd-r10-review-decimal-selector.log` and
`/tmp/wyrd-r10-review-zone-selector.log`): each selects and passes one test.

Validator follow-up reference-only command (executed, no Cargo):

```sh
mise exec -- env PYTHONDONTWRITEBYTECODE=1 /home/thorrester/.cache/arrow-cast-reference/.venv/bin/python - <<'PY'
import tempfile
import pyarrow as pa
import pyarrow.compute as pc
with tempfile.NamedTemporaryFile() as f:
    w, n = 1 << 20, 2049
    f.write(b'\xff'); f.truncate(w*n); f.flush()
    with pa.memory_map(f.name, 'r') as m:
        a = pa.Array.from_buffers(pa.binary(w), n, [None, m.read_buffer(w*n)])
        a.validate(full=True)
        for target in [pa.binary_view(), pa.string_view()]:
            try:
                print(target, pc.cast(a, target).type)
            except pa.ArrowException as e:
                print(target, type(e).__name__, str(e))
r = pa.RunEndEncodedArray.from_arrays(pa.array([1,2], pa.int16()), pa.array([1,None], pa.int32()))
s = pa.StructArray.from_arrays([r], names=['a'])
t = pa.struct([pa.field('a', r.type, nullable=False)])
print('REE ref', pc.cast(s, t).to_pylist())
PY
```

Observed: BinaryView ArrowCapacityError, Utf8View ArrowInvalid (`Invalid UTF8
payload`); full binary input validation succeeds. REE result is
`[{'a': 1}, {'a': None}]`. The validator separately read the main-owned
candidate differential `/tmp/wyrd-r10-recursive-capacity.txt` and
`/tmp/wyrd-r10-review-capacity-probe.log`: two executions, BinaryView control
agreement, Utf8View Rust ArrowCapacityError versus C++ Invalid. This supports
FIND-TASK-004-29. The exact executed differential command is preserved at
`/tmp/wyrd-r10-review-capacity-probe.sh`; main launched it serially. The new
diagnostic failure does not erase the earlier 55,007-case green corpus result;
it demonstrates the fixture's missing mixed-invalid case.
