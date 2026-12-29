# Search contracts and field policy

[Initiative](design.md) · [Execution](engine.md) · [Evidence](telemetry.md)

## One caller, one operation

Keep wire types, schemas and stable errors in
[wyrd-spec](../../../crates/wyrd-spec/src/vala/api.rs). The
[analytics server](../../../crates/wyrd/wyrd-server-analytics/src)
validates and dispatches. Rust, Python and TypeScript expose the same
operation through [wyrd-client](../../../crates/shared/wyrd-client/src/bifrost).
The CLI and MCP use the same contract. A UI may refine by issuing another
request. No SDK fans out, searches cached rows, calculates scores or stores
an index.

Use `bifrost_query:read` on every table, including the recorded-parent
restrictions on managed observations. Compile discovery into a single
parameterized relational plan through the canonical SQL owner. Its typed
envelope adds source selection, evidence and fair limits. It introduces
no independent read path or grant. Build identifiers from validated
bindings and pass all caller values as data.

Use the [tenant mount](../../../architecture/wyrd-design.md#console-reads)
`/v1/tenants/{tenantKey}` for every relative HTTP path below. Verify the
resolved tenant against the caller. Preserve SQL transports, including
streaming and MCP `bifrost.query`. Discovery is `Bifrost.search`,
`POST /bifrost/search`, `wyrd search` and the MCP read operation
`bifrost.search` through `wyrd.read`. No additional direct tool, Agent
built-in or gRPC service. Publish schemas, examples, permission descriptions,
coverage meanings and stable errors with each delivered operation.

## Parameterized SQL

`POST /query` accepts the existing SQL and ordered bind values. For example,
bind `$1` to `payment failed`.

```sql
SELECT service_name, count(*) AS failures
FROM bifrost.logs.records
WHERE match_phrase(body_text, $1)
GROUP BY service_name
```

For ranked rows project `bm25(match_phrase(body_text, $1)) AS score`,
use the same predicate in `WHERE` and order explicitly by `score DESC`
and the desired secondary keys. Repeat against a custom `detail` column.
The planner binds the field and scalar operands once, including parameters
inside a list constructor. Preserve SQL comparisons, LIKE, ILIKE, regex,
Boolean composition, joins, projections, grouping, limits and offsets.

| Call on one UTF-8 field f | Exact meaning |
|---|---|
| `has_token(f, t)` | One complete analyzed token. |
| `has_all_tokens(f, terms)`, `has_any_tokens(f, terms[, min])` | All or at least min distinct normalized terms. Default min 1. Each list item analyzes to one token. |
| `match_phrase(f, text)` | Consecutive ordered tokens, including required repetitions. |
| `match_proximity(f, text, min, max)` | Each adjacent ordered pair has between min and max intervening tokens, inclusive. Zero and zero is a phrase. |
| `token_prefix(f, t)` | Prefix of one key after single-token analysis. |
| `token_like(f, pattern)` | Whole normalized key, `%` for zero or more Unicode scalars, `_` for one, backslash escapes the next metacharacter or backslash. |
| `token_regex(f, pattern)` | Whole normalized key with Rust regex syntax. Preserve regex syntax and character classes. Supply patterns in normalized spelling. |
| `token_fuzzy(f, t, distance)` | Explicit Levenshtein distance at most 1 or 2 on normalized scalars. Transposition costs two edits. |
| `bm25(predicate)` | Score one lexical field's satisfied positive branches using the [ranking contract](engine.md#ranking). |

Reject empty or tokenless lexical input, invalid patterns, wrong types,
null query operands, negative or reversed gaps, invalid distances and
minima outside 1 through distinct count before scanning. A null field
yields unknown. A present tokenless value fails positive predicates.
Separate Boolean clauses can match different tokens within the value.
A score requires a lexical predicate with a positive clause over one
bound field. Unrelated Booleans, solely negative expressions and mixed
scoring fields fail binding. A nonmatch or null field yields null score.
Projection never implies ordering. SQL needs a unique order key for
repeatable tied membership.

## SQL over captured parts

Expose a read-only relational projection of a declared message field
through the existing SQL planner. Use the [same extractor](telemetry.md#the-supported-shape)
as discovery for managed and custom bindings. Emit one row per eligible
occurrence with its source `wyrd_row_id`, role, kind, message and part
ordinals, nested path and decoded text. Apply source authorization before
expansion. Sensitive fields require explicit selection.

Apply ordinary lexical predicates to the projected text. Preserve the
bound field through planning so BM25 counts distinct authorized text.
A part repeated three times in one call yields three occurrence rows.
A semi-join to the source on row ID counts that captured call once.
There is no materialized message table, separate dialect or discovery
result limit on SQL aggregation.

## Typed discovery

One bounded JSON request. The example assumes an authorized custom table
with a UTF-8 field named `detail`.

```json
{
  "text": "payment failed",
  "mode": "phrase",
  "limit": 20,
  "sources": [
    {"table": "bifrost.logs.records", "fields": ["body_text"]},
    {"table": "bifrost.traces.spans", "fields": ["input", "output"], "roles": ["assistant"]},
    {"table": "bifrost.support.events", "fields": ["detail"]}
  ]
}
```

- Require nonempty text and ordered, distinct, explicit qualified tables.
  Accept `any` (default), `all`, `phrase` and `literal`. Literal means
  case-sensitive original substring without analysis or score. Input is
  data. No inferred SQL, typo expansion, time range or source.
- Select ordered, distinct fields. Only built-ins have defaults, log
  `body_text` and captured span `input` and `output`. Custom selections
  name declared UTF-8 columns or a mapped message field. Use the same
  validated field identity for filtering and output. Reject unsupported
  or repeated selections, even if they would yield no hits.
- Optional per-source `filters` are a conjunction of typed column predicates
  (`eq`, `in`, `lt`, `lte`, `gt`, `gte`) over authorized comparable scalar
  fields. Use the existing bind types. Each filter carries `field`, `op` and
  `value`, with a nonempty list for `in` and a scalar otherwise. Accept `roles` and `part_kinds` only
  on message fields, as positive sets evaluated per occurrence. Identifier
  filters use typed equality. An empty supplied set is invalid.
- Default total limit 20. Require the limit to be at least the source
  count and no greater than the existing
  [bounded result ceiling](../../../crates/shared/wyrd-queue/src/json_result.rs)
  of 10,000 rows. Apply the shared 4 MiB default and 16 MiB maximum to the
  complete encoded response via optional `max_bytes`. Optional positive
  `deadline_ms` follows Oracle's configured ceiling and includes queueing.
  Use the existing request body cap. Pre-admit field state and K+1 storage
  under the query grant. Limit bounds returned hits, never work or authority.
- Return `groups` in request order including empty groups. Each has `table`,
  `coverage`, `hits` and `has_more`. Emit true only on an additional
  distinct eligible record. One hit carries `primary_field`, `matched_fields`
  in declared order, nullable `score`, matched terms in the excerpt,
  original `excerpt` and authorized location. Keep the primary score,
  terms and excerpt together even when a later field ranked first.
  Include the authorized source `wyrd_row_id` for exact inspection,
  trace/span IDs when permitted, recorded role and part kind,
  and zero-based message and part ordinals when present. Locations use
  visible stable keys or available source metadata. Omit unavailable
  locators. Never disclose physical coordinates or invent durable IDs.
- Return up to 512 Unicode scalars of the original value around the first
  positive match or literal. Include the entire first phrase when it fits.
  Allocate half the remaining context before it, rounded down, and the
  rest after it. Shift unused space to the other side. An oversized match
  shows its first 512 scalars. Compute full truth and score before clipping.
- A failed group, lost worker, revoked grant or exceeded budget fails
  the entire response. Never trim groups or hits to fit. Use current
  invalid request, denied, version conflict, resource, timeout, cancelled,
  integrity and unavailable error families across surfaces. A refinement
  gets a fresh view. No discovery cursor.

## Generic table policy

Extend [registration and layout edits](../../../crates/wyrd-spec/src/vala/api.rs#L574)
under existing table permissions. Resolve names after renames to immutable
field IDs. Use `expected_table_version` and one atomic definition change.
Versions remain decimal strings on JSON, `bigint` in TypeScript and
exact integers on native boundaries.
Omitted lists persist, supplied lists replace, empty disables, explicit
null is invalid. Validate supported types, overlapping paths, duplicates,
protected fields and authority before publication. An invalid edit changes
nothing. No parallel configuration counter.

| Selection | Enabled behavior |
|---|---|
| `text_index_columns` | Positional indexing on eligible scalar UTF-8 columns. Log bodies default on. Custom columns opt in. Exact matching remains available without postings. |
| `history_fields` | Declare a Variant column and literal object-key path (empty for root). Enable sequence sharing independently of an optional message mapping. Only the mapping supplies a distinct discovery name, `messages_v1` shape, input/output classification and optional text indexing. |
| `lookup_fields` | Custom opt-in for exact UTF-8 or fixed binary scalar keys, or a repeated scalar child reached through one declared list and stable struct field IDs. SQL equality and membership stay the consumer. |
| `sensitive_text_fields` | Explicit posting opt-in for mapped system instructions, tool arguments, tool results and retrieved documents. A nested tool result uses the tool-result selection. No capture or permission effects. |

A storage-only entry such as Variant `events.context` at `["steps"]`
needs no name, role or analyzer. Only native arrays and Variant strings
containing JSON arrays qualify. Unsupported values stay canonical. No
automatic path detection, typed List or plain UTF-8 history binding.
A storage declaration alone exposes no searchable field. Reject message
postings without a mapping. A mapped message source can use exact search
or postings with sharing off. Removing the message mapping removes it
from discovery while an enabled storage selection can remain. Always
decode historical bytes under their own retained mapping. Never reassign an existing logical name to
a different meaning. For data predating a new binding, evaluate only a
compatible existing source path under the declared shape. Missing values
stay missing. A mapping change cannot reclassify restricted evidence.

The engine accepts these operations on any compatible table. Managed
schemas remain creation-only. Their owning table modules declare paths,
shapes and mandatory defaults. No user-defined extraction code, implicit
scan of arbitrary JSON, edits to managed mappings or generic vector index.
A new analyzer or shape requires a new retained definition. Changes apply
to new writes and ordinary rewrites. Disabling bypasses old postings.
[Coverage and explicit maintenance](operations.md) govern historical files.
