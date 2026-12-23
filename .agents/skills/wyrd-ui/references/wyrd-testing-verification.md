# Wyrd UI testing and verification

Apply [verification scope](../../../../TESTING.md#which-lane-do-i-run).
Use focused `mise` selections for changed routes. Add `mise run ui:check`
when required or when it covers a gap. Use `mise run codegen:check` for
changed token or generated contract owners. Select identity journeys only
for affected identity behavior. Verify production entry against the real Rust
bundle when affected. Keep required journeys and read proofs. Prove shared
cache and cancellation semantics once and check route-specific wiring where
it differs.

Apply only the checks relevant to the behavior under review. Test pure state
and rendering in TypeScript. Use real browser journeys for affected session,
refusal, Back, cross-tab, deep link, streaming or cancellation behavior.
For navigation changes compare cold, in-flight and fresh behavior. Assert
returned data and network work together. For new or changed reads capture
statements at the server at two sizes, plus large-table EXPLAIN and applicable
pruning at the owner. Count sequential waves and prove that local actions add
no remote work. A fetch stub cannot prove database cost.

For affected visual changes compare the selected source and real page in both
themes at 1280 and 1440 and at the approved narrow breakpoint. Inspect
keyboard traversal, focus, clipping, scroll regions and browser errors.

For typography or palette changes verify loaded faces and computed colors
after fonts settle. For rail changes check the container separately from
the inset controls. When changing
the palette, regenerate from the UI directory with
`mise exec -- node brand/gen-theme.mjs` and run
`mise exec -- node --test brand/gen-theme.test.mjs`. Preserve the docs
site’s own reading faces. For SPA checks use password or SSO entry and
observable requests and page content. A legacy BFF or Router test can
establish only the behavior it observed before cutover.
