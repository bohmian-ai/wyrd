# Shared Card detail layout

**C approved for the shared frame.** See it in the [Prompt](../prompts/index.html), [narrow Prompt](../prompts/narrow.png) and [Agent](../agents/index.html) studies. Each kind supplies its own approved body.

Keep the 48px identity row and 40px tab area visible while scrolling. Keep UID and registration date in Metadata when the tab row gets tight. Stack headings above content at narrow widths. Let wide tables, charts and source use the full content width. Keep the exact identity and actions shared. Each kind determines its own tabs and content.

## Existing behavior and scope

The [Card header](../../../../../../crates/wyrd/wyrd-server/wyrd-ui/app/components/cards/CardHeader.tsx) provides version choice, lifecycle, reference and UID copy and registration time. The [host](../../../../../../crates/wyrd/wyrd-server/wyrd-ui/app/routes/tenant-cards-detail.tsx#L129) chooses tabs by kind. The version picker switches the subject. Explicit  keeps the selected version current and shows the chosen counterpart. Follow the [Prompt read contract](../../../../../inactive/wyrd-ui-refresh/design/closeout-001-sql/cards/prompt.md) for exact referencing Agents, other relationships and deferred comparison. Prompt offers its first referencing Agent when present. No telemetry appears on these example overviews.

[Langfuse](https://langfuse.com/docs/prompt-management/features/prompt-version-control) and [MLflow](https://mlflow.org/docs/latest/prompts) both give version comparison an explicit entry point. Wyrd already owns that workflow. The proposed header measurements and section arrangement come from this study.
