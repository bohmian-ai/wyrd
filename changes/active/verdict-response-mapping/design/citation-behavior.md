# Citation behavior and the live verification failure

Status: finalized. The maintainer approved this complete proposal on 2026-11-19
with “aligned and approved” and requested planning. Specification revision 6
records the agreement; implementation has not started for the citation work.

## The user problem and why it matters

The caller submits `answer="ready"` and asks whether the answer is exactly
`ready`. A reported live judge response attaches a reference to line 2; another
attaches JSON pointer `/`. Neither resolves in that input. Wyrd rejects the
supplied reference and records an inconclusive requirement instead of accepting
the judgment. These provider responses were reported by the implementor; this
design investigation has not rerun them or inspected their original capture.

The caller wanted a judgment, not a document-navigation exercise. A reference
to an exact location can help a reviewer find supporting material in a long
document, but it adds nothing necessary to judging this one-word answer.

For Wyrd, two different promises matter: retaining the exact input associated
with an execution, and ensuring a model's additional reference actually resolves
within it. Neither proves that the referenced content supports the judgment.
An empty citation list does not mean the execution had no input evidence.

## A confirmed contradiction changes the diagnosis

The architecture explicitly preserves valid citation-free passes. The engine
test `hosted_check_verdicts_are_kept_as_authored` exercises an uncited pass and
also a Verifier whose cited and uncited passes aggregate to passed.

However, `Verdict.citations` still has this Rust field documentation:

> Original-evidence locations supporting it; a pass without a valid citation
> becomes inconclusive.

This is stale in both inspected checkouts on 2026-11-19:

- `wyrd`, branch `task/wyrd-ui-main-integration/TASK-005`, HEAD `79a4ef661`;
- `wyrd-worktrees/verdict-response-mapping`, branch
  `change/verdict-response-mapping`, HEAD `ba5614ca6`.

`PLAIN_VERDICT` derives the schema from `Verdict`. Its `portable` projection
does not remove this field description. The generated response schema therefore
carries a statement contradicting the accepted runtime behavior. This is a
source-backed schema-contract defect. That it caused the particular live models
to invent citations is a hypothesis, not a demonstrated causal finding.

The earlier conclusion that Wyrd simply failed to explain all possible locations
was premature. First remove the false instruction that implies a citation is
necessary. Correcting the generated contract is different from adding a custom
instruction to each caller's prompt.

Owners: [Verdict, PLAIN_VERDICT and portable](../../../../crates/wyrd-spec/src/verification/execution.rs),
[schema_for](../../../../crates/wyrd-spec/src/schema.rs),
[architecture citation policy](../../../../architecture/wyrd-design.md#verifier),
[engine tests](../../../../crates/vala/vala-verify/src/blocks/engine/tests.rs).

## What happens today

1. The engine accepts the execution's original inputs and tracks which source
   slots each binding and workspace can reach. A selected field or derived
   output keeps its original source identity; scratch is not original evidence.
2. The Agent executor binds the authored prompt. Strings render raw; other JSON
   renders compactly. It narrows citation **slot names** in the invocation's
   Verdict schema, without changing the Card or concurrent calls.
3. The provider receives the rendered request and response schema. A citation
   has a required `slot` and required `locator`; the five locator alternatives
   are page, slide, lines, JSON pointer and region. `citations: []` is valid.
4. The Agent loop checks the proposed answer against the actual outgoing
   schema. Schema violations use its existing bounded correction conversation.
   A schema-valid but nonexistent evidence location is not caught there.
5. After the Agent run, the engine checks source reachability, the retained PR
   source when applicable, and locations through the host evidence reader.
   Invalid supplied citations follow the check-error path to inconclusive.
6. Empty citations bypass location reads. A valid uncited pass remains passed.
   Jev and Gemini Decisions transforms can already return such verdicts.

There is no implicit need to invent a citation to justify an ordinary pass.
The current public shape does force precision **if a citation is supplied**.
That is a separate product choice from whether citations are mandatory.

Owners: [Agent binding and execution](../../../../crates/vala/vala-verify/src/blocks/agent.rs),
[engine citation validation](../../../../crates/vala/vala-verify/src/blocks/engine.rs),
[host evidence reader](../../../../crates/wyrd/wyrd-server/src/verification/hosted/evidence.rs),
[structured-output correction](../../../../crates/skald/skald-agent/src/structured.rs).

## How existing location checks generalize

Locations describe the retained source, not the assembled prompt. They are
computed mechanically by the existing reader and extractor; no model decides
the input's page or line count. The following is current behavior, not a promise
to add missing support.

| Input or source | Existing location computation and limitations |
|---|---|
| Inline JSON, including strings, numbers, booleans and null | Walk JSON leaves, including empty values, to obtain escaped JSON pointers. A container or root can also resolve through its descendant leaves. Also split pretty-printed JSON into physical lines. `"ready"` therefore has line 1 and root pointer `""`. |
| Text, Markdown, HTML and CSV files | Split actual UTF-8 file content into one-based physical lines. Valid ranges have `1 <= start <= end` and an existing end line. Empty text has no physical lines under Rust's `str::lines`. |
| JSON files | JSON pointers from parsed JSON plus raw UTF-8 file lines. File line numbers refer to uploaded formatting, unlike pretty-printed inline JSON. |
| PDF | Extract page units; require a cited page to occur in them. Regions currently check page membership, not rectangle containment. If raw bytes happen to be UTF-8, the reader also appends physical byte-text lines. |
| PPTX | Extract slide units; require a cited slide to occur. This does not imply that a PDF-style region is a valid PPTX locator. |
| DOCX and XLSX | Extract canonical JSON and locate its content through JSON pointers. Their extraction discriminator/style fields are excluded by existing loader rules. These are not arbitrary paths into the Office ZIP container. |
| PNG, JPEG, GIF and WebP | Recognize native image evidence as page 1. A page-1 citation or page-1 region currently resolves; coordinates, dimensions, animation frames and visual support are not verified by this check. |
| Legacy DOC, XLS and PPT | Accepted media formats, but there is no structured text extractor here. Raw UTF-8 fallback can supply lines; otherwise there are no precise locations. Accepting a format does not mean every locator is supported. |
| ZIP and tar.gz | Workspace mounting can unpack uploaded archives, with member files retaining source-slot lineage. The citation contract has no archive-member-path locator, and the original archive location reader does not index members. A line in an unpacked member is not established as a location in the original archive merely by carrying its slot name. |
| Artifact file or fixed attachment | Uses its exact resolved file and existing format reader, under an original or attachment source slot. Unknown-format UTF-8 Artifact bytes can have line locations. A mounted directory expands into files; it is not itself a page or line source. |
| Retained pull-request extraction | Engine validation resolves JSON pointers against this execution's retained extraction, not a later repository revision. |
| Group source inputs | Resolve to JSON lists and use the JSON path. No new locator kind is implied. |
| Deferred JSON/media inputs | Same rules after the published value is accepted for the execution. Do not precompute locations before that value exists. |
| Trace slots | Dedicated trace checks use the existing tenant-scoped trace source and shared projection. The host citation reader has no trace-location implementation; a trace declaration is not a readable media file. Agent binding does not automatically turn it into trace JSON. |
| Samples slots | Restricted to scheduled drift checks by existing validation. They are not Agent prompt inputs requiring citation menus. |

The relevant format inventory has 18 media formats. The table covers all of
them and the non-media input kinds. It does not conceal missing precise-location
support by claiming every accepted input is fully citable.

Owners: [media inventory](../../../../crates/skald/skald-spec/src/media.rs),
[units, lines, locates and leaves](../../../../crates/shared/wyrd-loader/src/extract.rs),
[workspace mounting and lineage](../../../../crates/wyrd/wyrd-server/src/verification/hosted/workspace.rs),
[slot restrictions](../../../../crates/wyrd-spec/src/card/verifier/validate.rs),
[trace projection](../../../../crates/vala/vala-verify/src/trace_source.rs).

### A representation mismatch, separate from the one-word failure

For inline JSON strings, the prompt shows the raw string while citation lines
are computed from its JSON encoding. A string containing a newline is shown as
two prompt lines, but its JSON encoding contains an escaped `\n` and occupies
one physical line. Non-string JSON is compact in the prompt but pretty-printed
for inline citation line validation. A model counting prompt lines can therefore
produce a reasonable-looking reference that Wyrd rejects.

This is source-backed mismatch evidence, not proof of the reported live failure.
Changing existing JSON line semantics or removing those locators would change
accepted behavior and needs a separate explicit decision; do not silently do it
while fixing stale schema documentation.

## Why a complete per-input location schema is not the general fix

The one-line example can be represented by small enums. That does not establish
a solution for arbitrary evidence:

- A document with N lines has N(N+1)/2 possible inclusive ranges. Listing all
  ranges scales quadratically. Numeric bounds alone cannot relate `start` to
  `end` across the portable provider schema subset.
- JSON paths scale with the document's structure and include escaped keys and
  container references. Enumerating a large document can exceed provider schema
  limits and exposes input keys in a schema that may have a different cache or
  retention lifetime from the execution's evidence.
- Image/page regions have a coordinate space, not a short finite menu. Existing
  page membership does not establish geometric bounds or semantic relevance.
- Building all location menus before every request would eagerly read/extract
  evidence that an uncited verdict never needs today. That moves storage waits,
  CPU work and memory onto the verification path.
- Native-format support differs. Anthropic documents unsupported numerical
  constraints; OpenAI documents schema enum/size limits; Gemini documents schema
  complexity limits. Local evidence validation remains necessary.

Primary sources: [Anthropic structured-output limitations](https://platform.claude.com/docs/en/build-with-claude/structured-outputs#json-schema-limitations),
[OpenAI structured-output limits](https://developers.openai.com/api/docs/guides/structured-outputs),
[Gemini structured-output limitations](https://ai.google.dev/gemini-api/docs/structured-output).
These were checked on 2026-11-19; no provider enforcement experiment was run.

## Current proposal

This replaces the source/located mode proposal and the documentation-only
recommendation. The agreed public option is `citations_required: bool`, default false. The
maintainer approved the full behavior below, including the changed treatment
of invalid optional references, and requested a new task with smoke carryover.

### Outcome and authoring

A caller asking a simple question gets the judge's otherwise valid verdict
without an unnecessary citation requirement. An author who requires evidence
references opts in explicitly:

```python
# Citations are optional supporting information.
Check.agent(judge, inputs={"answer": "inputs.answer"})

# At least one valid citation must accompany the judgment.
Check.agent(
    judge,
    inputs={"document": "inputs.document"},
    citations_required=True,
)
```

`False` means optional, not disabled. The model may supply citations in either
case. `True` requires at least one valid citation on every returned judgment,
including failed and inconclusive judgments; it is not limited to passes.
No source/located modes or input-length heuristics are introduced.

### Citation shape

Make `Citation.locator` optional in the canonical contract and the Agent's
response schema. An absent locator means the whole original source:

```json
{"slot": "answer"}
```

A precise reference remains supported:

```json
{"slot": "document", "locator": {"page": 3}}
```

The source must be reachable by the check in both cases. If a locator is
supplied, validate it using the existing evidence-location reader. Never turn
an invalid precise reference into a valid whole-source reference. A valid
reference establishes source/location existence, not semantic support for the
judgment. A whole-source reference does not claim the file was parsed.

Allowing an absent locator alone does NOT fix the reported failure: a model
could still supply line 2. The following acceptance policy is therefore an
explicit necessary part of this proposal.

### Separate citation validity from the judgment when optional

The engine validates every supplied citation and classifies it as accepted or
rejected. Only accepted references appear in `RequirementResult.citations`.
Add one host-derived `rejected_citations` result field containing each rejected
reference and a bounded validation reason/code. It is captured and exposed
under the existing sensitive-result rules, not logged as ordinary diagnostics.
It is never requested from the model or treated as valid evidence. An absent
or empty rejection list is omitted from serialized results.

| Setting and response | Requirement behavior |
|---|---|
| Optional; no citations | Preserve the otherwise valid authored judgment. |
| Optional; valid citations | Preserve the judgment and accepted citations. |
| Optional; invalid supplied locations or unreachable slots | Preserve the judgment; retain the rejected references and reasons separately. |
| Required; no accepted citation | Check validation error, recorded as inconclusive, with the missing/rejected-citation explanation. |
| Required; one or more accepted citations | Preserve the judgment and accepted citations. Any additional invalid references remain explicitly rejected. |

The `required` rule is exactly "at least one valid citation", not "all supplied
citations must be valid". No second strictness setting is proposed. A caller
needing every citation to be valid would need a separate agreed requirement;
do not imply that guarantee here.

This classification concerns structurally valid citation objects whose source
or location fails semantic validation. Malformed JSON, an invalid Verdict
shape, provider refusal or invalid declared data remain ordinary output errors;
optional citations do not make an otherwise invalid response acceptable.

A temporary evidence-read failure is not proof a reference is invalid. Keep
existing retryable/busy/infrastructure behavior; do not classify it as a
rejected citation or use it to manufacture an accepted result. Distinguish a
known nonexistent location from inability to validate it now.

### Before and after: the exact live-test failure

The judge returns passed and cites line 2 of `answer="ready"`.

Before: line 2 does not exist, so the entire requirement becomes inconclusive.

After, with the default false: line 2 is recorded as a rejected citation, the
accepted citation list is empty, and the authored passed judgment is preserved.
The caller can see that it has no validated supporting citation. Wyrd does not
pretend the reference resolved or silently throw it away.

After, with required true: there is no accepted citation, so the requirement
remains inconclusive. The author explicitly asked Wyrd not to accept a judgment
without a valid reference. A whole-source reference to answer would satisfy
this requirement without needing a line number.

This directly fixes the optional-reference failure even if the model continues
returning exactly the same bad location. It does not depend on the stale schema
description having influenced the model.

### Correct the contradictory schema description in the same change

Replace the stale `Verdict.citations` field documentation with the actual
optional-citation semantics. The generated response schema must not claim
uncited passes are always inconclusive. The per-check schema may use
`minItems: 1` when citations are required; the engine remains authoritative and
must enforce at least one ACCEPTED citation, not simply a nonempty raw array.
Both modes permit whole-source references and optional precise locators.

No per-input location menus, automatic prompt directions, new correction
messages or new retry loop are proposed. Existing structured-output validation
and its conversation behavior remain in place for schema-invalid answers.

### How this generalizes across input types

Default-mode acceptance no longer depends on a model guessing a precise
location. A whole-source citation validates against the existing reachable
original-source map, independent of JSON size, page count or document format.
Only a supplied precise locator invokes format-specific location validation.

The existing input/format table above remains the reference for precise
locations and limitations. JSON, text, images, documents, attachments and
retained PR sources can use source-only references wherever already reachable.
A source-only reference does not invent archive-member addressing or guarantee
that an opaque file was parsed. Trace and samples keep their existing input
compatibility and consumers; this change does not add Agent trace ingestion,
trace citation extraction or drift citation requirements.

### Owners, connected flow and public surfaces

1. `wyrd-spec` owns the boolean on Agent-check policy, the optional locator,
   and the host-derived rejected-citation result type/field. False is the
   omitted default. Existing precise citation payloads remain readable.
2. Agent binding reuses the current per-invocation schema edit for reachable
   slots. Include requiredness in any edit cache identity. Preserve the
   Prompt/Card, custom data and concurrent invocations. Providers receive the
   normal response schema, not a Wyrd-specific API parameter.
3. The engine uses its existing source-reachability and retained-PR checks, and
   the existing evidence reader for precise locations. Return typed validation
   outcomes; do not parse error strings to distinguish invalid evidence from
   transient infrastructure failure. Continue validating after a known invalid
   reference to preserve any other valid ones. Reuse evidence location work
   within the check so many citations do not cause repeated extraction.
4. The engine applies the requiredness rule, captures the accepted and rejected
   references in the existing execution outcome, and aggregates the requirement
   through the existing decide policy. No invented citations, another model
   call, new evidence store or migration is proposed.
5. Rust, Python and TypeScript builders expose the same boolean; their result
   types, HTTP/MCP and inspection show accepted versus rejected references.
   UI inspection shows a missing locator as whole input and rejected references
   separately, without labeling them as validated evidence. Historical results
   with precise citations remain readable; absence of the new field means no
   rejection information was recorded, not that historical citations were
   revalidated.

The boolean is for direct-Verdict Agent checks. Jev/Gemini Decisions native
transforms retain their existing empty-citation behavior. Explicit true with
such a transform is refused at declaration because the transform cannot meet
it; absent/false does not invent provider citations. Code checks can return
whole-source or precise references under the canonical Verdict contract and
receive optional-citation classification; no additional code-check authoring
option is added without agreement.

### Meaningful tradeoff and authority conflict

This deliberately changes the trust policy for optional references: Wyrd can
accept a judgment that has no accepted citation, even if the judge attempted
an invalid one. The invalid reference remains inspectable and is never admitted
as evidence. An author needing a citation must set required true.

Architecture currently requires every invalid supplied citation to cause a
check validation error. This proposal changes that rule for optional references
and for required responses that also have valid references. It also allows
source-only citations. The maintainer approved both changes; specification revision 6 and the targeted
Verifier authority update record them before implementation. It would be misleading
to call this only a documentation correction or silently remove old assertions.

## Verification and observable success

The decisive regression test scripts exactly the same passed-plus-line-2
response for `answer="ready"` twice: optional mode must preserve passed and
expose a rejected citation; required mode must return an inconclusive check
error because it has no accepted citation. This proves the logic fix without
assuming a model changes its output.

Also prove citation-free default success; required empty-list refusal;
whole-source acceptance without calling the location reader; valid precise
reference preservation; mixed valid/invalid classification; unreachable-source
rejection; and preservation of transient evidence failures. Existing declared
custom data and source-lineage safeguards must remain intact. Reuse the existing
engine, host reader and integration owners, not another fixture framework.

Inspect actual generated provider requests for the corrected description and
requiredness. Prove shared schema isolation and Rust/Python/TypeScript SDK plus
HTTP/MCP result read-back for both citation kinds and rejected references.
Reuse existing format-specific reader tests to establish precise-location
semantics; add only cases needed by changed classification or new source-only
references. Do not turn the readable smoke example into a protocol matrix.

Run the unchanged five-provider example in mock and explicit live modes with
optional citations. Record actual outcomes and citations under the existing
capture policy. This does not guarantee models will always judge correctly.

No runtime tests, benchmarks, builds or paid provider calls were run during
this design research. Implementation changes the verification hot path and
must inventory added/moved waits and obtain a clean `bench:l1:verification`
VALID comparison under current maintainer rules. Source-only references need
no new storage reads. Precise-reference validation keeps its existing read path;
classifying multiple references must not reread/reextract their common source.

## Decisions and handoff

No hard-coded prompt injections, location-enumeration framework or new retries.
The boolean spelling follows the maintainer's suggestion. The maintainer approved
its acceptance policy, whole-source citation support and rejected-citation
result field together. The earlier source/located modes
and documentation-first recommendation are superseded.

The design is finalized. Specification revision 6 and the targeted citation
section of `architecture/wyrd-design.md` record approval. TASK-005 implements the
citation change and carries forward TASK-004's unfinished mock/live proof; the
old test-only task is superseded. No production implementation, test execution,
Git staging or commit was performed by this planning pass.
