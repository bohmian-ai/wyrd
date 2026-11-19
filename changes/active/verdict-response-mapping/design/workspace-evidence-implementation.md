# Workspace evidence retrieval: concrete implementation proposal

Status: finalized. On 2026-11-19 the maintainer agreed to this concrete
implementation design and requested revision of TASK-005. Approved specification
revision 7 and the owning architecture sections record this agreement.
Implementation has not started in this planning pass.

## Outcome and research basis

An Agent judge searches and reads the files already in its workspace, refines
queries, and selects evidence it actually retrieved. Wyrd supplies the original
source location and records that canonical citation. The model does not generate
page numbers or JSON paths in its final evidence selection.

The research supports the workflow and evaluation approach, not these proposed
Wyrd field names:

- [Claude context engineering](https://www.anthropic.com/research/effective-context-engineering-for-ai-agents)
  describes glob/grep plus just-in-time reads and progressive discovery.
- [Deep Agents tools](https://docs.langchain.com/oss/python/deepagents/tools)
  expose filesystem discovery, content search and paginated reads. Wyrd already
  has corresponding owners; another retrieval service is unnecessary here.
- [Meilisearch](https://www.meilisearch.com/docs/capabilities/agentic_search/overview)
  puts query choice and retrieval use in the Agent loop, with an indexed search
  backend. Adopt that separation, not an unsolicited Meilisearch deployment.
- [Mind2Web 2](https://proceedings.neurips.cc/paper_files/paper/2025/hash/fdcec9f5b99aa4fc8f4fb8487802d737-Abstract-Datasets_and_Benchmarks_Track.html)
  combines explicit criteria, tools, semantic judgments and aggregation, and
  distinguishes retrieval failure from incorrect synthesis. It informs how to
  evaluate Wyrd's judge, not a guarantee about any individual semantic answer.

## Public tool behavior

Keep fs.list, fs.search, fs.read and fs.extract. No evidence.search/read namespace,
new search agent, embedding service, external index or additional Agent loop.

Add optional `view: "file" | "evidence"` to fs.search and fs.read, default file.
The distinction earns its place: current file tools promise actual file lines;
an original-document evidence view must not present extraction-JSON lines as
PDF pages. Existing callers retain their raw file behavior.

In evidence view:

- fs.search reuses literal/regex matching, case controls, path/glob filtering
  and result limits, but matches canonical evidence-unit text. Return bounded
  matching passages and issued references, with an explicit cut indicator.
- fs.read returns canonical units with more surrounding source context, using
  its existing bounded result/continuation pattern. Its cursor is a returned
  continuation position for that path/view, not a model-generated source line.
- fs.list retains discovery and indicates which files have an evidence view.
- fs.extract retains its existing JSON output and response metadata. It also
  registers an original-source evidence view for that output path; it does not
  change the locked ExtractOutput JSON or create a separate disk index.

For example, after extraction:

```json
{"path":"/work/policy.json","query":"refund|return|reimburse","regex":true,"view":"evidence"}
```

A proposed fs.search result is:

```json
{
  "matches": [{
    "path": "/work/policy.json",
    "text": "Returns are accepted within 30 days of delivery.",
    "reference": "e1",
    "source": {"slot":"policy","locator":{"page":3}}
  }],
  "truncated": false
}
```

The reference spelling is illustrative; actual identifiers must be unique to
the invocation and have no user-authorizable meaning. The model can search
again or read the matching file in evidence view for context. The search term
does not need to equal its eventual claim. No exact-quote acceptance rule or
hard-coded question-specific instruction is added.

Supported binary documents still use fs.extract before evidence search/read.
Unsupported evidence views produce a clear tool error, not an empty successful
search or an invented text extraction. Searches across directories identify
skipped/unavailable views within bounded result metadata; truncation never
means the whole workspace was exhaustively searched. No-match, result-cut,
unsupported-view and transient-read outcomes remain distinguishable.

## Provenance representation and algorithms

Extend the existing Workspace's file metadata with an optional immutable
evidence view. Its units pair text with canonical Citation values from the
existing loader/evidence reader; use shared backing and existing memory charges
rather than copy whole documents for each query. Search/read take borrowed
unit text, apply their existing selection/limit machinery and issue references
only for units actually returned to the model.

Mapping is determined by the source and extractor, never by the model:

| Source | Canonical unit and citation |
|---|---|
| Original text/Markdown/HTML/CSV | Actual source lines and inclusive original line locators. |
| Original JSON | JSON-value units and their real JSON pointers; preserve escaping and original identity. |
| PDF extraction | Each extracted page's text and original page number. |
| PPTX extraction | Each slide's text and original slide number. |
| DOCX/XLSX extraction | Content fields in the canonical extraction and their original canonical JSON pointers. |
| Images and opaque formats | Whole-source references where reachable; no fabricated text, OCR or rectangle verification. |
| Arbitrary derived values | Precise references only if original-coordinate provenance is actually retained; otherwise whole-source references for known original lineage, never invented precise mappings. |
| Scratch with no original lineage | Searchable/readable file content, but not an accepted original-evidence reference. |

Preserve sources when mounting and extracting. An evidence view for a selected
value must not expose unmounted content merely because it knows the source
slot. Where a projection has no exact reverse location mapping, return only
its known original-source reference rather than claim a projected line is an
original line. No archive-member, trace/sample Agent support is added.

For an extracted JSON output, the evidence view points to its typed extraction
units, not that JSON file's physical lines. Associate the view with the exact
output bytes. Before issuing a reference through a mutable /work path, confirm
the file still matches that extraction, using bytes already loaded by the read
path; a changed file cannot keep the stale view. fs.write invalidates registered
provenance, and the content check also covers writes through code.run. A changed
file remains ordinary scratch; explicit re-extraction to a new output restores
a proven view. Existing issued references still identify their original pinned
evidence; they do not start referring to edited scratch.

## Issued references and final model answer

Keep one reference collection on the existing ToolSession/Agent attempt. Each
entry maps a server-issued ID to the canonical source/locator that was returned
with a passage. The collection is bounded/charged by current process resource
and tool-result budgets, scoped to the invocation and never shared across
tenants, checks, fanout items or retry attempts. It is an in-memory capability,
not a new table or service. Do not hold its lock across IO or model calls.

For a direct named-Verdict Agent check with a workspace and declared
fs.search/fs.read, specialize that invocation's model-facing response schema
to reference selection. The canonical SDK/result Citation contract remains the
one approved for TASK-005. The model-facing citation items become:

```json
{"reference":"e1"}
```

The model's otherwise ordinary Verdict therefore contains, for example:

```json
{"outcome":"passed","reason":"The requested return is within the policy window.","citations":[{"reference":"e1"}]}
```

Skald validates this response against the exact outgoing specialized schema.
Before completing the invocation, the owning Vala executor resolves the returned
IDs while the ToolSession/reference collection is still alive and constructs
the canonical Verdict. The engine then validates the canonical source/locator
and applies citations_required and aggregation as usual. The recorded result
contains the real citation, for example policy/page 3, not an ephemeral e1.
Preserve custom data and do not serialize/reparse whole provider responses.

Unknown, invented or foreign IDs are invalid model output, not resolvable
citations. They use the existing output-error/check-error path; never guess a
mapping or silently drop them. This applies even when citations are optional,
just as malformed Verdict structure remains an error. This model-output rule
is an explicit new part of the tool proposal, not a reinterpretation of
TASK-005's accepted-versus-rejected canonical citation policy. No new repair
conversation or retry allowance is added. Existing schema-error correction
still behaves as it already does.

Tool-free checks and code checks keep canonical source/locator citations.
Native fixed-decision transforms keep their existing behavior. General Agent
steps can use the filesystem tools, but do not acquire the direct-Verdict
reference adapter. This deliberately changes the model-facing format for
workspace-enabled named-Verdict checks; it needs approval and updated tool/
contract descriptions, rather than pretending an optional tool-output field
alone guarantees that a model cannot invent a page.

An attempt resolves references before its workspace/session is dropped.
Reference IDs expire with that attempt. Interrupted/retried Agent work follows
its existing restart/retry behavior and receives fresh IDs; it must not replay
old reference IDs as if they were valid in the new attempt. Canonical recorded
results survive independently of this temporary lookup. No new resumable-Agent
conversation or durable reference registry is promised.

## Concrete owner changes

- Shared loader: expose/reuse canonical unit iteration and citations. Do not
  introduce another parser or redefine any source format.
- Server hosted Workspace: store shared evidence views and output identity;
  extend search/read with evidence view; register provenance in extract and
  invalidate it on writes. Existing file operations keep their defaults.
- Hosted tool descriptors/dispatch: add the view argument and bounded
  evidence-result fields, using the existing permission and tool-call owners.
- Vala ToolSession and AgentExecutor: own/retain the attempt-scoped reference
  collection, specialize the direct-Verdict request schema, resolve returned
  references before teardown and pass canonical results to the existing engine.
- Contracts/docs/generated catalog: expose the changed tool arguments/results
  and model-facing reference form through their existing owners. SDK execution
  results and HTTP/MCP inspection retain canonical Citation values.

Inspect current consumers before edits. Reuse existing caches, resource ledgers,
capture and error types. Lazy source materialization can add file IO/extraction
and retained memory; inventory changed waits and approve any new wait in the
tool specification. No new PostgreSQL statement, synchronous result/audit write,
pool/client/runtime or external search dependency is proposed. A clean
verification benchmark is required for the eventual hot-path implementation.

## Observable proof

Deterministic connected tests exercise SDK -> real WyrdTestServer/gateway ->
scripted tool-capable provider -> workspace tools -> final canonical result:

1. Find/read a text passage, select its issued ID and inspect the exact original
   slot/lines in the result. No model-supplied page/path is used.
2. Extract a PDF, search/read its evidence view, select a page-3 passage and
   inspect policy/page 3; never record extraction-JSON line numbers. Repeat
   equivalent canonical mappings for JSON, PPTX, DOCX and XLSX at reader owners.
3. Refine an unsuccessful search using alternate terminology and read more
   context. Bounded/truncated results and unsupported formats stay explicit.
4. Invent or reuse another invocation's reference: it cannot become accepted
   evidence. Verify isolation, retry scope and canonical result read-back after
   session teardown, plus ordinary permission/capture controls.
5. Modify an extracted output using fs.write or code.run. Subsequent evidence
   reads cannot issue references from stale provenance. Scratch cannot be cited
   as original evidence; previously issued original-source IDs do not change.
6. Preserve raw file-mode behavior, tool-free/canonical checks, requiredness,
   custom data and existing output/infrastructure failures.

Measure semantic usefulness separately on held-out labeled requirements and
files: evidence-found rate, relevance, claim support/contradiction, final result,
tool calls, model tokens and elapsed time. Include paraphrases, misleading
keyword overlap, qualifications, negation, irrelevant real passages and evidence
split across files. Use predetermined repeated trials, not retry-until-pass.
Research supports this evaluation discipline; no cited paper establishes a
guarantee for Wyrd's chosen implementation or current provider models.

## Approved handoff

The maintainer approved this design, including the added tool view and model-
facing reference contract, with “I agree. revise the task”. Specification
revision 7 and the targeted authority update record it. TASK-005 now implements
this workspace extension together with its existing citation work and unfinished
TASK-004 smoke proof. Private helpers and metadata layout remain implementation-
owned. No runtime tests, paid experiments, benchmark, staging or commit ran here.
