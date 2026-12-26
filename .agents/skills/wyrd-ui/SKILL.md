---
name: wyrd-ui
description: Build, debug or style Wyrd React routes, queries, components, visual tokens and browser journeys in the server SPA.
---

# Wyrd UI

Use with [implementation](../wyrd-implement/SKILL.md). Start with the
interaction the user needs and the approved outcome. Trace the route,
query, server and existing component through the [working map](references/wyrd-working-map.md).
Check the [visual system](../../../crates/wyrd/wyrd-server/wyrd-ui/brand/DESIGN.md)
for visual changes.

Keep durable behavior on the server. Follow [React ownership](references/wyrd-react-architecture.md).
Reuse the typed contracts, shared primitives and token generator. Preserve
read budgets. Derive presentation during render and reserve effects for
external synchronization. Use strict TypeScript and narrow unknown inputs.
Keep shared components internal. Regenerate artifacts at their source.

Preserve accessible names, keyboard navigation, focus and readable tables.
Distinguish loading, empty, partial, refused and unavailable states. Keep
successful sections visible on partial failure.

## Matching an approved mock

For console migration work, use [study coverage](../../../changes/active/platform-console/design/delivery-sequence.md#study-coverage),
[shared styling](../../../changes/active/platform-console/design/new_style/review.md#type-and-color)
and [selected designs](../../../changes/active/platform-console/design/new_style/references.md#selected-designs).
Follow the assigned page's source, screenshots and interactions over a
generic frame or earlier marketing art. Preserve hierarchy, actions,
legends, column order and narrow behavior. Mock data grants no new features.

## Verification

Use [focused verification](references/wyrd-testing-verification.md) for the
changed interaction. Check shared logic once and real browser behavior where
it matters. Compare affected visuals at matching widths in both themes.
Report the visible result, evidence, remaining differences and gaps.
