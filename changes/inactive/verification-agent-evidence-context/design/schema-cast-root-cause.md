# Complete Arrow C++ cast semantics in the Arrow Rust owner

Status: finalized by the maintainer's 2026-11-24 agreement and instruction to
revise the remediation plan. Spec revision 12 REQ-006 records the approved
behavior. This direction supersedes the earlier fractional-only extension and
standalone dictionary correction. Historical reviews remain evidence of their
own candidates, not approval of the replacement implementation.

## Problem and selected correction

Python originally used PyArrow's complete safe cast. Moving conversion to Rust
changed the operation's semantics. Wyrd post-cast walkers missed nested and
encoded values; a fractional-only Arrow policy removed that duplicate owner but
still did not restore the complete operation. The evidence and source comparison
are retained in [the deep analysis](schema-cast-semantics-analysis.md).

Port the entire Apache Arrow C++ 24.0.0 cast operation's semantics into our managed
Arrow Rust fork. Extend its existing dispatcher, conversion context and kernels;
reuse Rust implementations wherever they already match the reference. The port
covers all registered cast families and option combinations, including supported
and unsupported conversions, value evaluation/selection, validity, nesting,
precision, overflow, parsing and temporal behavior. It is not a port of the
entire C++ compute engine and introduces no production C++ dependency.

Use an opt-in source-compatible entry into the same Rust dispatcher. Preserve
existing CastOptions layout, legacy public APIs and their defaults, including
DataFusion callers. Represent C++ conversion policies explicitly; Rust's existing
safe flag means error-versus-null and must not be relabeled as C++ safety. The
reference mode follows C++ errors and options. Recursive dispatch must preserve
that complete context, including internal conversion steps. Do not retain a
separate fractional-only engine, Wyrd guard or SDK conversion implementation.
Private API names and code structure remain implementation-owned.

## Delivered flow and scope

Framework adaptation → Arrow IPC/arrays → shared ExperimentRun operation →
explicit-schema cast at wyrd-client::experiments::table::cast_batch → existing
Bifrost/queue writer → Run-correlated rows and completion fences.

The Arrow port is a general cast capability. Within Wyrd only log_table's
explicit-schema Arrow conversion opts in. Already matching schemas retain buffer
sharing; typed Arrow without a requested conversion and existing TableData
construction keep their owners. No new per-language schema interface is implied.
SDKs expose their existing surfaces over the shared operation. Other Bifrost
writes and DataFusion keep legacy cast behavior. No queue, allocator, budget,
frame-size, schema registration or Run lifecycle redesign is included.

Arrow work stays on bohmian/wyrd-production with ordinary non-force push already
authorized. Preserve its published ancestry and prior stream/compression work.
Wyrd integration stays on its current change branch, repinning the coherent
Arrow/Parquet/Variant family and regenerating workspace-hack at its owner.

## Proof and costs

Pin the C++ tag to its resolved commit and enumerate the entire registered cast
operation and its test sources before implementation. Translate existing C++
cast cases into the existing Rust cast test owner, retaining their inputs,
options and expected results/refusals. Reuse matching existing Rust assertions
rather than cloning tests. Run identical cases against pinned C++ and the Rust
reference entry, comparing success/refusal, types, values and nulls. Reference
container evaluation quirks are part of compatibility, not an invitation to add
a supposedly stronger logical-values rule. Preserve physical slices and
encodings in reference comparisons; IPC normalization can hide differences.

The existing C++ test corpus plus execution against its engine is the completion
baseline, not a few selected regression examples. Account for every cast case;
missing Rust types or execution support are material gaps to resolve, not silent
exclusions. Reuse PyArrow 24.0.0 as the C++ execution surface where it faithfully
represents a case; otherwise use the existing C++ test owner directly. Keep any
required adapter in test support, not the shipped SDK. Full legacy Rust cast
regression and existing three-SDK publication journeys prove integration.

Approved exception (spec revision 13): Arrow C++ `allow_invalid_utf8` lets a
binary-to-string cast succeed with bytes that fail `ValidateFull`. Rust string
arrays must hold valid UTF-8, and producing one with invalid bytes from a safe
API is unsound, so the Rust entry refuses those values as `Invalid` whatever
the flag. The corpus keeps the C++ cases, marks them as approved exceptions,
counts reference success against Rust `Invalid` apart from agreement, and
fails on any other difference.

This is ongoing semantic-port maintenance, including comparison when the pinned
reference changes. It avoids a runtime C++ packaging dependency but is more work
than adding a safety flag. No whole-table preflight or cast-back validation pass;
reuse existing kernels and allocation/validity owners. Source-based hot-path
analysis must identify necessary copies, including those required by reference
evaluation order. No benchmark or throughput claim is added by this task.

The actionable task is
[TASK-004-R6](../review/task-004-r5-0b29b08c8-20261124/TASK-004-R6-port-complete-cpp-cast.md).
