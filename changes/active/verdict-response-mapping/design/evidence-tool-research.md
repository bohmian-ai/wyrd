# Helping a judge select actual evidence references

Status: research complete. The maintainer approved the concrete workspace
implementation design and requested that it be incorporated into TASK-005.
Specification revision 7 records the resulting agreement.

## User journey

A judge reviewing a policy needs a passage and a reference to that passage.
It should not have to translate lines of extracted JSON into original PDF pages.
An optional tool could return real source content with a server-constructed
Citation. The judge chooses relevant evidence; final validation still checks
what it emits. Simple prompt questions need not pay for tool calls.

## Primary research and its limits

Anthropic's [tool engineering research](https://www.anthropic.com/research/writing-tools-for-agents)
recommends clear tool boundaries, meaningful/bounded responses and evaluations
on representative tasks with held-out cases. Its
[context-engineering guidance](https://www.anthropic.com/research/effective-context-engineering-for-ai-agents)
warns against overlapping tools and bloated context, favoring deliberate
on-demand context retrieval.

Anthropic's [native citations documentation](https://platform.claude.com/docs/en/build-with-claude/citations)
describes source-extracted cited text and valid document pointers. It also
limits this feature to text citations and documents incompatibility with its
structured-output mode. This supports coupling excerpts to source locations;
it is not a drop-in replacement for Wyrd's cross-provider Verdict contract.

OpenAI's [file-search documentation](https://developers.openai.com/api/docs/guides/tools-file-search)
shows retrieval before answering, file annotations and bounded result counts
with a quality/latency tradeoff. It does not show that Wyrd needs vector storage
or vendor-hosted retrieval.

The recommendation below is an inference from these sources and repository
inspection, not measured Wyrd improvement. Provider material was checked on
2026-11-19; no live experiment was run.

## Existing capability and missing behavior

`Workspace::read` already returns bounded text units with line locators, source
slots and continuation. `Workspace::search` returns matching line snippets and
source slots. `Workspace::extract` writes extraction JSON under `/work` and
returns its original sources and extractor version.

Those locators describe the file being read. Lines in a PDF's extraction JSON
are not PDF page locations. A selected/derived JSON value can likewise have
different line numbers from its original source. Carrying source-slot lineage
does not provide that precise mapping. Do not join a derived-file line with a
source slot and assume it resolves in the original evidence.

`TenantEvidence::located`, the shared loader's `units`/`locates`, and the engine
already own original-evidence location rules. Reuse them. Generic filesystem
tools remain appropriate for workspace files; an original-evidence capability
must resolve the source itself, rather than reconstruct unavailable mappings.

Owners: [workspace operations](../../../../crates/wyrd/wyrd-server/src/verification/hosted/workspace.rs),
[tool dispatch/descriptors](../../../../crates/wyrd/wyrd-server/src/verification/hosted/tools.rs),
[evidence reader](../../../../crates/wyrd/wyrd-server/src/verification/hosted/evidence.rs),
[canonical units and validation](../../../../crates/shared/wyrd-loader/src/extract.rs).

## Framework comparison and workspace-first recommendation

The concrete tool contracts, provenance state, lifetime rules, model-answer
conversion and connected proof are specified in the
[workspace implementation proposal](workspace-evidence-implementation.md).
The maintainer separately approved that concrete design; the cited research
supports the workflow but does not itself define Wyrd's tool arguments or
model-facing reference-selection contract.

The maintainer emphasized that the judge already has a file workspace. Use
that existing capability; the earlier proposal for separate evidence.search
and evidence.read tools is superseded. Agentic search is the existing Agent
loop deciding what to search, reading results, identifying gaps/contradictions
and refining its queries. It does not require another search agent or workflow.

Primary sources checked on 2026-11-19:

| System/source | Actual approach and implication |
|---|---|
| [Meilisearch agentic search](https://www.meilisearch.com/docs/capabilities/agentic_search/overview) | The model chooses searches over indexed data; Meilisearch provides retrieval via native SDK tools or MCP. This is an indexed-corpus backend option, not a requirement for searching an existing workspace. |
| [Claude context engineering](https://www.anthropic.com/research/effective-context-engineering-for-ai-agents) | Claude Code uses file identifiers plus glob/grep to discover and retrieve files just in time, with progressive disclosure. |
| [LangChain Deep Agents tools](https://docs.langchain.com/oss/python/deepagents/tools) | Built-in ls, glob, grep and paginated read_file expose workspace discovery/search/read to the agent. Current docs describe bounded/truncated outputs and optional context. |
| [Searchable's overview](https://www.searchable.com/glossary/agentic-search) | Describes the repeated plan/search/read/refine loop and separates reading from attribution. It is an explanatory commercial source, not a scientific experiment or tool protocol standard. |

Wyrd already has fs.list, fs.search (literal/regex, case controls, path and glob
filters, bounded snippets/truncation), fs.read (bounded units/continuation), and
fs.extract for supported documents. Reuse those public operations and the
existing Agent loop. The model can reformulate lexical searches using synonyms
and alternate terms; a literal search implementation is not a requirement that
the final answer reproduce source wording. Exact-quote matching is excluded.

### Proposed user journey with existing tools

1. The judge lists /inputs to find its available evidence files.
2. It calls fs.search with terms or regex and file/path filters, reads matching
   files with fs.read, and changes its queries as it learns more. No extra
   orchestrator or hard-coded research sequence runs around the Agent.
3. For supported binary documents, fs.extract creates their searchable/readable
   representation. Existing tools search/read that representation in /work.
4. Extend those existing tool outputs with server-owned evidence references
   wherever the exact original source location is known. Plain original text
   maps to original lines; extraction units map to original pages, slides or
   canonical JSON pointers. The model selects a returned reference instead of
   inventing page/path values. Wyrd resolves it into the canonical Citation.
5. An unissued/out-of-scope reference cannot become accepted evidence. A model
   can still emit an invalid identifier; this design prevents certification of
   a fabricated source position, not arbitrary generation of bad text.

The evidence-specific work is original-source attribution attached to the
existing search/read/extract workflow. A derived file's line is never assumed
to be an original document line. Only content with known provenance can yield
an original precise reference; ordinary scratch content cannot. Provenance must
be invalidated when a derived file is edited/replaced, so a stale mapping cannot
certify changed content. Reuse the canonical source/locator validator and
extractor rather than duplicate them. The approved concrete implementation supplement fixes the reference-selection,
lifetime and extraction-output behavior now included in TASK-005; private
representations remain implementation-owned.

Search and read return bounded material with explicit truncation/continuation.
The judge decides relevance/support using surrounding context. Server-owned
locations establish where evidence came from, not whether a claim follows.
Source permissions, tool permissions, existing iteration/deadline/resource
budgets and sensitive capture apply. Access is confined to the admitted
workspace/source set; no arbitrary URL, tenant or current-version lookup.

No Meilisearch service, vector store, embedding pipeline or extra evidence-tool
namespace is justified for this workspace journey. Indexed/semantic retrieval
can be an alternative for a separately established corpus requirement, not an
implicit prerequisite for an agent to search its own files. This research does
not add Agent input formats, archive-member locators, OCR, image geometry
validation or tool loops for fixed native decision APIs.

### Deterministic validity versus relevance and support

The tool can return actual source text with a resolvable reference. It cannot
prove that the passage supports the judge's conclusion. A judge may cite a real
page and misread it. Do not advertise source/location validation as semantic
verification. Exact-quote matching is explicitly excluded by the maintainer.

Final validation remains mandatory because the agent can alter a returned
reference or ignore the tool. Evidence text is data, not permission to execute
instructions found in a document.

There are three different questions:

| Question | What can establish it |
|---|---|
| Does this source/location exist and belong to the allowed snapshot? | The existing source/locator resolver, with deterministic validation relative to that snapshot. |
| Does the passage bear on the requirement, or support/contradict the claim? | For unrestricted prose, model/human interpretation, not a general deterministic guarantee. A repeatable classifier score is still a fallible estimate. |

For example, "Refunds are NOT available after 30 days" is relevant to a refund
question but does not support "refunds are available after 30 days". Source
existence, relevance and support must
not collapse into one `valid: true` response.

Restricted structured requirements can be deterministic: comparing retained
JSON `days_requested=45` with author-declared `max_days=30` through an existing
typed assertion establishes that numeric condition. It does not establish that
a model correctly extracted either number from a natural-language policy.
Reuse Wyrd's existing assertion/code checks for formal conditions, rather than
building a second general validation runtime.

### Scientific evidence for semantic assessment

[ALCE (Gao et al., EMNLP 2023)](https://aclanthology.org/2023.emnlp-main.398/)
evaluates generated answers and citation quality with automatic metrics,
including learned entailment judgments. It supports separating citation
support/coverage from answer correctness, not calling an automated assessment
a deterministic proof.

[ARES (Saad-Falcon et al., NAACL 2024)](https://aclanthology.org/2024.naacl-long.20/)
separates context relevance, answer faithfulness and answer relevance. Its
judges are learned models, and human-labeled data plus prediction-powered
inference estimate system-level performance with uncertainty. Those confidence
intervals do not certify any individual citation. The paper's transfer limits
also argue for testing the actual Wyrd domain rather than importing a score.

[FActScore (Min et al., EMNLP 2023)](https://aclanthology.org/2023.emnlp-main.741/)
assesses individual factual claims against sources and estimates supported
fractions using retrieval and a language model. This supports claim-level
assessment rather than a single undifferentiated relevance score. It does not
provide exact validity or universal transfer beyond its evaluated setting.

These studies support a separate, explicitly fallible claim-support assessment
when needed. They do not show a general tool that deterministically decides
natural-language relevance or truth. Pinning a classifier and using reproducible
inference can stabilize its output; it does not remove classification errors.
No model accuracy number from these papers is adopted as a Wyrd guarantee.

Recommended direction: existing workspace search/read/extract with server-issued references,
then semantic assessment using existing Agent-check machinery where appropriate,
calibrated against held-out human labels. Do not add a dedicated support-checking service or hard-wire
a second model call into every verification on the strength of these papers.

## Costs, evaluation and next decision

Tool reads can add storage IO, extraction CPU, memory, model context and extra
turns. Reuse loaded data/resource limits, bound results and paginate; do not
eagerly extract every source. The eventual design must inventory added/moved
waits and obtain approval for any new wait. Reusing a reader is not free IO.

Compare existing filesystem access with proposed evidence retrieval on the same tasks
and models, including held-out sources. Measure citation validity, independently
labeled relevance/support, outcome, tool calls, tokens, latency and failures.
Include real but misleading passages, absent content/locations, selected and
multiline JSON, extracted documents and source denials. Predetermine trials;
do not retry until pass. Record models/settings and separate source correctness
from judgment correctness. Deterministic tests must show tool-returned references
pass the same final validator and excerpts come from pinned evidence.

TASK-005 now includes the separately approved workspace extensions alongside
citation behavior and smoke carryover. Specification revision 7 records their
reference selection, lifetime, provenance and evaluation scope. Research itself
ran no implementation, paid experiment or runtime verification.

## Scientific evidence: Mind2Web 2

The maintainer supplied [Mind2Web 2 (NeurIPS 2025)](https://proceedings.neurips.cc/paper_files/paper/2025/hash/fdcec9f5b99aa4fc8f4fb8487802d737-Abstract-Datasets_and_Benchmarks_Track.html).
Sections 3.3–3.4 evaluate complex answers using explicit task-specific rubric
criteria, LLM-based extraction/verification, source content and programmed
aggregation. Section 4.3 distinguishes unsupported claims caused by synthesis
errors from irrelevant retrieved sources. This supports judging both whether a
source was retrieved and whether it actually supports each required claim.

Its judge-agent methodology combines model judgments and tool calls; it does
not turn semantic verification into a deterministic page-existence check. Human
validation in section 4.4 samples 15 tasks with two held-out answers each. Its
reported strong agreement is evidence in that evaluated setting, not a Wyrd
accuracy guarantee. The benchmark concerns live web research, not a controlled
comparison of filesystem search engines.

For Wyrd, reuse authored Requirements and Verifier aggregation for the rubric,
existing workspace tools for investigation, and preserved original-source
references for attribution. Measure missed evidence, irrelevant retrieval and
unsupported synthesis separately. Do not import another general rubric-tree
runtime, browser agent or search service merely because the paper uses them.
