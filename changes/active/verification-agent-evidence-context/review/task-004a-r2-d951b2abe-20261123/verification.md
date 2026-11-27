# R2 focused execution

Reviewer: fresh `task004ar2_validation`. Candidate
`d951b2abe590bd1cb81a956d6ac4d2b21c669fe3`; prior candidate
`19995d10769fa08b1fda4aa027dfb5156f5877e0`.

The implementation/test tree equals the committed candidate. Existing dirty
authority/planning documents are excluded from implementation conclusions.

## Native limitation read and warning-clean teardown

Executed from the repository root:

```bash
mise exec -C sdks/wyrd-sdk-python -- uv run python -X dev -W error::ResourceWarning -m pytest -q -W error::pytest.PytestUnraisableExceptionWarning tests/unit/test_experiment_reads.py::test_a_run_read_returns_native_hardware_limitations
```

Exit 0: **1 passed in 0.56s**. Assertions still traverse public `get_run`, the
native/shared client decoder and nested native records; warnings/unraisables
are errors. This corroborates the recorded candidate-bound R2 GREEN.

A separate temporary interpreter check imported that exact test module and
drove `run_server.__wrapped__()` directly. A local subclass retained the actual
server only for observation. For normal generator exhaustion and injected
`AssertionError`, it checked that the initially open socket ended with
`fileno() == -1`, joined the serving thread with a one-second timeout and
asserted it stopped, and confirmed the original injected exception propagated.
Both cases passed. No source or additional test framework was added.

The extension resolves to
`sdks/wyrd-sdk-python/python/wyrd/_wyrd.abi3.so`; SHA256 is
`90d35cfa6422a73744a2584f009bde781f60fab8cd85305edd3eca0c4010e9b5`,
identical to prior R1 validation. The binary has no embedded commit identity;
fresh execution corroborates the recorded rebuild and earlier native proof,
rather than independently attesting every compiled dependency's provenance.
R2 changes no compiled source, and no rebuild was performed.

## Git and carried results

`git diff --check cebcf8689 d951b2abe` passed. The cumulative range has 13
commits and 50 changed files; the supplied 15-commit count is inaccurate.
`git diff --quiet d951b2abe -- sdks crates docs examples Cargo.toml Cargo.lock scripts`
passed. No implementation was changed by this reviewer.

The original and correction task records bind seven Python and seven TypeScript
real-server/Postgres journeys, Rust/shared-owner results, language checks,
codegen and packaging results to their implementation revisions. Those are
carried execution evidence, not fresh execution by this reviewer. The prior
review reports identify the original raw feature logs separately from the
later committed correction execution record.

Fresh reads of the exact task-cited scratch directory corroborated
`s2-green.log` (2/2), `s5-green.log` (1/1), `exp-regression2.log` (19/19),
`py-ex.log` (7) and `ts-ex.log` (7). These are original feature executions,
not fresh runs or revised-language API execution logs.

No broad suites, Cargo builds, native rebuilds, benchmarks, provider calls or
additional platform checks ran. Only Linux x86_64 runtime evidence is available;
the populated hardware-limitation case uses the bounded HTTP/native fixture.
