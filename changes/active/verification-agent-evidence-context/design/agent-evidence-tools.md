# Agent evidence discovery and inspection

Status: Artifact tool workflow and four-table storage design approved and locked by the maintainer; not implemented

## Gap and existing owners

Experiment tracking and the UI do not give an Agent working file inspection. Current built-ins provide cards.list/get, workspace fs.list/read/search/extract, and Bifrost query. Artifact publication stores unparsed bytes and inventory; extraction is optional. fs.read is text-only, fs.extract extracts structure/text without OCR or rendering, and the shared Agent loop currently carries JSON tool content with text-only session persistence. Prompt media binding is precedent, not proof of working dynamic image tool results.

Owners: architecture/wyrd-design.md sections Artifact and Agents, tools, and workspaces; crates/wyrd/wyrd-server/src/verification/hosted/tools.rs; crates/skald/skald-agent/src/loop_runtime.rs; crates/skald/skald-spec/src/media.rs. Dynamic reads extend the existing no-fetch/mounted-input boundary and require an explicit owner update; this proposal is not authorization for arbitrary URL/host reads.

## Locked naming direction and storage boundary

The maintainer rejected evidence.open: tools are named after their entity. Use artifacts.open; evidence capture/citations are internal consequences of inspecting an Artifact, not a parallel tool namespace. No compatibility alias is proposed. The list/download/open workflow and request/result direction below are approved; implementation must reconcile exact exported schemas with the existing inventory owner.

The maintainer clarified that durable tracking storage tables belong in Bifrost, except registration. log_table remains an ordinary Artifact, not an automatic Bifrost user-table write. See experiment storage below.

## Approved minimal tool journey

1. Discover readable native Artifact/Experiment definitions through cards.list/get, using existing search/filter vocabulary rather than promising semantic search inside image pixels.
2. For Experiment outputs use experiments.search_runs/get_run/list_artifacts and get_metric_history. Resolve latest completed to an exact Run and exact output references. Latest and best remain distinct. Standalone Artifact lookup skips this step.
3. Approved artifacts.list_files takes an exact Artifact reference, optional path prefix and bounded cursor/limit. It projects the existing stored inventory, returning relative paths, verified format/size where available, digest, supported read kinds and a continuation cursor. Reuse the existing inventory operation/catalog name where one already owns this capability; this name is proposed, not a second inventory implementation.
4. Approved artifacts.open takes a typed source and typed selection and returns model-visible content plus exact evidence references and limitations. Sources are an exact Artifact reference plus file path, an admitted workspace path, or an external file handle issued by an operator-registered MCP tool, retaining external source identity. This is not an arbitrary URL downloader. Reuse one format-reader implementation across those sources and the browser preview owner where appropriate.
5. Approved artifacts.download takes an exact Artifact reference, one relative file path, and a bounded workspace destination; it transfers the original through existing authorized download planning/verified storage streaming. It returns {path, card, artifact_path, size_bytes, sha256}, never merely a signed URL. Destinations are inside the invocation's /work, use safe relative components, do not overwrite existing files by default, and consume existing scratch/transfer budgets. Complete and verify in staging before making the file available; clean partial transfers on failure/cancellation. The workspace registers original provenance for the returned file, invalidating derived mappings if later modified. Listing never downloads bytes. A selected directory can be transferred explicitly with a bounded paged manifest; the first-call schema below covers one file without implicit recursive acquisition.
6. Use existing fs.search for mounted/extracted text content and Bifrost query for registered large analytical tables. cards.list/inventory searches metadata/paths, not every file's contents. A generic global artifact-content search index is not required for the first pass.

## Approved open input and output

Input: OpenArtifactRequest { source: ArtifactSource, selection: ArtifactSelection }.
ArtifactSource is a tagged alternative, not optional fields mixing multiple sources:
- artifact: exact card and inventory-relative path;
- workspace: invocation-visible path;
- external: opaque external-file handle issued by a configured MCP tool, bound to this invocation/tenant/integration and source identity. This supersedes the earlier MLflow-only source proposal following the maintainer clarification; exact schema remains to reconcile.

ArtifactSelection is a tagged alternative:
- auto: dispatch to a bounded first image/page, table slice or text portion and describe supported continuation;
- image: optional source page/frame, optional crop and requested detail under server ceilings;
- table: optional sheet, projected columns and bounded cursor/row limit; return ordered columns and rows with source row/cell locators, explicit inference/parse limitations, selected range, optional total and next cursor;
- text: bounded continuation and optional document page range using existing extractor/source-unit locations.

OpenArtifactResult carries content blocks, exact source identity/digest, source locations, server-issued reference(s), the selection actually consumed, truncation/continuation and explicit limitations. Images return bounded decoded/rendered pixels as a typed media block, not a JSON base64 string or a URL the model might not fetch. Model adapters serialize supported media in their native conversation form while preserving tool-call/result structure; protocols needing a separate media message retain its link to the original result. Text/tables return structured bounded content, not a screenshot in place of actual numeric cells. Do not include a whole large original merely to display a small selection.

TIFF/PDF require bounded selected-page conversion where native image consumption is unavailable. GIF frame/time and crop/page coordinates describe what was seen. HTML uses existing text/structure extraction for Agents initially; the approved sandboxed UI preview does not imply a browser-execution/screenshot tool. Unsupported readers or unavailable model vision return a limitation, never a claimed visual inspection. No OCR, arbitrary Python deserialization or arbitrary browser execution is implied.

## Shared runtime and evidence lifecycle

- Register selected tools through Agent.tool_sources/tool_names and the existing tool resolver. Tools execute under accepted authority and source permissions/resource limits; discovery never grants access. No extra user permission step for each file read.
- Published/mounted/notebook/CI files use the same original source identity, reader and typed result. Newly discovered evidence is admitted lazily; do not download all files or whole collections to list or select them.
- Hosted verifiers record dynamically consumed sources in existing evidence custody with original locators. Standalone SDK and MCP callers receive equivalent provenance; their retention follows their configured capture policy. MLflow file paths can change: retain consumed bytes/digest as evidence rather than pretending the external path is immutable or silently registering a new Card on every read.
- Extend common Skald tool results, provider conversion and journal/session continuation to preserve typed multimodal content. SDK wrappers project shared logic; the UI is not the inspection engine. JSON-only paths such as code.run cannot consume pixel media as lossless JSON; native model inspection remains a direct tool-result capability with explicit limitations on such bridges.
- Compaction preserves identities, findings and available reread locators, not every original media block. Rereads use the pinned retained selection where available and never silently resolve latest again. Capture/retention limitations remain explicit.

## Observable success

An Agent discovers a relevant completed Run (or a standalone Artifact), lists files, sees actual ROC plot pixels, reads bounded prediction rows and metric history, and cites exactly consumed versions/pages/rows in its result. Repeat through mounted, deferred-CI and dynamic sources with the same reader. Verify media reaches each supported provider's request, continuation survives compaction without retargeting, bounded pages/crops do not acquire entire large originals, and denied/unsupported/truncated reads cannot become false successful inspection. This is a verification proposal, not executed evidence.

## Settled boundaries

The spec owns the approved sources/selections/results. Native list/table defaults
are 50/max 200 under existing resource ceilings. Reader/provider calculations and
actual media support require implementation evidence, not another product matrix.
External MCP follows the standard as recorded in remaining-mechanics.md; raw API
mapping is excluded. No admission subsystem is required by the single-writer model.

## Concrete list, download and consume journey

Illustrative calls, with artifact_ref supplied by cards.list(kind=Artifact) or experiments.list_artifacts(run_id). The examples use proposed tool signatures and do not imply existing runnable exports.

```text
artifacts.list_files(card=artifact_ref, prefix="plots/")
  -> files=[{path:"plots/roc.png", size_bytes:..., sha256:...}], next_cursor=...
artifacts.download(card=artifact_ref, path="plots/roc.png",
                   destination="/work/review/roc.png")
  -> path="/work/review/roc.png", exact card/path, size_bytes, sha256
artifacts.open(source={workspace:{path:"/work/review/roc.png"}},
               selection={image:{}})
  -> typed image content + original exact Artifact/file reference
```

An Agent can alternatively call artifacts.open on the exact Artifact/file directly; the host acquires the bounded selected representation internally. Explicit download is useful when later fs.read/search/extract or local permitted analysis needs original bytes. A successful download does not itself mean the model has visually consumed an image. A table open returns actual bounded cells; for a downloaded CSV existing fs.extract plus evidence-view fs.read/search remain reusable. Full-file download may be refused for a huge artifact even when bounded open can inspect it.

## Experiment tracking storage proposal

Locked placement: Card registration and declared manifests stay with existing registration owners in PostgreSQL; bifrost.storage.objects remains the durable completed-object inventory; runtime tracking facts and history go through Scribe into Bifrost, and reads use Oracle. Original/derived file bytes stay in wyrd-storage object storage. No metric, parameter or hardware-history payload table in PostgreSQL. Existing Bifrost catalog/coordination infrastructure remains as owned in architecture/bifrost-design.md, not relocated into analytical data.

The four logical Bifrost tables and their responsibilities are approved. The complete column inventory and reused storage are maintained in [Experiment tracking tables](experiment-storage.md), including exact original-source relationships and the approved single-writer lifecycle. Do not create parallel table schemas here.

Bifrost built-in creation and physical layout use the canonical inventory/layout owner. Proposed experiment tables are tenant-local built-ins created by provisioning/startup, not one physical table per Run. Start with day-based time partitions on recorded/observed time and run/experiment pruning through the owning layout facilities; physical tuning needs measurements and is not a locked layout here.

The supported Run lifecycle uses one active writer and sequential resume. Preserve
parameter immutability, normal retry integrity and closed-Run refusal without a
separate multi-writer admission ledger. Analytical field schemas remain unchanged.
