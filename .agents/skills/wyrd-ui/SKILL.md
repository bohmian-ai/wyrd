---
name: wyrd-ui
description: Use when building, editing, debugging or styling the Wyrd React SPA, TanStack Router and Query flows, visual tokens, components and browser journeys in crates/wyrd/wyrd-server/wyrd-ui.
---

# Wyrd UI

Read the approved specification and assigned design references, then
[the visual system](../../../crates/wyrd/wyrd-server/wyrd-ui/brand/DESIGN.md).
Use the [working map](references/wyrd-working-map.md) to find the owner.
During migration existing code describes the starting point. The approved
packet defines the target. Use with `wyrd-implement` for implementation.

## Matching an approved mock

Use the [study assignments](../../../changes/active/platform-console/design/delivery-sequence.md#coverage-within-the-six-assignments)
to find the approved page, then read its source, screenshots and interaction notes.
Use the [type and color decisions](../../../changes/active/platform-console/design/new_style/review.md#type-and-color)
for the shared shell. The earlier product renders and marketing art are
outside the console contract.
For the console rebuild use the [selected references](../../../changes/active/platform-console/design/new_style/references.md#selected-designs).
Use the kind-specific study over the generic frame. Preserve hierarchy,
actions, legends, column order, narrow behavior, empty and failure states.
Mock data and demo switches do not authorize features. Compare the real
route at matching widths in both modes and report remaining differences.

## Product boundary

Follow [React ownership](references/wyrd-react-architecture.md). Keep the
browser focused on presentation and navigation. Use the existing server
owner and typed contracts. Every read must fit its approved interaction
budget. Keep shared components internal and reuse the existing primitives
and token generator. Never change generated artifacts by hand.

## Frontend rules

Use strict TypeScript and narrow unknown inputs at the boundary. Derive
presentation during render. Reserve effects for synchronization with
external systems. Preserve accessible names, keyboard navigation, visible
focus and readable tables. Distinguish loading, empty, partial, refused
and unavailable outcomes. Keep earlier successful sections on partial failure.

## Verification

Follow [testing and verification](references/wyrd-testing-verification.md).
Report the visible outcome, changed route, actual evidence, unverified
cases and differences from the approved design.
