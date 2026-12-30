---
title: MCP tools
description: Wyrd MCP tool names, permissions, shapes, and query limits.
pillar: wyrd
section: Reference
order: 5
---

The server serves MCP protocol revision 2026-07-28 over HTTP at `/mcp`; `wyrd mcp proxy` relays the same tools over stdio.

## Discovery

`tools/list` returns ten tools to a reader and eleven to a caller holding any write permission:

| Tool | Input → output | Purpose |
| --- | --- | --- |
| `wyrd.guide`, `cards.list`, `cards.get`, `bifrost.list_tables`, `bifrost.describe_table`, `bifrost.query`, `verification.get_execution` | Their own shapes below | Direct tools |
| `wyrd.search_operations` | `{query?, namespace?, effect?, limit?, cursor?}` → `{operations, next_cursor}` | Find operation IDs; `{}` browses every operation the caller can use by ID, 5 per page by default and at most 20 |
| `wyrd.describe_operation` | `{operation}` → `{operation, description, input_schema, output_schema, effect, invoke_with, scopes, authorization}` | Read one operation's exact schemas and the tool that invokes it |
| `wyrd.read` | `{operation, arguments}` → the operation's output | Run one read operation |
| `wyrd.write` | `{operation, arguments}` → the operation's output | Run one write, revoke, reset, or delete operation; listed only to a caller holding a write permission |

- Every operation in the tables below that is not a direct tool runs through `wyrd.read` or `wyrd.write` with its ID as `operation`. A known ID needs no search or describe first.
- `arguments` must match the operation's `input_schema`; unknown fields are refused. Named shapes below, such as `VerificationRequest`, are those schemas.
- Search lists a write operation only to a caller holding its permission, and never changes `tools/list`. Discovery grants nothing: each call is authorized when it runs.
- An MCP host approves `wyrd.write` as one tool, so a host approval covers every write operation the caller's permissions allow.
- Credentials and secrets are never returned.

## Agent frameworks

Tool names contain dots, which many model providers refuse, so each framework forwards an alias.

| Framework | Tested configuration |
| --- | --- |
| OpenAI Agents SDK (Python) | `mcp_config={"convert_schemas_to_strict": True, "include_server_in_tool_names": True}`; aliases such as `mcp_wyrd__wyrd_guide` |
| Pydantic AI | `MCPToolset(url, headers=...).renamed({"wyrd_guide": "wyrd.guide", ...})`, one entry per tool |
| Google ADK | `ADK_ENABLE_MCP_MODERN_PROTOCOL=1` and `GOOGLE_API_USE_CLIENT_CERTIFICATE=false`; override `McpToolset.get_tools` to return copies whose `name` is the alias |

## Investigation guide

| Tool | Permission | Input → output | Purpose |
| --- | --- | --- | --- |
| `wyrd.guide` | Any caller | `{topic}` → `{topic, steps, examples}` | Static workflow guidance |

`topic` is `start`, `overview`, `cards`, `verification`, or `bifrost_sql`; `start` is the entry point for a new agent. Each example has `tool`, `purpose`, and `arguments`; angle-bracket placeholders stand for discovered values.

## Cards and verification

| Tool | Permission | Input → output | Purpose |
| --- | --- | --- | --- |
| `cards.list` | `cards:read` | List filters and optional cursor → `{items, next_cursor}` | List Card summaries |
| `cards.get` | `cards:read` | `{card_ref}` or `{kind, card_uid}` → `{card, created_at, updated_at}` | Read one Card; pass exactly one form |
| `cards.lookup` | `cards:read` | `{refs, uids, include_spec, include_inbound}`, at most 1000 refs and UIDs → `{items: [{card, spec?, inbound_refs?, more_inbound?}]}` | Read many exact Cards at once; missing, deleted and unreadable Cards are omitted; at most 50 readable inbound refs each |
| `cards.related` | `cards:read` | `{card_ref, direction, kinds, include_spec, include_inbound, cursor}` → `{items, next_cursor}` | Page the readable Cards referencing (`inbound`) or referenced by (`outbound`) one exact Card, at most 50 per page |
| `cards.repositories` | `cards:read` | `{query, show, repository_id, reachable, limit, cursor}` → `{items, next_cursor, total, undeclared_included}` | List Repository families joined to the GitHub connection, then reachable repositories without a Card |
| `verification.get_binding` | `cards:read` on the owner Card | `{binding_id}` → binding status | Read one binding; `last_execution_id` is null without `executions:read` on the Card it verified |
| `verification.get_execution` | `executions:read` on the execution's trusted parent | `{execution_id}` → execution status with its compact result | Read one execution |
| `verification.get_execution_details` | `executions:read` on the execution's trusted parent | `{execution_id}` → execution details: checks, provenance, steps, and pinned evidence | Read what one completed execution ran |
| `verification.list_invocations` | `executions:read` on the execution's trusted parent | `{execution_id, limit?, cursor?}` → `{execution_id, status, items, next_cursor, history}` | Page invocation attempts and their progress |
| `verification.list_publications` | `executions:read` on the execution's trusted parent | `{execution_id, limit?, cursor?}` → `{execution_id, items, next_cursor}` | Page publication names, kinds, and producers |
| `verification.get_publication` | `executions:read` on the execution's trusted parent | `{execution_id, step_id, name, attempt, item_index?, iteration_index?}` → publication | Read one publication's JSON value or manifest |
| `verification.download_publication` | `executions:read` on the execution's trusted parent | The `verification.get_publication` arguments plus `path` for a directory → `{plan, size_bytes, sha256}` | Plan one publication file's download |
| `verification.evidence` | `verifier:run` | `{files: [{sha256, size_bytes}]}` → `{uploads: [{sha256, upload_id, plan}]}` | Plan uploads for files the tenant lacks; complete each with `POST /v1/tenants/{tenantKey}/cards/upload/{upload_id}/complete` |
| `verification.publish_evidence` | `verifier:run` on each subscribed Verifier | `{repository: "owner/name", tags: {commit}, input, value}` → `{evidence_id, repository, tags, input, status, matched_subscriptions, recorded_at}` | Publish a deferred input for one commit; waiting executions resume; `status` is `accepted` or `replayed` |
| `verification.execute` | `verifier:run` on exact Verifier | Verifier, subject, optional `run_id`, and named input declarations → `VerificationResult` | Verify now and store the result; no reaction is sent |
| `verification.enqueue` | `verifier:run` on exact Verifier | The `verification.execute` arguments plus optional `idempotency_key` → `{execution_id}` | Queue a verification; poll `verification.get_execution`. The same key and arguments return the same execution until five minutes after it ends, then start a new one |
| `verification.cancel` | `verifier:run` on the execution's Verifier | `{execution_id}` → `{execution_id, status}` | Cancel unfinished queued work; settled work keeps its status |
| `verification.decide_approval` | `verifier:approve` on the execution's Verifier and `executions:read` on its trusted parent | `{execution_id, approval_id, decision, reason?}` → `{approval_id, status, actor_id, decided_at, reason}` | Approve or reject one pending approval; the same execution continues; the same decision and reason replays |

`cards.list.filter` is a query string, such as `labels.env = "prod" and labels.deprecated not exists`, over `labels.<key>`, `annotations.<key>`, and `attributes.<key>`, with `=`, `in`, `not exists`, `and`, `or`, and `not`; at most 64 predicates. A caller passes `next_cursor` back unchanged with the same filters. Missing and foreign-tenant Cards look the same. An execution's trusted parent is fixed when the work is accepted: the subject Card, the Verifier for direct work with no subject, or the Repository for pull request work; a grant on the Verifier that ran does not unlock it. An execution whose parent the caller cannot read answers not found. `verification.execute` refuses a scheduled drift Verifier.

## Experiment tracking

| Tool | Permission | Input → output | Purpose |
| --- | --- | --- | --- |
| `experiments.get_run` | `cards:read` | `{run_id}` → RunRecord | Read one Run: status, parameters, latest metrics, associated Cards, hardware state, table outputs, and whether its recording is `pending` or `complete` |
| `experiments.search_runs` | `cards:read` | RunQuery → `{items, next_cursor, recording}` | Find Runs by Experiment, status, labels, parameters, latest metrics, associated Cards, source, and start, end, or metric observation time; latest finished first unless `sort` says otherwise |
| `experiments.get_metric_history` | `cards:read` | `{run_id, name, observed_from?, observed_before?, order?, direction?, limit?, cursor?}` → `{items, next_cursor, recording}` | Page one metric's samples, in recorded order unless `order` says otherwise |
| `experiments.list_artifacts` | `cards:read` | `{run_id, path?, history?, limit?, cursor?}` → `{items, next_cursor, recording}` | Page a Run's named outputs |
| `experiments.start` | `cards:write` | StartRunRequest → RunSummary | Start one Run; a missing named Experiment is declared |
| `experiments.resume` | `cards:write` | `{run_id}` → RunSummary | Check that an unfinished Run can be continued |
| `experiments.record` | `cards:write` | `{run_id}` plus RecordRunRequest → `{run_id}` | Record one batch of parameters, metrics, labels, Card associations, and hardware samples |
| `experiments.end` | `cards:write` | `{run_id}` plus EndRunRequest → RunSummary | End a Run as `finished`, `failed`, or `killed` |

Each write carries an `idempotency_key`. Repeating a request with its key changes nothing; the same key with other content is refused. An accepted write is durable before it is readable: a read reports `recording: pending` until every accepted record is readable, and a Run answers `WYRD_EXPERIMENT_404_RUN_NOT_FOUND` until its start is readable.

## Bifrost

| Tool | Permission | Input → output | Purpose |
| --- | --- | --- | --- |
| `bifrost.list_tables` | `bifrost_table:read` | `{prefix?, after?, limit?}` → `{tables}` | List readable tables; any argument returns one page in `namespace.name` byte order |
| `bifrost.describe_table` | `bifrost_table:read` | `{namespace, name}` → table description: `user_fields`, `correlation_fields`, `envelope_fields` (the seven managed columns), layout | Read one table's schema and layout |
| `bifrost.query` | scoped `bifrost_query:read` | `{sql, deadline_ms?, max_rows?, max_bytes?, profile?}` → `{columns, rows, terminal}` | Run one bounded `SELECT`; `profile: true` adds this run's executed profile as `terminal.profile` |
| `bifrost.validate_predicate` | scoped `bifrost_query:read` | `{namespace, name, expression}` → `{expression}` | Check one `WHERE` filter over a table's columns, up to 8 KiB, and return it normalized |
| `bifrost.query_profile` | the query's creator or `audit:read`, plus every source permission the query used | `{request_id}` → `{recorded_at, profile}` | Reopen a profiled query's executed profile without running it again |

Gateway request and response payload columns also need `gateway_payload:read`.

### Query limits

| Bound | Default | Maximum |
| --- | --- | --- |
| SQL text | Required | 65,536 UTF-8 bytes |
| `max_rows` | 1,000 | 10,000 |
| `max_bytes` | 4 MiB | 16 MiB |
| `deadline_ms` | Server policy | 4,294,967,295 ms; minimum 1 |

`sql` is one DataFusion SQL `SELECT` with fully qualified table names. Rows are positional arrays in `columns` order. A result is complete only when `terminal.outcome` is `"success"`; a result over `max_rows` or `max_bytes` is refused, never truncated.

## Principal credentials

| Tool | Permission | Input → output | Purpose |
| --- | --- | --- | --- |
| `principals.list_credentials` | `service_accounts:write` | `{principal_id}` → CredentialListResponse | List credentials, including expired and revoked |
| `principals.revoke_credential` | `service_accounts:write` | `{principal_id, credential_id}` → CredentialRevoked | Stop token issuance from a credential |
| `principals.set_workload_restriction` | `*` | `{principal_id, workload_restriction}` → PrincipalSummary | Replace a Service account's workload restriction; a family makes it that family's unique scheduled runtime account |

A token already minted from a revoked credential lapses within five minutes.

## Principal access

| Tool | Permission | Input → output | Purpose |
| --- | --- | --- | --- |
| `principals.access` | `service_accounts:write` | `{principal_id, after?}` → AccessSummary | Read one page of an account's grants and their sources with its complete combined permissions; pass `next_cursor` as `after` for the next page |
| `principals.list_roles` | `service_accounts:write` | `{q?, name?, after?}` → RoleList | List one page of built-in and custom roles by name prefix `q`, or the one role named exactly `name`; pass `next_cursor` as `after` for the next page |
| `principals.list_bindings` | `service_accounts:write` | `{principal_id?, group_id?, role?}` → RoleBindingList | List role bindings, optionally for one account, group, or role |
| `principals.list_groups` | `service_accounts:write` | `{}` → GroupList | List local groups and their members |
| `principals.put_role` | `*` | `{role, operations}` → RoleView | Create or replace a custom role |
| `principals.delete_role` | `*` | `{role}` → RoleView | Delete a custom role no binding references |
| `principals.bind` | `*` | CreateRoleBindingRequest → RoleBindingView | Bind a role to an account or group at an explicit scope |
| `principals.unbind` | `*` | `{binding_id}` → RoleBindingView | Remove a directly administered binding |
| `principals.create_group` | `*` | `{name}` → GroupView | Create an empty local group |
| `principals.delete_group` | `*` | `{group_id}` → GroupView | Delete a group with its memberships and bindings |
| `principals.add_group_member` | `*` | `{group_id, principal_id}` → GroupView | Add an account to a group |
| `principals.remove_group_member` | `*` | `{group_id, principal_id}` → GroupView | Remove an account from a group |

A binding change reaches the subject's existing credentials within about five seconds.

## Operator connections

| Tool | Permission | Input → output | Purpose |
| --- | --- | --- | --- |
| `operator_connections.list` | `connections:read` | `{}` → `{connections}` | List connections |
| `operator_connections.get` | `connections:read` on the connection | `{connection_id}` → OperatorConnectionView | Read one connection |
| `operator_connections.create` | `connections:write` | `{request: CreateOperatorConnectionRequest}` → OperatorConnectionView | Create a Slack, PagerDuty, or HTTP connection |
| `operator_connections.update` | `connections:write` on the connection | `{connection_id, request}` → OperatorConnectionView | Patch a connection; provider and name are fixed |
| `operator_connections.disable` | `connections:write` on the connection | `{connection_id}` → OperatorConnectionView | Disable a connection |

## Saved analytics

Reads and runs are listed for every caller and authorized per asset: an asset
the caller cannot read is `WYRD_ANALYTICS_404_ASSET_NOT_FOUND`. Saving and
sharing are not MCP tools; use HTTP, an SDK, the CLI, or the UI. Every run
uses the caller's own data authority; a refused or failed run is its
`outcome`, not a tool error.

| Tool | Permission | Input → output | Purpose |
| --- | --- | --- | --- |
| `analytics.list` | read on each asset | ListAnalyticsAssetsQuery → AnalyticsAssetList | List readable queries, charts and dashboards; `service_uid` lists a Service family's assets as viewed in that exact version |
| `analytics.get` | read | `{id, revision?}` → AnalyticsAsset | Read the current or an exact revision |
| `analytics.revisions` | read | `{id, after?}` → AssetRevisionList | List one page of at most 50 immutable revisions, newest first; pass `next_cursor` as `after` |
| `analytics.references` | read | `{id, after?}` → AssetReferenceList | List one page of at most 50 readable references by referencing asset and pinned revision; `hidden` counts every reference in an unreadable asset, whatever the page; pass `next_cursor` as `after` |
| `analytics.access` | manage | `{id, after?}` → AssetAccessList | Show maintainer, association and one page of at most 100 grants; pass `next_cursor` as `after` |
| `analytics.execute` | read; the caller's data rights | `{request: ExecuteAnalyticsRequest}` → AnalyticsExecution | Run a saved or draft query or chart |
| `analytics.execute_dashboard` | read; the caller's data rights | `{id, request: ExecuteDashboardRequest}` → DashboardExecution | Run a dashboard's panels, each with its own outcome |
| `analytics.execute_dashboard_definition` | the caller's data rights | `{request: ExecuteDashboardDefinitionRequest}` → DashboardExecution | Run an unsaved dashboard definition in one request; `dashboard` is absent from the result |

## GitHub connection

The read is listed for every caller; connect and disconnect are listed only for
a caller holding `github_connections:write`, and the review request only for
one holding any `verifier:run`. GitHub's setup and OAuth callback are
browser redirects, not tools.

| Tool | Permission | Input → output | Purpose |
| --- | --- | --- | --- |
| `github_connection.get` | `github_connections:read` | `{}` → GithubConnectionView | Read the tenant's redacted connection |
| `github_connection.connect` | `github_connections:write` | `{}` → GithubConnectResponse | Begin a connection; a signed-in human opens the returned install URL |
| `github_connection.disconnect` | `github_connections:write` | `{}` → GithubConnectionView | Fence GitHub work and release the installation |
| `github_connection.review_pull_request` | `cards:read`; `verifier:run` on every selected Verifier | `{host, repository_id, number, idempotency_key}` → GithubPullRequestReviewResponse | Request a fresh review of an open, ready pull request by its Repository's whole binding set; a retry of the key returns the same generation and members |

## Gateway administration

Gateway tools address resources by exact `name` and never call a model.

| Tool | Permission | Input → output | Purpose |
| --- | --- | --- | --- |
| `gateway.list_provider_credentials` | `gateway:read` | `{}` → `{items}` of credential views | List credentials |
| `gateway.list_provider_deployments` | `gateway:read` | `{}` → `{items}` of deployments | List deployments |
| `gateway.get_provider_credential` | `gateway:read` | `{name}` → credential view | Read one credential |
| `gateway.get_provider_deployment` | `gateway:read` | `{name}` → deployment | Read one deployment |
| `gateway.get_fallback_policy` | `gateway:read` | `{}` → fallback policy | Read the fallback policy |
| `gateway.get_governance_policy` | `gateway:read` | `{}` → governance policy | Read limits, budgets, and pricing |
| `gateway.get_capture_policy` | `gateway:read` | `{}` → versioned capture policy | Read the capture policy |
| `gateway.get_status` | `gateway:read` | `{}` → Gateway status | Read catalog freshness, prices in force, quota consumption, cooldown, and recording health |
| `gateway.put_provider_credential` | `gateway:write` | ProviderCredentialWrite → credential view | Create or rotate a credential |
| `gateway.put_provider_deployment` | `gateway:write` | ProviderDeployment → deployment | Create or replace a deployment |
| `gateway.apply_provider_deployments` | `gateway:write` | ProviderDeploymentsApply → applied credentials and deployments | Write credentials and deployments in one transaction |
| `gateway.put_fallback_policy` | `gateway:write` | FallbackPolicy → fallback policy | Replace the fallback policy |
| `gateway.put_governance_policy` | `gateway:write` | GovernancePolicy → governance policy | Replace the governance policy |
| `gateway.put_capture_policy` | `gateway:write` | CapturePolicyWrite → versioned capture policy | Replace the capture policy |
| `gateway.revoke_provider_credential` | `gateway:write` | `{name}` → credential view | Revoke permanently |
| `gateway.delete_provider_credential` | `gateway:delete` | `{name}` → `{}` | Delete an unreferenced credential; absent succeeds |
| `gateway.delete_provider_deployment` | `gateway:delete` | `{name}` → `{}` | Delete a deployment; absent succeeds |
| `gateway.delete_fallback_policy` | `gateway:write` | `{}` → `{}` | Restore the default |
| `gateway.delete_governance_policy` | `gateway:write` | `{}` → `{}` | Restore the default |

A managed secret is write-only. A credential still referenced by a deployment cannot be deleted.

## Errors

A refusal is a JSON-RPC error or an `isError` result carrying a Wyrd problem with `code` and remediation. A facade refusal is a JSON-RPC invalid-params error whose `data.reason` is one of the first four codes.

| Code | Cause |
| --- | --- |
| `operation_unavailable` | `wyrd.read`, `wyrd.write`, or `wyrd.describe_operation` named an unknown operation, a facade tool, or a write the caller cannot use |
| `wrong_effect` | A write operation was sent to `wyrd.read`, or a read operation to `wyrd.write` |
| `invalid_arguments` | `arguments` do not match the operation's `input_schema` |
| `invalid_search` | A search `limit` is out of range or its `cursor` belongs to another query |
| `WYRD_QUERY_400_INVALID_SYNTAX` | Malformed `cards.list` filter |
| `WYRD_EXPERIMENT_404_RUN_NOT_FOUND` | The Run does not exist or the caller cannot read it |
| `WYRD_EXPERIMENT_409_RUN_CLOSED` | A record or resume named a Run that already ended |
| `WYRD_EXPERIMENT_409_PARAMETER_CONFLICT` | A parameter was recorded again with another value |
| `WYRD_EXPERIMENT_409_REQUEST_CONFLICT` | An `idempotency_key` was reused with other content |
| `WYRD_EXPERIMENT_409_STATUS_CONFLICT` | A Run was ended again with another status; ending again with the status it has succeeds |
| `WYRD_EXPERIMENT_422_INVALID_INPUT` | A tracking request, page size, or cursor is invalid |
| `WYRD_VALA_413_QUERY_RESULT_TOO_LARGE` | The query result is too large to return |
