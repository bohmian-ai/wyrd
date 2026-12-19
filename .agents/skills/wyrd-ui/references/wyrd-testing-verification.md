# Wyrd UI testing and verification

Use the task's acceptance criteria. Reuse or extend tests as each behavior
is implemented. Run focused selections through mise and the affected `mise run ui:check` lane. Run
`mise run codegen:check` for changed token or generated contract owners.
Use `mise run test:identity:journey:suite` and `mise run test:identity:ui`
for the applicable identity journeys. Verify production entry against
the real Rust bundle. Consult TESTING.md and mise.toml for current selectors.

Test pure state and rendering in TypeScript. Use real browser journeys
against the server for session selection, refusal, Back, cross-tab changes,
deep links, streaming and cancellation. Compare cold, in-flight and fresh
navigation. Assert returned data and network work together. A fetch stub
cannot prove database cost. Capture statements at the server at two sizes,
plus large-table EXPLAIN and pruning at the owner. Count sequential waves
and prove that local actions add no remote work.

For visual changes compare the selected source and real page in both
themes at 1280 and 1440 and at the approved narrow breakpoint. Inspect
keyboard traversal, focus, clipping, scroll regions and browser errors.

Verify actual loaded faces and computed colors after fonts settle. Check
the rail container separately from the inset controls. When changing
the palette, regenerate from the UI directory with
`mise exec -- node brand/gen-theme.mjs` and run
`mise exec -- node --test brand/gen-theme.test.mjs`. Preserve the docs
site’s own reading faces. For SPA checks use password or SSO entry and
observable requests and page content. A legacy BFF or Router test can
establish only the behavior it observed before cutover.
