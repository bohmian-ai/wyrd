---
title: Agent tools
description: Built-in tools a Verifier's Agent can call and the permissions each call needs.
pillar: wyrd
section: Reference
order: 3
---

A Verifier's Agent calls server built-in tools, named in its `tool_names` or selected as a catalog in its `tool_sources`. There is no fetch tool and no network access.

`tool_sources: [{kind: wyrd}]` selects every built-in tool except `publish`; add `only: [<tool>, ...]` to select exact tools, which is the only way a source selects `publish`. The Agent's tools are the union of `tool_names` and `tool_sources`, each tool once. Selecting a tool grants nothing: every call still needs `tool:invoke` and the tool's resource permission. In Python a source is `ToolSource.wyrd()`; in Rust `ToolSource::Wyrd`; in TypeScript and YAML the mapping itself.

## Built-in tools

| Tool | Does | Resource permission |
| --- | --- | --- |
| `cards.list` | Lists Card summaries by kind, name, space, or metadata | `cards:read` |
| `cards.get` | Reads one Card by exact kind, name, version, and space, or by kind and UID | `cards:read` |
| `bifrost.list_tables` | Lists tables | `bifrost_table:read` |
| `bifrost.describe_table` | Reads one table's schema | `bifrost_table:read` |
| `bifrost.query` | Runs one read-only SQL query | `bifrost_query:read` on every table it reads |
| `fs.list` | Lists workspace files with their `sources` and whether each has an `evidence` view | Workspace only |
| `fs.read` | Reads a UTF-8 workspace file's actual lines, with `lines` locators and a resumable `next`; with `view: evidence`, the original evidence the file holds instead ([evidence view](#evidence-view)) | Workspace only |
| `fs.search` | Finds matching lines: literal and case-insensitive by default, or `regex`, `case_sensitive`, a `path` file or directory scope, and a filename `glob`; with `view: evidence`, matches in the original evidence instead ([evidence view](#evidence-view)) | Workspace only |
| `fs.extract` | Extracts one supported `/inputs` document to a new `/work` `output_path` as extraction JSON, and says whether the output has an `evidence` view | Workspace only |
| `fs.write` | Creates or replaces one UTF-8 file under `/work`, creating its parent directories, and returns `path` and `bytes` | Workspace only |
| `code.run` | Runs sandboxed Python against the workspace, which can call the Agent's other declared tools except `fs.write` and `publish` | Workspace only; each call from Python needs that tool's grants |
| `publish` | Retains one `/work` file or directory, or one JSON value, under a logical `name` for the steps that read this step's publications; returns `{name, kind}` | Step Agents only |
| `experiments.search_runs` | Finds Experiment Runs by status, labels, parameters, metrics, Cards, and source, latest finished first; same query and result as the MCP tool | `cards:read` |
| `experiments.list_artifacts` | Pages the exact Artifact Cards a Run recorded as outputs, by logical `path` | `cards:read` |
| `artifacts.list_files` | Pages an exact Artifact's stored files in path order, each with `path`, `size_bytes`, `sha256`, `format`, and the `read_kinds` `artifacts.open` can select, without reading a byte | `cards:read` on the Artifact |
| `artifacts.download` | Copies one Artifact file to a new `/work` `destination` as its verified original and returns `path`, the exact `card`, `artifact_path`, `size_bytes`, and `sha256` | `cards:read` on the Artifact; counts against `/work` |
| `artifacts.open` | Opens a bounded selection of an Artifact file, a workspace file, or an `external` file a registered MCP tool returned to this step: `image` (PNG, JPEG, GIF, TIFF, or a rendered PDF page; optional `crop`, and `page` for a GIF frame, TIFF page, or PDF page), `table` (CSV or XLSX; optional `sheet` for XLSX, `columns`, `limit`, or a `cursor`), `text` (lines of text, Markdown, HTML, or CSV, or the extracted units of PDF, DOCX, XLSX, or PPTX; optional `page` for PDF or PPTX, `start`, `limit`, or a `cursor`), or `auto`, the file's first `read_kinds` value; image pixels reach the model as an image, and the result names the source's `sha256`, its exact Artifact `original` while the bytes are one, the `external` server, tool, and resource for an external file, `next_cursor`, and `limitations` | `cards:read` on an Artifact source or original |

Arguments are capped by `WYRD_VERIFICATION_TOOL_ARGUMENT_MAX_KIB`, results by `WYRD_VERIFICATION_TOOL_RESULT_MAX_KIB`, and one Agent step or check, across its retries, makes at most `WYRD_VERIFICATION_AGENT_TOOL_MAX_CALLS` calls, direct and from Python together ([limits](/reference/verification-runtime-limits/)).

Each call is recorded in `tool_calls` in the execution's details (`Execution.details`, or `verification.get_execution_details` over MCP): on the step for a step Agent, on the requirement for a check Agent. A record has `tool`, `arguments`, `recipient`, `output_sha256` (absent when nothing was returned), `returned_bytes`, and `error` (present when the call failed). `recipient` is `model` for a call the model made and `code` for a call a `code.run` program made; a record written before `recipient` existed reads as `model`. A requirement written before check records existed has no `tool_calls`.

## Evidence view

`fs.read` and `fs.search` take `view`: `file`, the default, or `evidence`. In `file` view they serve a file's own lines and refuse or skip binary files. In `evidence` view they serve the original evidence a file holds, as units. Each unit has its `text`, its original `source` citation, and a `reference`:

| File | Units |
| --- | --- |
| An `/inputs` text, Markdown, HTML, CSV, or JSON file, or one with no declared format, from exactly one original input | Its lines, or its JSON values by `json_pointer`; a value selected from a larger input keeps its pointer in that input |
| An `/inputs` file derived from one input at no known coordinate | The same units, each citing the whole source |
| An `/inputs` image, archive, or other file with no located text | One whole-source unit |
| An `/inputs` PDF, DOCX, XLSX, or PPTX | None until `fs.extract` writes an output |
| An unchanged `fs.extract` output of one input | The original document's pages, slides, lines, or values, cited where they sit in the original when that input is original and declared its format, otherwise citing the whole source |
| Any other file, including scratch, a file from several inputs, and an extraction output changed after it was written | None: `fs.read` refuses it with rule `evidence_view`, and `fs.search` counts it in `unavailable` |

An extraction output loses its evidence view for good once `fs.write` or `code.run` changes it; extract the original again to a new path. `fs.search` in `evidence` view returns `truncated: true` when its result was cut or it did not visit every file in scope.

A `reference` belongs to the invocation attempt whose tool returned it. It is issued only for a unit the result shows, and another attempt, check, or retry cannot use it. Issued references hold process memory until the attempt ends. For how an Agent check cites them, see [Verifier Card](/reference/verifier-card/#verdicts-and-citations).

## Tools from Python

A `code.run` program calls a declared tool with `await call_tool(name, arguments)` and gets the tool's result as Python values. It can call any tool in the Agent's `tool_names` except `code.run`, `fs.write`, and `publish`, which only the model calls. Each call runs exactly as if the model had made it, with the same grants, limits, and audit, and is recorded with recipient `code`.

The model sees the `code.run` result: `output`, what the program printed, and `value`, the repr of its last expression, each cut at `WYRD_VERIFICATION_TOOL_RESULT_MAX_KIB`, with `value_truncated` set when `value` was cut. Any other intermediate result stays in Python, so a program can read many files or rows and return a short answer in one model turn. A program that prints a tool result, or ends with an expression holding one, sends it to the model. Citations still point to the original pinned evidence, such as an `/inputs` file and its lines, never to the program's output.

<CodeFromFile file="fixtures/cards/verifier_building_blocks/programs/nested-investigation.py" lang="python" title="code.run source" />

A failed call raises `RuntimeError`. Its message is the call's problem JSON, with `code`, `status`, `title`, `detail`, `remediation`, and `details`; branch on `code` and carry on, as above. A denied call returns no data, so the program cannot read the protected value. Two failures end the step or check instead and cannot be caught: spending the call limit, and a server stop such as a capacity refusal.

Fewer model turns are not guaranteed to cost fewer tokens or less time: the program's source and its `code.run` result still pass through the model, and the Python worker stays busy while the program waits on tools.

## Rules

- `fs.write`, `code.run`, `publish`, `artifacts.download`, and `artifacts.open` get private `/work` scratch without a `workspace`. `fs.list`, `fs.read`, `fs.search`, and `fs.extract` need a `workspace` or one of `fs.write` and `code.run` beside them. A `workspace` needs a tool that uses it.
- `artifacts.download` stages the bytes outside every mount and checks them against the stored size and digest before renaming them into place, so a failed transfer leaves nothing at `destination`. An existing `destination` is refused, never replaced. `artifacts.open` on the returned path reports the Artifact `original` only while the file still holds those bytes; once `fs.write` or `code.run` changes it, `original` is `null`.
- An image an external MCP tool returns is bounded like an `artifacts.open` image: each PNG, JPEG, or GIF that cannot fit its share of the tool result limit reaches the model downscaled, and the result's text says so.
- Cursors from `artifacts.list_files` and `artifacts.open` continue only the exact Artifact, prefix, or file digest that issued them; an `experiments.search_runs` cursor continues its own query, so a Run finishing later never enters it. Search again to see that Run. An `artifacts.open` cursor that would skip outside the file, or return more than 200 rows or units, is refused.
- A GIF frame is composed as the file shows it, honouring each earlier frame's disposal. A PDF page is rendered to pixels; a TIFF page is decoded as it is.
- A file a registered MCP tool returns as an embedded resource does not reach the model as bytes. The tool result lists it under `files`, each with an opaque `handle`, the `mcp` Card, `tool`, `uri`, `mime_type`, `sha256`, and `size_bytes`; `artifacts.open` with source `{"external": {"handle": ...}}` reads a bounded selection of it. A handle opens only in the step attempt whose call received it; any other is refused with rule `external_source`. Each file counts against `WYRD_VERIFICATION_FILE_MAX_MIB` and process memory until the attempt ends.
- What `artifacts.open` reads from an exact Artifact original carries a `reference`, as `fs.read`'s evidence view does: each text unit, each table row, and the selected image. A row cites its CSV record's first line, or for XLSX its sheet (`/sheets/<n>`); an image cites its page, and a crop of a PNG, JPEG, GIF, or TIFF cites that `region` in pixels. An Agent check cites a reference like any other; the Verdict records the citation under a `consumed_<n>` slot naming that Artifact file, even though the Verifier bound no such input. The execution's details keep, under `outcome.evidence`, the exact Artifact version, UID, and path behind every `consumed_<n>` and `attachment_<n>` slot a recorded citation names. An external file, or a `/work` file that no longer holds an original's bytes, has no references, and its `limitations` say that nothing cites or retains it past the step.
- When process memory cannot hold an opened file, a decoded image, or another reference, the call stops the step as busy rather than returning a partial result; see [limits](/reference/verification-runtime-limits/).
- `/work` belongs to one invocation attempt. A later step, a retry, or a sibling never sees it; only what `publish` accepts reaches other steps.
- The model is offered three fixed tools whatever the Agent selects: `wyrd_search_tools` finds selected tools by words, exact ID, or `source` (`wyrd` or an `Mcp` Card name), `wyrd_describe_tool` returns one tool's exact argument schema, and `wyrd_tool` invokes one with `{"tool": <ID>, "arguments": {...}}`. An Agent that selects no tools is offered none. A registered MCP tool's ID is `<Mcp Card name>.<tool>`.
- Each of the three requests spends one call of the step's limit, success or failure; an invocation through `wyrd_tool` is not charged again. The execution records the invoked tool, never the control, and only tools the Agent selected can be found or invoked. Code in `code.run` cannot call the controls.
- Step and check Agents follow the same rules, except that only a step Agent may declare `publish`. Each call still needs its grants.
- In `file` view nothing is parsed: `fs.read` and `fs.search` serve raw text and refuse or skip binary files, so a document needs `fs.extract` first. `evidence` view reads `/inputs` lines and JSON values, and an extracted document's original passages.

## Permissions

Every call needs both a `tool:invoke` grant and the tool's resource permission. Neither implies the other.

```json
{"resource":"tool","action":"invoke","scope":"all"}
{"resource":"tool","action":"invoke","scope":{"tool":"bifrost.query"}}
```

The scope is `all` or one exact tool name, never a pattern. A call runs as the principal that started the verification, or the binding owner for a scheduled one; delegation can narrow that authority but never widen it. `verifier:run` and declaring a tool grant nothing.

## Publishing

`publish` takes a `name` matching `^[A-Za-z0-9_-]{1,64}$` and exactly one source: `path`, an existing `/work` file or whole directory, or `value`, any JSON value including `null`. A path is snapshotted when the call runs, so later writes do not change the publication; directories keep empty subdirectories and their actual filenames. The receipt is `{"name": ..., "kind": "file" | "directory" | "json"}` and is returned only after the execution accepts the publication.

A name is unique within one step attempt: publishing it again in that attempt is refused, while a fresh retry of the step may reuse it and is attributed to its own attempt. The server records the producing step, item, iteration, and attempt; no argument can set them. A replayed provider tool call returns its original receipt. A final answer is not a publication.

A later step mounts `steps.<id>.publications.<name>` or the whole `steps.<id>.publications` collection, whose `manifest.json` lists each entry's actual path. A step whose named publication is missing fails before its model call. Publications read back through the execution's publication endpoints with their manifests and download plans.

Publications belong to queued executions. Registration marks a Verifier `queue_only` when one of its step or check Agents, inline or a referenced registered Agent, declares `publish`; the server sets this flag and ignores any value you send. A `verify` call for such a Verifier is refused with `WYRD_VERIFICATION_422_INPUT_UNSUPPORTED` before any step runs; submit it instead. A `verify` execution has no invocation or publication history, so those endpoints answer it as not found.

## Failed tool calls

A failed call does not end the step. The model, or the program for a call from Python, receives `code`, `error`, and, for a call it can repair, `details`, then may call again; the call's `tool_calls` record keeps the `error`. An `fs.*`, `artifacts.*`, or `publish` call that breaks one of the rules below returns `WYRD_SPEC_400_VALIDATION` with `details` naming the `rule`, the argument `field`, its `value`, and what was `expected`. A local IO failure returns `SKALD_TOOL_500_CALL` without `details`.

| Rule | Cause |
| --- | --- |
| `workspace_path` | A path is not under `/inputs` or `/work`, or has an empty, `.`, or `..` segment |
| `workspace_missing` | No file or directory exists at the path |
| `regular_file` | A file argument names a directory or a non-regular file |
| `utf8_text` | `fs.read` names a file that is not UTF-8 text |
| `result_limit` | The `fs.read` path is too long for any line to fit within the tool result limit, or the first `artifacts.open` text unit does not fit it |
| `search_query` | `fs.search` has an empty `query` |
| `search_pattern` | A `regex` query is not valid Rust regex syntax |
| `search_glob` | `glob` is not a relative glob without `..` segments |
| `extractable_document` | `fs.extract` names a file that is not an extractable document |
| `extraction_refused` | `fs.extract` names a malformed document or one over the extraction limits |
| `output_path` | `output_path` or `destination` is not a new file path under `/work` |
| `output_exists` | `output_path` or `destination` already exists |
| `work_budget` | The file, the written content, or the extraction exceeds the `/work` write budget |
| `write_path` | `fs.write` names `/inputs`, `/work` itself, or a path outside `/work` or with an empty, `.`, or `..` segment |
| `write_parent` | An `fs.write` parent is a file or a link |
| `artifact_read` | The Artifact has no such file, or its stored bytes do not match their size or digest |
| `selection_kind` | The `selection` kind cannot read the file's format; use a `read_kinds` value `artifacts.list_files` reports |
| `source_format` | The file's bytes do not read as its format |
| `image_crop` | The `crop` lies outside the image |
| `image_page` | The image or PDF has no such `page`, or `page` was given for a format without frames or pages |
| `image_budget` | The image cannot fit the tool result limit even downscaled; select a smaller `crop` |
| `table_selection` | A projected column is not in the table's header, a `sheet` is not in the workbook, or a `sheet` was given for CSV |
| `table_cursor` | A table `cursor` came with `sheet`, `columns`, or `limit`, or continues another file or version |
| `text_selection` | A `text` `page` came with `start` or `limit`, was given for a format without pages, or names no page in the file |
| `text_cursor` | A text `cursor` came with `page`, `start`, or `limit`, or continues another file or version |
| `cursor` | The `cursor` was not issued by this tool, or continues another Artifact or prefix |
| `external_source` | No file a registered MCP tool returned to this step attempt has that `handle` |
| `publication_path` | `publish` names a `path` outside `/work` |
| `publication_source` | `publish` has both or neither of `path` and `value` |
| `publication_name` | The `name` was already published in this step attempt |
| `publication_tree` | A published directory holds an entry the tree rules refuse |
| `publication_size` | A published `value` or file exceeds its limit |
| `publication_count`, `publication_bytes` | The execution's publications would exceed their count or retained-byte limit |

## Errors

| Code | Cause |
| --- | --- |
| `WYRD_PERMISSION_403_DENIED_RBAC` | The principal lacks `tool:invoke` or the resource permission; the call returns no data |
| `WYRD_AGENT_404_TOOL_NOT_IN_AGENT` | A program called a tool not in the Agent's `tool_names`, or `code.run`, `fs.write`, or `publish` |
| `WYRD_TOOL_422_INPUT` | A program passed arguments that are not a JSON object, or a call's arguments exceed `WYRD_VERIFICATION_TOOL_ARGUMENT_MAX_KIB` |
| `WYRD_VERIFICATION_422_TOOL_BUDGET_EXCEEDED` | The step or check spent `WYRD_VERIFICATION_AGENT_TOOL_MAX_CALLS`; the step fails or the check is `inconclusive`, with no further model turn |
| `WYRD_SPEC_400_VALIDATION`, rule `agent_tools` | Unknown or repeated tool name, a reading `fs.*` tool without a workspace or scratch writer, a workspace without a tool that uses it, or `publish` on a check Agent |
| `WYRD_SPEC_400_VALIDATION`, rule `workspace_path` | A `workspace` key is not `/inputs/<name>[/<name>...]`, contains `.` or `..`, or overlaps another mount |
| `WYRD_SPEC_400_VALIDATION`, rule `workspace_artifact` | A workspace `artifact` selection does not reference an Artifact Card |
