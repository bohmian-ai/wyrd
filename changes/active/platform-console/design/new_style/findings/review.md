# Finding navigation · C selected

[Interactive mock](index.html) · [C](c.png) · [High only](high.png) · [Dark](dark.png) · [Narrow](narrow.png)

Select High to compare four findings across four files, then use the arrows
to move through just those matches. Search by file, title or ID. Switch
layouts with the same selection. In the narrow layout, Findings returns to
the list. Feedback in the study is local and clears on reload.

The maintainer selected C. Reuse the existing Verifier sidebar. Group findings inside
Report by their first recorded location, with the full path in each heading.
Keep every location and evidence anchor in detail. Findings with no location
must remain accessible in a separate group. Count a multi-location finding
once. Keep the feedback form under the suggested change. On narrow screens
switch between the list and reader. Keep active severity and search across
selections. A direct link to an unknown finding stays missing.

## Product references

- [Greptile](https://www.greptile.com/changelog) links severity-sorted findings to individual comments and offers code tours. A tests the severity-first approach.
- [Linear Reviews](https://linear.app/docs/reviews) groups related changes in Guides, pairing explanations with relevant diffs. C uses the explanation and source that the Verifier supplied.
- [GitHub](https://docs.github.com/en/pull-requests/how-tos/review-pull-requests/reviewing-proposed-changes-in-a-pull-request) supports file filtering and tree navigation. B tests path-first selection.
- [GitLab](https://docs.gitlab.com/user/project/merge_requests/reports/) shows code quality findings with path and line references. Preserve both.
- [SonarQube](https://docs.sonarsource.com/sonarqube-cloud/managing-your-projects/issues/retrieving) separates issue filtering and result inspection.
- [CodeRabbit](https://www.coderabbit.ai/blog/coderabbit-review-reads-a-pr-how-author-would-explain-it) supports severity filters and contextual navigation.

The 24 findings across eight files are fictional and scoped to api-compatibility
in set E8C2. They stress the [approved Verifier navigator](../review-navigation/review.md).
The [report contract](../../../../../../crates/wyrd-spec/src/verification/report.rs#L114)
supplies severity, confidence, locations and optional remediation. The
[reader specification](../../../../../inactive/verification-workflow-ui/spec.md#L551)
governs source availability, feedback permissions, raw output and deep links.
Filter the selected report locally. Fetch feedback only for the selected
finding. Do not infer a risk score, generate a guided review or post changes.
This study focuses on navigation. See the [execution study](../review-workflow/review.md)
for retained source limitations and delivery. No new runtime operations.

[Markup](index.html) · [Interaction](study.js) · [Styles](study.css) · [Fixture](data.js) · [Syntax highlighting](highlight.mjs)
