# Artifact search

Status: exploring

## Problem

A developer wants a Verifier Agent to check a customer support response against policies spread across PDFs, Markdown, plain text and images. They want to grant search once without enumerating mounts. Today a developer can bundle a directory as one Artifact, but that still requires identifying the bundle and searching its contents during verification.

## Desired outcome

Find relevant passages across authorized Artifacts, inspect context and record citations that a reviewer can reopen against the exact originals. Distinguish a valid quote from a correct interpretation and from a complete search.

## Constraints and non-goals

Preserve original-only uploads, tenant isolation, accepted authority, bounded tool results, process memory accounting and the single canonical extractor. A label selects content and never grants access. A general Artifact can contain files with no supported interpretation. Report coverage gaps explicitly.

## Proposed implementation

- Developer declares the allowed policy set on the Verifier. Reuse Card labels for selection where appropriate. Define who can publish into the trusted set. Resolve one published snapshot of exact Artifact versions and files per execution. A customer's account, date or jurisdiction may narrow applicability. The model cannot widen scope.
- Prepare searchable passages in background for opted-in content through the same Citation Index that supports on-demand extraction. Use the planned native Vortex lexical writer and reader for term analysis, postings, positions and BM25. Map search results to exact source units. Keep policy documents independent of log and trace data. Split long units for ranking with a reversible mapping to their source. Keep file identity separate from content reuse. Publish coherent generations, expose readiness and withdrawals, and prevent authorization changes from exposing stale results. Keep search data rebuildable outside PostgreSQL.
- Offer artifacts.search as a bounded ranked query over the authorized subset. Filter before ranking and snippets. Return original context, location, temporary reference and coverage. Extend artifacts.open for surrounding evidence. Share the server implementation with direct API callers. A later independent execution must establish its own authority and references.
- Extend the existing reference resolver and validation to accept discovered sources inside this snapshot without a workspace. Record exact Artifact Card identity, relative file path, verified digest, extraction profile and native locator through the existing provenance machinery. Preserve access to the precise evidence for later review. Revalidate quotes against canonical text. Keep the model responsible for assessing applicability and contradictions.
- For scans, preserve OCR text and geometry with extractor identity. Open the pixels for verification and cite the region. Treat visual interpretation separately from exact text. Searching diagrams without words requires additional visual retrieval.

## Evidence and rationale

[Artifact inventory and labels](../../../../architecture/wyrd-design.md#artifact) already supply identity and classification. [Workspace search](../../../../crates/wyrd/wyrd-server/src/verification/hosted/workspace.rs) iterates paths and units in search_evidence. [CitationIndex](../../../../crates/wyrd/wyrd-server/src/verification/hosted/index.rs) answers a known document lookup. Existing pg_citation_index tests cover selection and reuse. Neither supports ranked discovery across unknown sources.

The sibling wyrd-vortex worktree's [Bifrost search design](../../../../../wyrd-vortex/changes/active/bifrost-vortex-nextgen-search/design/notes.md#search-implementation-recommendation) explicitly proposes a single native vortex/text implementation and identifies Verifier discovery as a separate consumer. The design is exploratory. Keep Artifact source identity, membership, readiness and authorization with Wyrd. Prefer reusing Bifrost publication and Oracle queries for a dedicated passage dataset if they can enforce the authorized snapshot before scoring and satisfy verification wait budgets. No storage format or dependency is settled. [OpenAI retrieval](https://developers.openai.com/api/docs/guides/retrieval) demonstrates attribute filters and hybrid ranking. [Azure document layout](https://learn.microsoft.com/azure/ai-services/document-intelligence/prebuilt/layout) illustrates spatial grounding. [Claude citations](https://platform.claude.com/docs/en/build-with-claude/citations) illustrates the limits of provider text citations for scans. These are research references only.

## Decisions and alternatives

Proposed only. Evaluate native lexical ranking on real policy questions with paraphrases, exact codes, exceptions and conflicting versions. Consider semantic retrieval only for demonstrated gaps. Measure whether all required passages appear in the first few results and whether each accepted quote reopens correctly. Test an inaccessible high-scoring match, withdrawal, incomplete indexing, policy replacement mid-check and a scanned exception. Verify query work avoids per-file fetches and catalog calls.

## Standards conflicts

[Wyrd design](../../../../architecture/wyrd-design.md) limits citation sources and reference mode to specific bindings and requires exact quote uniqueness. Dynamic discovery needs explicit source reachability, authority, retention and execution admission rules. Region locators currently carry no quotable text. Any new synchronous storage waits need an approved decision. No exception assumed.

## Open questions

Can Oracle apply Artifact authorization and version eligibility before corpus statistics and ranking without per-file lookups? Should new approved policies enter future executions automatically or require explicit versioned releases? What determines applicability for historical claims? What corpus sizes, update rates, languages and visual content must work?

## Handoff

Research only. No implementation decisions approved.
