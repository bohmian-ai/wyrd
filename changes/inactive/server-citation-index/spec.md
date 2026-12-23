---
id: SPEC-server-citation-index
revision: 1
status: approved
---

# Server Citation Index

Status: approved. The maintainer explicitly approved the supplied agreement in
this session; this revision records it without another approval round.

A verifier must be able to search a mounted policy PDF on its first tool turn
and cite its original page without first requesting extraction. Today workspace
evidence reads and citation validation can parse the same document separately,
and upload helpers put parsing and generated sidecars in clients.

The agreed flow is authorized acquisition of original bytes → server hashing →
lazy, persistent canonical extraction → shared workspace and citation consumers.
The **Citation Index** is the canonical `ExtractOutput`, not a second text-only
representation or an independent search service. The cache saves parsing work;
it does not grant access, change source identity, or certify semantic support.
The finalized design source is the maintainer's explicit agreement supplied with
this request; no separate design artifact is required for this two-file packet.

## Obligations

- **REQ-001 — Verified persistent identity.** On first verification access needing
  extraction of a supported document (pdf, pptx, docx, xlsx, csv, json, md, txt,
  html), `wyrd-server` hashes the actual acquired bytes itself. It never uses a
  client-declared upload hash, including GCS/Azure metadata, as proof of content.
  It persists the canonical index through internal `wyrd-storage`, keyed by
  `(tenant_id, server_verified_sha256, extractor_version)`. Successful later
  accesses reuse that index, including after server restart; changed bytes or
  extractor version cannot reuse the old key. Existing Artifacts and direct File
  uploads require neither re-upload nor client preparation.
- **REQ-002 — One index, both consumers.** `Workspace::units_of` and
  `TenantEvidence`'s original-location/quote validation consume this same index.
  Raw supported `/inputs` documents support Turn-1 `fs.search` and `fs.read`
  with `view='evidence'`, with native Page, Slide, Lines or JsonPointer locators.
  An Agent's `code.run` can use the same mounted paths and existing authorized
  nested tool bridge without an `fs.extract` preparation turn. Subsequent
  `citations_required=True` validation does not parse the PDF again. A complete
  search → read → cited verdict journey works with exactly
  `tool_names=['fs.search', 'fs.read']`. Default `view='file'` retains actual-file
  semantics; mounting and listing alone do not eagerly parse documents.
- **REQ-003 — Bounded, retryable shared work.** Concurrent builds for the same
  key coalesce rather than duplicate extraction. Extraction stays within
  `HostedLimits`; working and retained memory use existing `ByteLedger`
  accounting. The bounded process cache is charged to
  `ProcessResources::memory()`, including retained index data. A document too
  large for in-memory retention remains usable through the supported bounded
  path if it fits existing extraction/workspace limits; this does not raise
  those limits. Transient memory or storage failures remain busy/retryable
  infrastructure outcomes, never `invalid_citation` or durable negative entries;
  a later access can succeed. Cancellation/failure cannot publish a partial
  usable index. Existing tenant, source, tool and selected-content authorization
  applies on hits as on misses; identical bytes confer no cross-tenant access.
- **REQ-004 — Observable reuse.** Counters/tracing distinguish `memory_hit`,
  `storage_hit`, and `extracted` deterministically. Upload plus two verifications
  of one document extracts once; restarting the server over the same storage
  produces one storage hit without another extraction; a subsequent access is a
  memory hit. `extracted==1` across that lifecycle is cumulative test-observed
  work, not a requirement that process-local counters survive restart. Failed
  builds may retry; “once” describes successful reusable builds for the same key.
- **REQ-005 — Canonical fidelity.** Persist and reload the full `ExtractOutput`
  semantics, including DOCX structure, XLSX sheets/cells, JSON pointers, text line
  ranges, PDF pages and PPTX slides. Preserve original-source mapping, selected
  value confinement and exact quote validation: quotes are non-empty, at most
  1,000 characters and occur exactly once at the cited text location, without
  normalization. Invalid locations/quotes remain rejected under existing citation
  policy. Do not flatten documents into text that loses canonical coordinates or
  accept a scratch/sidecar coordinate as an original location.
- **REQ-006 — Remove upload extraction.** Remove upload `extract=True`/`--extract`
  options and helper-generated `extracted/<P>.json` sidecars/reporting from
  `wyrd-loader`, CLI and Rust/Python/TypeScript SDKs, including authored stubs and
  generated projections. Preserve ordinary upload, inventory, versioning and
  offline Card authoring. Existing uploaded files remain ordinary inventory;
  this change does not delete user data or prohibit manually uploaded JSON.
- **REQ-007 — Server parser ownership.** Move extraction/inspection implementations
  and their ten heavy parsing dependencies (`lopdf`, `hayro`, `calamine`, `csv`,
  `quick-xml`, `zip`, `png`, `jpeg-decoder`, `gif`, `tiff`) out of
  `crates/shared/wyrd-loader` into a server-owned crate. Reuse the existing Rust
  parsers and canonical contract, not a second implementation. Keep
  `wyrd-loader` usable for offline Card authoring without those implementations
  or dependencies. Server extraction actions, `fs.extract` and inspection retain
  their supported behavior; only client-side upload extraction is removed.
- **REQ-008 — Complete authority and caller cleanup.** Remove dead/stale client
  extraction code, generated-sidecar fixtures/tests and obsolete
  workspace-unavailable workarounds; replace still-required behavioral coverage
  with proof of this flow. Update `architecture/wyrd-design.md` and
  `changes/active/verifier-artifact-workspaces/spec.md` to remove contradictory
  client-preparation, shared-parser and evidence-access promises, referencing
  this approved revision for the replacement. Update affected docs, examples,
  descriptors and callers so there is one current authority, without aliases.
- **REQ-009 — Comparable benchmark arms.** Resume
  `sdks/wyrd-sdk-python/benchmarks/policy_citations/`: `wyrd_cited.py` mounts raw
  policy PDFs/CSV and uses `tool_names=['fs.search', 'fs.read', 'code.run']`,
  never `fs.extract`. Hold authored system instructions and question text
  strictly constant across Control A, Control B and Wyrd, removing arm-specific
  retrieval/answer hints. Provider protocol, tool declarations and required
  response-schema transport still reflect each arm; they must not introduce
  different task instructions. Keep the same corpus, model and reasoning budget
  for a comparison and retain deterministic grading and recorded costs/errors.
- **REQ-010 — Corpus v2 and proof.** Harden the benchmark corpus to generation v2
  (distinct from the policy document's existing v2.0 label): remove the page-1
  TOC roadmap and prompt hints, add false-premise traps, near-miss lexical
  distractors, partial-override amendments and dense realistic pages. Ground
  truth and locators must match the actual generated bytes. Offline proof and a
  live three-arm pilot must exercise the updated corpus and server path; report
  observed accuracy, citation validity/grounding, hallucinations, turns, cost and
  errors without claiming a predetermined winner.

## Boundaries and acceptance

The existing [Artifact, citation and workspace contracts](../../../architecture/wyrd-design.md),
[security posture](../../../architecture/wyrd-security-posture.md), and
[testing rules](../../../AGENTS.md#testing) carry forward except for the explicit
replacements above. The approved persistent lookup/write is the newly authorized
storage wait previously excluded by workspace evidence-view guidance. Internal
cache objects are not uploaded Artifact sidecars or a public inventory/API.
No new endpoint, MCP tool, OCR, image-text extraction, archive-member locator,
shell runtime, client parser fallback or change to verification result schemas
is required. Existing image inspection remains covered by the ownership move.

Read budget: index access adds zero public HTTP calls and zero SQL/Bifrost
statements to existing source acquisition/authorization. Once bytes are acquired,
each distinct document key needs at most one persistent cache lookup on a memory
miss and one index write on a successful cold build; hits need no re-extraction.
Lookups are per document, never per unit, match or citation. Existing bounded
tool output, pagination and deadlines remain in force. Parsing, hashing and cold
storage IO still cost work; this is not a latency guarantee.

Acceptance is the connected raw upload → evidence search/read → validated verdict
journey, together with restart/concurrency/resource proof, canonical-format
round trips, client/dependency/authority cleanup and offline/live benchmark
evidence. The single task supplies executable scenarios against these IDs.
