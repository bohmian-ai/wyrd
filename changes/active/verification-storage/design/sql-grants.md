# Verification SQL grants

Reference text prepared for publication when this storage is activated.
Ordinary servers still answer these tables from their current records, so
no published page says this yet.

A reader of `bifrost.verification` needs two permissions: `bifrost_query:read`
at the table, and `executions:read` at the parent Card of each row it is to
see. A table grant covers that table alone. Rows of other parents are removed
before any expression, join, count or page.

| Table | Shows | A direct execution appears | A queued execution appears |
| --- | --- | --- | --- |
| `execution_inputs` | the admitted inputs | once delivered | once its activated admission is published |
| `execution_events` | recorded progress, without the outcome's detail | once delivered | once its end is published and the selected history is validated |
| `execution_outputs` | the winning outcome's detail | once delivered | once a winning end is published and its detail is validated |
| `results` | identity, verdict and times of the result | once delivered | once a winning end is published |

- Reading `execution_outputs` needs no grant on `execution_events`.
- An execution that ended without a winner has inputs and progress, but no
  row in `execution_outputs` or `results`.
- A winner whose detail is not readable still has its `results` row and no
  `execution_outputs` row.
- Two different published ends of one execution show nothing of it.
- `execution_history` and `executions` are private. Naming either is refused,
  whatever the caller holds.
- `evidence` and `approvals` keep their own table grants. Deciding an approval
  needs `verifier:approve`, which no table grant gives.
- Live progress is not in SQL. Read the execution itself, which needs
  `executions:read` on its parent and no table grant.

## Errors

| Condition | Result |
| --- | --- |
| No `bifrost_query:read` at a named table | the query is refused before it runs |
| No `executions:read` at a row's parent | the row is absent, uncounted and not reported |
| A private table is named | the query is refused before it runs |
