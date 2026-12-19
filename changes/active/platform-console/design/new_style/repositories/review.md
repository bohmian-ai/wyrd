# Repository Card · C selected

[Interactive study](index.html) · [C](c.png) · [Earlier version](earlier.png) · [Dark](dark.png)

Switch versions to compare the selected
three-binding policy with an Active, unselected version. Expand a binding to
inspect activation and notification defaults. Expand a review execution to see
the review set, exact policy and Verifier. In Reviews, search the displayed
fixtures by PR number, commit prefix or Verifier.

| Product | Convention | Wyrd application |
| --- | --- | --- |
| [GitHub](https://docs.github.com/en/repositories/configuring-branches-and-merges-in-your-repository/managing-rulesets/managing-rulesets-for-a-repository) | Ruleset configuration and evaluation insights are separate. | Keep policy readable without activity. |
| [GitLab](https://docs.gitlab.com/user/project/merge_requests/approvals/rules/) | Project approval rules have a corresponding merge request widget. | Identify the policy used for each review. |
| [SonarQube](https://docs.sonarsource.com/sonarqube-server/user-guide/about-new-code) | Analysis distinguishes changed code from overall code. | Label the scope of each result explicitly. |
| [Codecov](https://docs.codecov.com/docs/commit-status) | Project and patch checks report distinct results on the same PR. | Keep one verdict per Verifier execution. |

C keeps a short execution preview below the approved binding
expansion. For long policies, keep Reviews directly accessible.

## Scope

Use the [Repository contract](../../../../../../architecture/wyrd-design.md#repository)
and [selection rules](../../../../../../architecture/wyrd-design.md#repository-selection).
The header distinguishes Card lifecycle from selection. Repository access,
provider readiness and permission to run a fresh review cannot be inferred
from either. The bindings use the [approved destination design](../../notes.md#binding-configuration--design-decision).
The Verifier names and results are illustrative.

The preview uses the [execution fields and review association](../../../../../../crates/wyrd/wyrd-server/wyrd-ui/packages/ui/src/lib/schemas.ts#L361)
across authorized versions of the same repository. The timestamp is recorded
time. Each row describes one execution, with no inferred PR-wide verdict,
merge decision or provider request. Keep generation IDs opaque even when
two reviews share a head SHA. Overview uses the bounded repository-filtered
execution page in [READ-3](../../../spec.md#persistence-and-read-limits).
The controls operate on local fixtures.
