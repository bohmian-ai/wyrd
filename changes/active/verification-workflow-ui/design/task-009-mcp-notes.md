# MCP discovery surface

Status: finalized — maintainer aligned with the complete design and requested TASK-009 in verification-workflow-ui.

## Problem

The research snapshot had 65 operations (30 reads), imposing unnecessary upfront
context in eager MCP hosts. Mirroring every HTTP change across all surfaces
also grows contracts without establishing a user need.

## Desired outcome

Agents discover Wyrd with a small context footprint, reach the right operation
efficiently, and complete verification and administration under existing
permissions.

## Constraints and non-goals

- Administration remains available through MCP on demand.
- Nothing has shipped. Replace the surface directly; no compatibility aliases,
  migration mechanism or release-transition planning.
- Preserve existing domain behavior, tenancy, authorization and audit.
- This remains design work; no production changes or live model runs performed.

## Proposed implementation

The maintainer agrees with the compact/on-demand direction: seven direct
investigation tools plus search, inspect, read and scoped write dispatch. Ten
read descriptors, eleven at most. Preserve all 65 existing operations, with 58
available on demand. Preserve the entire integrated TASK-008 catalog even if
its operation count has grown since that snapshot. See the [complete proposal](task-009-mcp-discovery.md).

Update authority and workflow documents so surface coverage follows actual
user/agent journeys. An HTTP change does not automatically require CLI commands,
MCP tools or SDK convenience methods. Keep first-class language support and
journey tests for every surface actually delivered. Explicit existing capability
promises must be reconciled rather than silently dropped.

## Evidence and rationale

[Research](task-009-mcp-research.md) supports progressive discovery and focused tools. The
exact eleven-tool selection and any Wyrd speed/accuracy improvement remain
unmeasured. The maintainer rejected the proposed live A/B comparison as overkill.
Keep focused real-server MCP journeys for discovery, invocation, administration
and permission refusals, plus compact catalog/schema assertions. No separate
agent evaluation harness or performance threshold is required.

## Decisions and alternatives

- Maintainer agrees with the proposed direction and requires administration on
  demand, no unshipped compatibility work, documentation changes ending blanket
  surface parity. The proposed live A/B evaluation is explicitly excluded.
- Generic write dispatch has coarser client approval than individually exposed
  tools; Wyrd permissions remain authoritative. Preserve this limitation plainly.
- Eleven tools is the initial candidate to evaluate, not a universal optimum.

## Standards conflicts

Revise AGENTS.md's projection-in-each-SDK rule, clarify read-operation availability
in agent-surfaces.md, update named MCP projections in wyrd-design.md, and prevent
spec/plan/review guidance from inferring unrequested surfaces. Keep tests on
surfaces that ship. Maintainer disposition: revise these rules. Authority files
have not yet been edited; carry the revisions into the later spec/plan.

## Open questions

None material. Rust layout, lookup mechanics and test organization remain
implementation-owned.

## Handoff

Finalized for TASK-009 in verification-workflow-ui. The maintainer explicitly
aligned with the decision-complete design and requested its task. No live A/B
evaluation, compatibility work or production implementation is included in this
planning turn.
