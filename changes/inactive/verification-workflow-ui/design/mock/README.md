# Verification workflow design mock

One self-contained preview of the Verify, execution, Verifier, Repository and Settings pages in a single Wyrd shell.
It brings together the original canvas designs (`../../references/original-canvas/`) and the agreed changes in
`../mock-brief.md`. The data is sample data and the server responses are simulated. It is not product code.

## Build and check

From the repository root:

```bash
env -u __MISE_SHIM mise exec -C changes/active/verification-workflow-ui/design/mock -- node build.mjs       # writes dist/
env -u __MISE_SHIM mise exec -C changes/active/verification-workflow-ui/design/mock -- node selfcheck.mjs   # real-browser checks
env -u __MISE_SHIM mise exec -C changes/active/verification-workflow-ui/design/mock -- node selfcheck.mjs --shots   # screenshots only
```

`build.mjs` borrows Vite and Svelte from `crates/wyrd/wyrd-server/wyrd-ui/node_modules`, and Shiki 4.3.0 from
`docs/node_modules` (the docs site's declared dependency). The only local dependency is Dagre (`package.json`). The self-check serves the repository root on an ephemeral port and drives `dist/` with the
Playwright that wyrd-ui already installs. It fails on any page error, script dialog, or request outside
`design/mock/`. Screenshots go to a fresh `$TMPDIR/wyrd-verification-mock-*` directory and never enter the source tree.

Preview (served by the existing repository-root server): `http://127.0.0.1:8767/changes/active/verification-workflow-ui/design/mock/dist/`

## Routes

| Hash | Page |
|---|---|
| `#/verify?<facet>=<value>&range&t0&t1&group` | Verify discovery: WHERE, zoom, range, Live, two charts, Group by, facets, list |
| `#/x/<execution>?sel&tab&inst&out&trace&cite&back` | Execution page: header, graph, inspector |
| `#/x/<execution>?sel=report:&finding=<id>&back` | Code review report in the same inspector; `finding` names the open finding |
| `#/x/<execution>?sel=step:<id>&tab=value&inst&ret=<finding>` | A step's completed value; `ret` shows "Back to finding" |
| `#/repositories?q&show` | Repositories: its own navigation item, not under Cards; the breadcrumb returns to the same search and Show filter |
| `#/repositories/<card>?v&tab=toml&reviews=all` | Repository Card detail and verification activity |
| `#/repositories/<card>/pulls/<pr>?set=<review set>` | Pull request review sets; the plain link follows the latest set, `set` pins one |
| `#/repositories/github/<repository_id>` | Repository with access but no Card |
| `#/cards/verifiers/<name@version>?tab=yaml` | Exact Verifier definition, opened from executions and bindings; there is no Verifier list |
| `#/settings/github` | GitHub connection |

Cards, Home, Observe, Query and Changes are inert placeholders in the navigation. Cards already has its own UI, which
this preview does not reproduce.

The **Examples** menu in the preview strip opens every sample. The samples are the session judgment `exe-6c19e5f0`,
the approval wait `exe-4d1e9a07`, the pull request run `exe-7f3a91c2`, the ordinary run `exe-7c1e02a4` and the drift
window `exe-d1f7a00e`.

## Code review report (proposed)

This extension follows `../task-008-code-review-proposal.md`. Pull request #57 on `refund-worker` lists its review sets.
Proposed presentation changes, within the existing Wyrd tokens:

- **Light code surfaces.** In light mode every code block (source excerpts, current and suggested lines, raw JSON,
  step values and output previews) sits on `--surface` with `--text` ink. `brand/DESIGN.md` currently keeps code
  blocks dark in both modes, so this is a proposed deviation. Dark mode is unchanged.
- **Syntax highlighting.** `src/highlight.js` is the one owner and `src/Code.svelte` the one block every code
  surface uses. It builds one synchronous Shiki highlighter on first use (`shiki/core`, JavaScript regex engine, no
  WASM, no fetch) with a fixed grammar set: Python, TypeScript, TSX, Rust, SQL, JSON, YAML, TOML and Markdown.
  JavaScript and JSX are tokenized with the TypeScript and TSX grammars. The language comes from metadata, never from
  content: a source excerpt and its current and suggested lines use the anchor's path extension (`.py`, `.ts`,
  `.tsx`, `.js`, `.rs`, `.sql`, …); step values, JSON outputs and the raw report are JSON; a file output uses its name;
  Verifier and Card definitions are YAML and declarations TOML; a Markdown fence uses its info word. Anything else
  (`policy.txt`, an unknown extension or fence) stays plain text. Excerpts and suggestions carry a visible language
  tag. Tokens are Svelte text in role-classed spans (Markdown fences are rebuilt with `textContent`), so source never
  becomes markup. Each line's token text must equal the source line; otherwise, or if a grammar throws, the block
  falls back to plain lines. Ligatures are off in code so `<=` stays two characters. Roles follow `brand/DESIGN.md`:
  keywords `--code-keyword`, strings `--code-string`, numbers, constants and function names `--code-number`, comments
  (italic) and punctuation `--code-muted`. Dark mode uses those tokens as they are. Light mode deepens the same hues
  toward `--text` so every token holds 4.5:1 on white and on anchored lines, which use `--declare-soft` in light mode.
  No sample is TypeScript, Rust or SQL; those grammars are reachable only by path. An excerpt is tokenized from its
  first shown line, so a construct opened above the cut can colour wrongly.
- **Severity.** Each severity keeps its glyph and word and has its own hue: critical ■ red, high ▲ orange, medium ◆
  gold, low ○ slate. All four share one badge treatment (2px outline, `--surface` fill, same weight); the hue colours
  word, glyph and outline. The hues are dedicated `--sev-*` tokens declared in `src/app.css`, independent of the status
  and verdict tokens (light `#B91C1C` `#C2410C` `#A16207` `#475569`, dark `#F87171` `#FB923C` `#FACC15` `#94A3B8`).
  The `--surface` fill keeps each label at 4.5:1 or better on every row, open-summary and hover field in both modes.
  Severity describes a finding and is never the verdict. `exe-c0de5703` has one finding of each severity, including
  critical F4.
Each settled member row has an **Open review report** link, and the page fetches no details for it. The link opens the
execution page with the report selected in the same inspector. Back returns to the pull request with its pinned set.

`code-review@1.0.0` has five steps:

1. `pr` extracts the canonical `pull_request` output `{format, pr, review, changes, context}`.
2. Eight find-only `sweep` items propose candidates.
3. `critic` validates each candidate against the retained evidence.
4. `consensus` keeps candidates found by at least 3 distinct sweeps and not refuted by the critic.
5. `report` returns one `code_review` v1 value.

The `acceptable-review` requirement reads that value.

The report view shows:

- Summary, per-severity counts and coverage, with limitations when present.
- Expandable findings. Each header shows severity, id, title, first location and confidence.
- Each finding opens to its explanation, locations, evidence and remediation.
- A code excerpt for each anchor, cut from the retained extraction text.
- The replacement as an **Unapplied suggestion** next to the current lines.
- A per-finding trail to the sweep items, critic and consensus values.
- **In the GitHub review**: what delivery writes from this finding. A finding anchored on a changed line of the
  head-side diff becomes an inline PR comment, carrying its suggested replacement as an applicable GitHub suggestion.
  Other valid findings stay in the Check summary, and an anchor that does not resolve is named there. This line
  describes report content, not a per-comment receipt.
- **Your feedback** (proposed for TASK-008): see below.
- Rejected candidates and the raw value.

A side card shows the reviewed commit. A separate **GitHub delivery** card shows the recorded status, reason and
anchor problems. It has no reply, resolve, apply, post or re-run controls and claims no per-comment receipts. Graph,
Step value and All outputs stay reachable. The **Details read** preview control simulates loading, refused and
unavailable details.

### Finding feedback (simulated)

Each finding ends with **Your feedback**. A reader picks one assessment (**Correct**, **Incorrect** or **Not
actionable**), can add a note, and submits. Submitting without a choice shows an error and moves focus to the choices.
After a simulated round trip, the saved state shows the assessment, the escaped note and the exact target
(`exe-c0de5703 · steps.report.output · F1`), and focus moves to it. **Change feedback** reopens the form. Saved
feedback stays visible when the finding is reopened by link, by Back, or by navigating away and returning.

Feedback is keyed by execution, report producer (step and item) and finding id. Feedback on F1 of `exe-c0de5703`
does not appear on F2, or on F1 of `exe-c0de5702`. It never changes the report, verdict, counts or delivery, and it
is not sent to GitHub. There are no threads, replies or resolutions.

With the preview **Viewer** role, saved feedback is read-only and there is no form. The preview roles do not decide
which product scope will be allowed to give feedback.

**Limits:** feedback lives only in the page's mock store. Nothing goes to a server, nothing persists, and a reload
clears it. The preview strip and each feedback block say so. The mock defines no server schema for feedback.

**All retained outputs** lists completed step values separately from named publications. Its count distinguishes
the two, so a report with no publications does not appear to have zero retained output.

| Example | State |
|---|---|
| `exe-c0de5703` (rs-57-3, latest) | Four findings, critical F4 to low F3; verdict failed; delivered with F3 `anchor_path_unknown` |
| `exe-c0de5702` (rs-57-2) | Incomplete coverage with limitations; inconclusive; delivery failed `github_unavailable` |
| `exe-c0de5701` (rs-57-1) | Clean: no findings, complete coverage; an empty report is not a verdict |
| `exe-c0de5801` (#58 rs-58-1) | Malformed: `anchor_commit_invalid`; shown as unusable with a raw-value link |
| `exe-c0de5802` (rs-58-2) | Ambiguous: two steps return `code_review`; neither is chosen. A fresh review requested in Wyrd |
| `exe-c0de5803` (rs-58-3) | Report step value uncaptured: "no captured value is available" |
| `…?finding=F4` | Critical finding open, with the feedback form (Examples menu) |
| `…?finding=F9` | Unknown finding: shown as missing, no other finding opened |

## Limitations

- The Verify list keeps every original column, including Service, at readable widths (1184px minimum). Narrower
  results panels scroll the table sideways, and the footer says so. At 1440px, Status, Failed and Verdict stay pinned
  on the right, so Service and Repo · PR sit beneath them until you scroll. Below 900px nothing is pinned and the
  whole row scrolls.
- No quick-view drawer. A Verify row opens the execution page, and Back restores the exact Verify state.
- Simulated decisions, cancellations, connection changes and live events last only until the page reloads.
- A wide graph (the pull request run) fits at about 72% on a 1440px screen. Use zoom or 100% to read it closer.
- Code review: `selectReport` and `resolveAnchor` in `src/codereview.js` simulate the server's report selection and
  anchor placement; the UI only slices the referenced lines. Placement uses head-side file text and context spans
  only. It does not model base-side, rename or hunk-only rules, so it is not a full copy of the server's rules.
  `githubPlacement` follows `presentation.rs` `render_findings` for these samples only.
- The sample pipeline (sweep count, critic, consensus rule) is example-authored Verifier content, not a product
  feature. The extraction holds one changed file and one abridged context span.
- On a phone, the pull request member table scrolls sideways, and the **Open review report** column sits beyond the
  Verdict column.
- Older samples still say a set was "rerequested on GitHub" (`rs-482-3`, Repository activity). The code review samples
  use a Wyrd fresh review instead.
- Nothing here verifies production behaviour.
- The user approved this centralized UI. The mock makes no claim about backend behaviour or production implementation approval.
