# Repository detail from Review

[Interactive mock](index.html) · [C](c.png) · [Expanded](expanded.png) · [Earlier version](earlier.png) · [Dark](dark.png) · [Narrow](narrow.png) · [Styles](study.css) · [Interaction](study.js)

**C · Review context approved.** Reuse the [Repository Card](../repositories/review.md) frame, version chooser, bindings and execution rows. The Review route keeps its own sidebar and return path to the filtered directory. Registry keeps its approved policy-first overview. Each route has a predictable order even when opened directly.

[GitHub](https://docs.github.com/en/repositories/configuring-branches-and-merges-in-your-repository/managing-rulesets/managing-rulesets-for-a-repository) separates rulesets from evaluation insights. [Greptile](https://www.greptile.com/changelog) connects an inbox to PR investigation. [CodeRabbit](https://docs.coderabbit.ai/management) distinguishes repository administration and analytics. [Linear](https://linear.app/docs/reviews) lets reviewers see repository context and failed checks in the list. The arrangement and Verifier semantics are Wyrd design choices.

Try expanding #482. The execution completed and its API compatibility requirement failed. Other Verifiers have independent verdicts. Open the earlier version and check that the bindings change while recorded policy versions remain intact. An Active version can be unselected under the [selection rules](../../../../../../architecture/wyrd-design.md#repository-selection).

The [current route](../../../../../../crates/wyrd/wyrd-server/wyrd-ui/app/routes/tenant-repository-detail.tsx) gates activity on Card access, lists up to 25 executions over 30 days, and resolves Verifier labels in bulk. Use that window instead of the older study's 24-hour label. The preview and Reviews share one bounded result. Preserve independent activity refusal, full navigation to Verify, execution and pinned PR, and declaration access in the rebuild. Use the typed execution read and Bifrost evidence. No per-row detail reads.

The offline mock uses eight fictional executions. Filtering is local. The #482 link illustrates the separate many-Verifier study, which has a larger fixture than this three-binding example. The interaction focuses on layout and does not simulate every navigation or permission state.
