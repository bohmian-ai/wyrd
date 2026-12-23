# Model detail

Route: /t/:tenant/cards/detail?kind=Model&name=...&version=...&uid=...
Status: page read contract agreed; implementation and verification pending.
No production changes or new runtime/plan proof from this inspection.

## Live views, sources and reads

| View | Current source/read | Initial assessment |
|---|---|---|
| Framework/task, declared input/output signature | One shared exact Model Card | Useful declaration; no runtime query needed |
| Artifact files | One cards.list_artifacts for exact Model | Useful existing file owner; no per-Artifact Card get |
| Telemetry attributed to this Card | Packed three-source UNION over spans/logs/metric points, subject_card_uid = exact Model | Generic record counts and mixed-span p95 do not establish model quality/inference performance |
| Drift score plots | results joined to execution_outputs, 30d, subject_card_uid = exact Model, at most 30 produced outputs | Potentially useful distribution-shift evidence, but current selection/query needs review |
| Verifier labels | Declared refs then cards.list UID-filter hydration | Reuse exact cards.lookup if this display remains |
| Relationships | Returned refs plus one inbound cards.related page | Existing indexed, paginated owner |
| Version choices/Versions table | Shared version list | Apply agreed highest-SemVer cursor pages |
| YAML/metadata | Exact returned Model Card | Reuse |

Model is an exact versioned artifact/interface declaration. It may be trained,
stored or evaluated without being deployed as an inference service. Do not add
Service RED charts or assume every attributed span is a prediction.
The signature diagram is a declaration visualization from the Card, not another
chart query or inferred execution graph.

## Existing registry reads to reuse

```ts
{ op: 'cards.get_by_ref', card_ref: exactModelRef }
{ op: 'cards.list_artifacts', card_ref: exactModelRef }
{
  op: 'cards.related', card_ref: exactModelRef,
  direction: 'inbound', cursor: inboundCursor ?? null
}
```

Reuse exact readCard sharing across header/facts/declaration/YAML. Model's live
Overview displays files, so its manifest read is purposeful there; do not claim
it is only a Files tab dependency. Other references come from server-derived
outbound_refs. Relationship pagination remains the existing 50-row server cursor
and readable scopes. No raw frontend Postgres/Bifrost replacement for these
already-owned registry/file operations. Model uses Overview/Versions/YAML tabs.

## Agreed removal of generic telemetry tiles

The current Telemetry attributed to this Card panel displays span count, span
p95/errors, log count and metric-point count over six hours. It uses one tagged
UNION statement scanning three different tables and a decoder. Source parameters
are range start/end and this exact Model UID.

Approved by the maintainer ("Agree"): delete that panel/read instead of
splitting the packed read into
three automatic requests. These counts do not answer accuracy, inference
latency or drift questions without an operation/measurement definition.
Keep an Observe investigation link using existing subject_card_uid and the
same resolved time range. No eager telemetry query is needed to build that link.
This is explicitly approved for Model, separately from the Service decision.

## Agreed verification link instead of duplicate drift plots

The plot's question is meaningful when a Drift Verifier is configured, but its
scores/thresholds/verdicts are verification outputs. The existing Verify and
execution-detail pages own those results and the selected requirement's drift
history. Approved by the maintainer ("Agree"): remove the duplicate Model
drift plots/read and link to
ordinary Verify for this exact Model:

```ts
const search = new URLSearchParams({
  from: driftWindow.from,
  to: driftWindow.to,
  where: JSON.stringify([
    { column: 'subject_card_uid', value: modelUid }
  ])
});
const href = `${base}/verify?${search}`;
```

Use the existing resolved drift investigation range (currently 30d), not an
unrelated default that hides daily/weekly runs. This is exact Model subject
attribution; the Service chart's across-version service_name rule does not
replace Model identity. The destination shows its ordinary execution population
under those filters; do not imply an unsupported drift-only filter or compute
Model-wide verdicts. Opening a selected result uses its existing requirement
and drift-history inspection. The real link supports hover preloading; no
result/label query is needed to render it.

Keep declaration/signature/artifacts/relationships on Model. Do not create a
new Model Charts tab or scan raw drift observations as a substitute. Model no longer needs readDrift/nameVerifiers/readSubjectTelemetry calls. Data still
uses shared drift helpers and must be inspected before removing the final owner.
This display/read simplification is approved; production deletion and
verification remain pending.

## Agreed registry/file read set

Approved by the maintainer ("Agree"): keep the three existing operations
shown above: one shared exact Model Card,
one exact Model file-manifest read and one 50-row inbound related page. Header,
framework/task/signature, metadata and YAML reuse the exact Card. Artifact files
are shown on Model Overview, so its manifest read stays there; file contents
remain on selected download/open only. Outbound references come from the Card.
No per-file or per-related-Card hydration and no Bifrost/verification-result read.

Use the agreed shared SemVer-descending 50-row cursor pages for chooser/Versions
tab only. Keep existing registry/relationship/File permissions and identity
checks. A missing/unreadable Model stops dependent reads. Related keyset order
remains kind/name/version/UID as in its existing owner. Do not create a Model
Charts tab or a new runtime-results API. Common header navigation uses real
links and existing authenticated SvelteKit loads/preload reuse.

Overview budget: three UI operations/two waves (exact Model, then file manifest
and related page concurrently). Version choices add one page on open. YAML uses
only the exact Card. Observe/Verify links trigger their own destination budgets
on intentional hover/navigation. Registry internal statements remain captured
at their owning APIs, not equated to these operation counts.

Use existing registry/File/related owner tests rather than re-proving dependency
mechanics in this caller. Model tests protect declaration/signature/files,
no removed telemetry/drift reads, 1/50 file/ref row budgets, permissions, cursor
navigation and hover reuse. No new test harness or benchmark. The full Model read contract is agreed; implementation and verification
remain pending.

Sources inspected: subject-host.ts loadSubjectSections; overview.ts
readSubjectTelemetry/driftQuery/readDrift/nameVerifiers; cards/detail
SubjectOverview.svelte and Model route branch; Model schema/owner architecture.
UI paths are under crates/wyrd/wyrd-server/wyrd-ui. Data still uses the shared
drift helpers and has a different baseline-reader population; inspect it
separately before deleting shared code.
