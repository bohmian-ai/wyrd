---
id: TASK-012
kind: implementation
status: proposed
spec: SPEC-bifrost-vortex-search-engine
spec_revision: 4
requirements: [REQ-001, REQ-002, REQ-003, REQ-004, REQ-005, REQ-006, REQ-007, REQ-009, REQ-012, REQ-013, REQ-015, REQ-016, REQ-017, REQ-018, REQ-022]
depends_on: [TASK-007, TASK-008, TASK-009]
---

# E4 and A3 discovery — Rank logs, custom records and spans across consumers

[Source and acceptance rules](../plan.md#source-and-acceptance) · [Approved contract](../spec.md) · [Design](../design/notes.md#one-engine-for-several-consumers)

**Deferred until [G](../plan.md#phase-2--integration-prerequisite-g).** Use the [integration rules](../plan.md#integration-proof) on the pinned merged base. No production edits before independent acceptance. Benchmark hold applies.

Deliver logs and custom sources in cases 1–2 first. Those cases release
the engine input for 013 independently of telemetry. For cases 3–4 add
003 candidates, 006 occurrence postings and 011 cases 1–2. Reuse the
same request, authorization, exchange and terminal delivery for spans.
[Agent storage and retrieval](../design/notes.md#agent-retrieval-and-storage-decisions)
defines the handoff. Exact ID activation is needed for 014, not ranking.

## From explicit sources to one complete response

Use 009's SQL bindings over 001 predicates, 008's integrated files and 007's reduction.
Extend the [shared surface owners](../plan.md#surface-owners) as one
delivery for `Bifrost.search`, `POST /v1/bifrost/search`, `wyrd search`
and MCP `bifrost.search`. Keep SQL and MCP `bifrost.query` intact.
Use [the discovery behavior](../design/engine.md#agreed-discovery-behavior).
Validate typed filters, ordered sources, match mode, total limit and
deadline before dispatch. Bind user text as data. No client fan-out.

Use Oracle's existing placement, exchange, grants and terminal.
Pin one authorized view through statistics, ranking and payload gathering.
Merge complete contributions before limiting across overlapping parts.
Local pruning must prove all winners and ties survive. Read only winning
payloads where possible, accounting separately for tie resolution.
Revalidate on delivery. No Artifact scope or inferred source defaults.

## From a captured message to a ranked span

Extend the explicit source selection through all its consumers with
`bifrost.traces.spans`. Use 011's canonical and reopened histories,
006's restricted occurrence matching and 007's distinct population
inside Oracle's exchange. Reuse A2 and 007 for local and global reduction.
Use [the field policy](../design/workloads.md#agreed-hybrid-indexing-policy)
and [agent scoring](../spec.md#req-017--agent-content-search). Separate
the authorized population from role and part-kind filters. Keep typed
identifiers on equality paths. No automatic trace grouping, new agent
SQL syntax, result-per-unique-message mode or dependency on T1 for ranking.

## Acceptance in order

1. **Find an original record (001–003, 005–007, 013, 016).** On every
   surface, send the same text through OTLP and custom bulk. Verify SQL
   phrase counts and ranked discovery for both including before sealing,
   mixed coverage and after compaction. Check any by default, all, phrase
   and literal with no literal score. Run 007's 9/2/0/9, late winner,
   duplicate row, tie, first-match excerpt and true extra-hit cases
   through actual distributed workers. Compare independent membership
   and scores and forced exact on the same view. Prove positive cold
   winner ranges and absent losing-body decodes when ordering permits.
2. **Reject incomplete or unauthorized delivery (001, 004, 006, 007,
   012, 015).** Omit sources, repeat one, include unsupported and forbidden
   sources, pass invalid modes, empty literal and a limit below source
   count. Observe stable errors before work. Warm authorized state then
   restrict it, add a foreign high scorer, use stale peer authority and
   revoke mid-delivery. Verify no influence or later disclosure. Lose a
   worker, exceed bytes by one and expire a deadline. Drive the actual encoded response to the existing
   byte ceiling, then one byte above it. Check the complete fitting
   response and a resource error without truncation above the limit.
   Verify cancellation,
   release, failed terminal and no successful partial result. Contrast
   successful empty groups with failures. Audit real waits and work.
3. **Find every matching call (001, 004–007, 016–018, 022).** Load one
   message in ten spans including three matching parts in one span across
   OTLP, bulk, files and live captures. Reconcile IDs and ordinals through
   each real discovery surface. Require ten hits, one contribution to
   rarity for that field, independent field scores and unchanged ranking
   on repartition and Forge rewrite. Force a hash collision. Verify
   role filters change eligible winners only. Require both a phrase and an all-terms
   request split across parts to miss. Put the same terms into one
   eligible part as a positive control.
   Test earliest part ties, literal ordering, binary ID ties, multi-field
   collapse before allocation and a later worker beating the local leader.
   Inspect field, recorded role, zero-based ordinals, excerpt and original
   SDK span. Compare to exhaustive authorized results, including raw SQL.
4. **Keep sensitive parts scoped (004, 009, 012, 013, 015, 017, 018).**
   Use both mappings from 011. With nested tool output and a hidden
   competing tenant, verify default input/output postings, no sensitive
   default hits and exact results on explicitly selected unindexed
   fields. Opt in and publish, prove actual posting reads and unchanged
   explicit results. Include system instructions, arguments and retrieved
   documents. Force scan to defeat activation while preserving answers.
   Compare filter-only versus ranked work. Revoke permission, drop a
   contribution and refuse exchange memory in independent runs. Fail
   without approximation, leaked evidence or unreleased reservations.

## Verification

Use the [integration proof and runner map](../plan.md#integration-proof). Record verified selectors, controls and revisions on the cases. New discovery has TDD `NOT_APPLICABLE`. Use SDK, server, Oracle distributed and MCP plus Python, TypeScript and CLI journeys. Repeat 009 SQL and existing query cancellation/terminal controls.

New source TDD `NOT_APPLICABLE`. Use all discovery journeys, OTLP, Oracle exchange and Forge rewrites. Preserve log/custom grouping and raw span delivery. Combine with 011 cases 3–4 for exact lookup activation before 014.
