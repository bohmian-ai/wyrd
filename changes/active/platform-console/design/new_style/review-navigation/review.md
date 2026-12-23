# Multiple Verifiers on one pull request · C selected

[Interactive mock](index.html) · [C](c.png) · [Advisory](advisory.png) · [Dark](dark.png) · [Narrow](narrow.png)

Use C on desktop and B when the sidebar is hidden. This selection covers switching Verifiers within a review set.

The fictional Northstar PR expands the earlier support-api case to 12
members. The two sets have the same commit and different admission times,
causes and execution IDs. This is separate from the [one-member dev
fixture](../review-workflow/review.md). Select code-review and api-compatibility
to compare reviews that both found something. Switch back to see the previous
node or report. Select client-contracts to see an unfinished review.

The selected view reuses the shell sidebar for filtering and persistent
selection, leaving the entire workspace for one execution. At 1440 × 950 all
12 names are visible. When the sidebar is hidden the study falls back to B.

| Source | Convention used |
| --- | --- |
| [GitHub Checks](https://docs.github.com/en/pull-requests/reference/status-checks) | Keep individual check details and revision context together. |
| [GitLab Reports](https://docs.gitlab.com/user/project/merge_requests/reports/) | Give detailed findings a consistent place within a merge request. |
| [SonarQube monorepos](https://docs.sonarsource.com/sonarqube-server/project-administration/monorepos) | Identify independent results by name on the same PR. |
| [CodeRabbit pre-merge checks](https://docs.coderabbit.ai/pr-reviews/pre-merge-checks) | Distinguish advisory findings from enforced conditions. |

The navigation treatment is a Wyrd proposal. Preserve the [review set
contract](../../../../../inactive/verification-workflow-ui/spec.md#L272). Use the admitted
set and exact execution identities. Never reconstruct membership from the
commit. Keep the individual Verifier verdicts. The counts here describe
a complete visible set. For incomplete or paginated data, scope counts
and filtering to loaded members unless the server supplies totals. Fetch
details and report only for the selection. Keep [graph-first execution
inspection](../review-workflow/index.html#sweeps) and the approved findings-first
summary. The shortened example graph and report illustrate navigation only.
Production links must preserve the selected set, execution and result. The
mock keeps selections in page memory and does not perform server operations.

[Markup](index.html) · [Interaction](study.js) · [Styles](study.css)
