# Audit Card detail

Route: /t/:tenant/cards/detail?kind=Audit&name=...&version=...&uid=...
Status: generic page scope agreed; dedicated Audit Card UX deferred.

The maintainer approved keeping Audit Cards visible in the inventory/kind filter
and retaining their existing generic metadata, Relationships, Files and YAML
page. No dedicated Audit Card dashboard, investigation workflow or replay UI is
added by this SQL closeout. This does not affect the platform audit log or its UI.

Use the generic existing exact cards.get_by_ref read, shared by header/facts/
YAML/outbound refs, followed by one cards.related inbound opaque-cursor page
(50 rows). Overview: two UI operations/two waves; no Bifrost or per-related-Card
reads. Files adds cards.list_artifacts only when selected and content only on
explicit open/download. Shared highest-SemVer cursor chooser loads on demand;
no new Versions tab. Preserve permissions, denied/missing-root gating and the
common SvelteKit navigation/hover policy. Test generic machinery at its owner;
caller coverage protects tab reads and fixed counts at 1/50 related rows.
Implementation and verification pending; no runtime SQL/EXPLAIN proof here.

Architecture/wyrd-design.md Audit defines an immutable investigation case file,
separate from system audit logging. Generic route evidence is the same inspected
cards/detail/+page.server.ts fallback, +page.svelte and shared Card loaders used
by Trigger/Operator. No dedicated Audit runtime capabilities were audited.

## Service reference clarification — agreed

Trigger and Operator are peer Cards, not Service components. Service components
are Agent, Prompt, Model and Mcp. Existing binding/failure-action references and
relationship graph nodes may navigate to the referenced generic Card definition;
this does not add them to a Service component list or introduce runtime UX.
