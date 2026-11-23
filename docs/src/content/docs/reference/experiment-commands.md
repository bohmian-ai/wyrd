---
title: Experiment commands
description: The wyrd experiment commands that start, record, end, and read Experiment Runs, with their arguments, permissions, and errors.
pillar: wyrd
section: Reference
order: 6
---

`wyrd experiment` starts, records, ends, and reads Experiment Runs from a terminal or a CI job. Each command sends one request, prints the server's JSON answer on standard output, and exits non-zero with the error code on standard error when the server refuses it.

## Commands

| Command | Permission | Prints | Purpose |
| --- | --- | --- | --- |
| `wyrd experiment start --file <PATH>` | `cards:write` | RunSummary | Start one Run from a StartRunRequest; a missing named Experiment is declared |
| `wyrd experiment resume <RUN_ID>` | `cards:write` | RunSummary | Check that an unfinished Run can be continued |
| `wyrd experiment record <RUN_ID> --file <PATH>` | `cards:write` | `{run_id}` | Record one batch of parameters, metrics, labels, Card associations, and hardware samples from a RecordRunRequest |
| `wyrd experiment end <RUN_ID> --file <PATH>` | `cards:write` | RunSummary | End a Run as `finished`, `failed`, or `killed` from an EndRunRequest |
| `wyrd experiment get <RUN_ID>` | `cards:read` | RunRecord | Read one Run: status, parameters, latest metrics, associated Cards, hardware state, table outputs, and whether its recording is `pending` or `complete` |
| `wyrd experiment list [--file <PATH>]` | `cards:read` | `{items, next_cursor, recording}` | Search Runs with a RunQuery; every Run the caller may read when `--file` is omitted, latest finished first |
| `wyrd experiment metrics <RUN_ID> <NAME>` | `cards:read` | `{items, next_cursor, recording}` | Page one metric's samples, in recorded order unless `--order` says otherwise |
| `wyrd experiment artifacts <RUN_ID>` | `cards:read` | `{items, next_cursor, recording}` | Page a Run's named outputs |

The request and answer shapes are the ones the [MCP tracking tools](/reference/mcp-tools/#experiment-tracking) and the [HTTP API](/api/openapi/) use.

## Options

| Option | Commands | Meaning |
| --- | --- | --- |
| `--server <URL>` | all | Server base URL; defaults to `WYRD_SERVER_URL`. The credential comes from `WYRD_ACCESS_TOKEN`, workload identity, `WYRD_API_KEY`, or `credentials.toml` |
| `--file <PATH>` | `start`, `record`, `end`, `list` | The request as a JSON file, or `-` for standard input. Unknown fields are refused |
| `--limit <N>` | `list`, `metrics`, `artifacts` | Entries per page: 50 by default, at most 200. On `list` it replaces the query document's `limit` |
| `--cursor <CURSOR>` | `list`, `metrics`, `artifacts` | `next_cursor` of the previous page of the same listing. On `list` it replaces the query document's `cursor` |
| `--observed-from <TIME>` | `metrics` | Only samples observed at or after this RFC 3339 time |
| `--observed-before <TIME>` | `metrics` | Only samples observed before this RFC 3339 time |
| `--order <ORDER>` | `metrics` | `recorded` (default), `step`, or `observed_at` |
| `--direction <DIRECTION>` | `metrics` | `asc` (default) or `desc` |
| `--path <PREFIX>` | `artifacts` | Only outputs under this logical path prefix |
| `--history` | `artifacts` | Also list earlier selections of each path |

Each write document carries an `idempotency_key`. Repeating a command with the same document changes nothing; the same key with other content is refused.

An accepted write is durable before it is readable. A read reports `recording: pending` until every accepted record is readable, and a Run answers `WYRD_EXPERIMENT_404_RUN_NOT_FOUND` until its start is readable.

## Errors

| Condition | Result |
| --- | --- |
| The request document is unreadable or is not the command's request shape | The command fails before any request is sent |
| The Run does not exist or the caller cannot read it | `WYRD_EXPERIMENT_404_RUN_NOT_FOUND` |
| `record` or `resume` names a Run that already ended | `WYRD_EXPERIMENT_409_RUN_CLOSED` |
| A parameter is recorded again with another value | `WYRD_EXPERIMENT_409_PARAMETER_CONFLICT` |
| An `idempotency_key` is reused with other content | `WYRD_EXPERIMENT_409_REQUEST_CONFLICT` |
| A Run is ended again with another status; ending again with the status it has succeeds | `WYRD_EXPERIMENT_409_STATUS_CONFLICT` |
| A request, page size, or cursor is invalid | `WYRD_EXPERIMENT_422_INVALID_INPUT` |
| The credential lacks the command's permission | `WYRD_PERMISSION_403_DENIED_RBAC` |
