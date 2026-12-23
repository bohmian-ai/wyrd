# TASK-003 cross-tier review

Subject: base d2b87ea153f82be189d8532e2d4bd497cbc58010; candidate f5aef60f6f2b62f9100d371046f2615957550040. Spec revision 4. Reviewed the cumulative two-commit diff. Only this report was written.

Authority: AGENTS.md; sdks/wyrd-sdk-python/AGENTS.md; sdks/wyrd-sdk-ts/AGENTS.md; spec REQ-007–011 and REQ-030; implementation-plan.md maintainer rulings; saved-analytics sections in wyrd-design.md and wyrd-security-posture.md. The revised task-review skill, TESTING.md, implementation-execution.md and spec-driven-development.md were read from the maintainer-designated wyrd-ui-refresh worktree. No execution-order finding is proposed.

## Boundary coverage

The public operation owner is shared/wyrd-client/src/analytics.rs. Its transport operations project the server's typed analytics contract. Rust reexports this handle; Python delegates through LazyConnection and trace::block_on; TypeScript delegates through NativeAnalytics and lifecycleValue; CLI dispatches typed request bodies through the shared handle; MCP calls the same server Analytics owner as HTTP. No duplicate durable workflow was found in those projections.

HTTP routes and runtime OpenAPI include the analytics capability; MCP advertises fifteen operations and dispatches them to the same owner. The unsaved dashboard execution is present on HTTP, Rust, Python, TypeScript, MCP and CLI. Its native/generated TS declarations agree in naming, and the Rust/Python/TS/MCP/CLI journeys all actually call it. Rust/Python/MCP assertions compare rows with saved execution; CLI compares with the equivalent chart execution; TypeScript asserts the populated result and exact executed query. The latter does not assert rows itself, but this is not proposed as a separate defect: it still exercises the native path and the shared server behavior is covered elsewhere.

The journeys use real WyrdTestServer/Postgres boundaries and assert stale-revision and authorization failures, in addition to positive save/read/execute behavior. The server contract module is IO-free; its client types are reexported by the shared client. Generated TS wire-type roots, input-mode roots, error codes and UI problem examples have generator-side changes. Authored Python stubs and native registration/public imports exist. Architecture and machine-readable MCP/error documentation were updated. The remaining defects below are in Python contract completeness and the explicit rustdoc gate.

## Proposed findings

### REPO-1 — MISSING: Python cannot list assets in an exact Service-version context

Authority: REQ-010 requires reading a family placement in an exact-version view without widening version-only grants; REQ-030 preserves shipped SDK ownership and consumers. wyrd-design.md Saved analytics explicitly names listing with service_uid for this exact use. Other shipped clients project ListAnalyticsAssetsQuery.

Location: sdks/wyrd-sdk-python/src/analytics.rs:73–82; python/wyrd/analytics/__init__.pyi:95. Server dependency: crates/wyrd/wyrd-server/src/components/analytics/service.rs:513–552, particularly access(..., viewed.as_ref()).

Starting conditions and trigger: an engineer has Card read only on one Service release and no separate analytics grant. A family-associated chart/dashboard exists. The engineer lists that Service's saved assets through Python.

Expected: the Python client can send the exact service_uid, allowing the server to apply that release's read authority and return its family placements. Actual: list accepts only include_archived and hardcodes service_uid, service_family and kind to None. Passing service_uid is rejected by the Python signature; calling the available list cannot establish viewed context and the server filters out the family asset for this reader. The same supported operation succeeds through the other projections without granting family-wide access.

Consequence: the first-class Python client cannot discover the Service placements it is authorized to read. This is not a request for a new server API or broader permissions.

Smallest correction: expose the existing ListAnalyticsAssetsQuery filters at the Python boundary and authored stub, preserving include_archived behavior; delegate them to the shared handle. Add a focused Python journey with a release-only reader that lists using service_uid and sees the family placement, while another release remains unauthorized. Exercise kind/family forwarding through the same narrow projection checks.

### REPO-2 — VIOLATION: Python authored types discard the closed analytics contract

Authority: REQ-030 requires typed schemas on shipped surfaces; sdks/wyrd-sdk-python/AGENTS.md Stubs requires precise types and reserves Any for genuinely open input; agent_docs/maintainer-style.md requires types to carry the contract, with Any only at an open boundary.

Location: sdks/wyrd-sdk-python/python/wyrd/analytics/__init__.pyi:11 (AnalyticsDefinition = dict[str, Any]), :21–75 (total=False request/response dictionaries), :186 and :254–296 (copy, executions and other closed request/result bodies exposed as dict[str, Any]).

Starting conditions and trigger: a typed Python consumer authors a chart or unsaved dashboard request or consumes a panel outcome. Expected: authored stubs expose the existing discriminated definitions, required fields, typed parameter declarations, pinned references, selections and outcome branches. Actual: closed nested definitions and executions are arbitrary dictionaries; required title/definition/base_revision fields are optional in the partial TypedDicts. For example create({}) and execute_dashboard_definition({"definition": {"panels": "invalid"}}) fit the declared types, while result branches are Any. This is source-established projection loss, not a claim that server validation is missing.

Consequence: the new Python surface cannot provide the typed first-class contract its repository rules require; authoring errors and response-shape errors pass typechecking. The native boundary's use of PyAny is appropriate for extraction and is not itself the finding.

Smallest correction: author precise TypedDict/tagged-union projections for the closed existing analytics wire shapes and use Required/NotRequired accurately. Preserve JSON-open result cells and arbitrary safe values where the wire really is open. No runtime model framework or new dependency is needed. Verify authored stubs with py:lints/py:typecheck and a narrow compile-time fixture showing valid requests/results and rejected malformed closed shapes.

### REPO-3 — VIOLATION: changed Rust items do not satisfy the mandatory rustdoc gate

Authority: AGENTS.md Code explicitly requires rustdoc on every new/changed Rust item and # Errors for fallible items; missing rustdoc blocks merge. The implementation-plan pre-review rules repeat this gate.

Location/evidence: crates/wyrd/wyrd-server/src/components/analytics/service.rs:1686 kind_of has no rustdoc; its intended one-line description was left above unrelated run_bounded at :1666. New helpers at :93 stored, :98 wire, :103 on_asset, :192 access, :263 require, :290 summary, :315 asset, :332 revision_of, :345 require_family_write, :368 check_references, :621 insert, :661 check_declaration, :697 service, :993 grants, :1130 bind, :1221 range, :1234 population, :1266 chart_query and :1288 prepare return Result without # Errors. Additional new fallible helpers: wyrd-spec/src/analytics.rs:623 column and wyrd-sql/src/queries/analytics.rs:221 insert_revision. New test helpers lack rustdoc at wyrd-spec/src/analytics.rs:1480 query and :1487 variable, and server analytics/service.rs:1744 chart; variable also panics on its input through expect without # Panics.

Trigger and consequence: the candidate is submitted for merge with the stated mandatory documentation gate unmet. This is a bounded required documentation correction, not a subjective readability refactor; a clean Clippy result does not check this textual requirement.

Smallest correction: document the new items' actual roles and error/panic conditions in their owning modules, move the kind_of description back to its owner, and audit the task's changed Rust items for the same explicit gate. No behavioral source change is required. Focused source review establishes closure; rustfmt and applicable existing documentation/build checks confirm the comments remain valid.

## Verification and limits

Source inspection and git diff --check passed. The supplied candidate lint log ends with Finished and exit 0; it is accepted as scoped Clippy evidence. No Cargo build/test was launched from this specialist scope, avoiding contention with the shared cache. A small read-only audit ran through mise/python3 to locate new undocumented functions and fallible helper docs, followed by direct inspection of representative and missing-item locations. CodeGraph was consulted first; targeted calls sometimes resolved similarly named symbols in other files, so uncovered exact files were read directly. No tests were added or changed, and no setup failure is classified as a product defect. Task execution records supply the journey commands; the primary review assesses their candidate-bound execution sufficiency.
