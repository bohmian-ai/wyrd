# Agent surfaces

Load when changing MCP tools, CLI output, schemas, generated artifacts, or
anything an agent calls. Agents must be able to inspect, use, validate, and
repair Wyrd surfaces without parsing prose.

## Surfaces

MCP tools, JSON schemas, the runtime OpenAPI document (`GET /openapi.json`),
CLI commands with machine-readable output, the error catalog, docs generated
from source contracts, and the `mise` validation tasks. Keep them
deterministic and discoverable.

## Tool contracts

- Stable names; typed inputs and outputs from `wyrd-spec`; stable codes from
  the `WyrdError` catalog; concise descriptions; examples where useful; tests
  for schema and behavior.
- Not every capability ships MCP; its approved spec names its surfaces. Where
  it does, read operations are always available; write operations require
  explicit scopes. A write scope never bypasses the owning domain's
  authorization check.
- Choose surfaces from the journey, not endpoint parity. Public MCP
  advertises a fixed direct shortlist (`wyrd.guide`, `cards.list`,
  `cards.get`, `bifrost.list_tables`, `bifrost.describe_table`,
  `bifrost.query`, `verification.get_execution`) plus
  `wyrd.search_operations`, `wyrd.describe_operation`, `wyrd.read`, and,
  when the caller qualifies for any mutation, `wyrd.write`. Every other
  operation keeps its ID and is discovered and called on demand through
  those; a new operation is on demand unless a journey justifies a direct
  tool. Search and describe never change `tools/list` or grant authority.
- Generic write approval is coarser than per-tool approval: a client that
  auto-approves `wyrd.write` approves every mutation that credential may
  make. Wyrd scopes and domain authorization stay the server-side limit;
  `wyrd.describe_operation` reports each operation's precise hints.
- A Wyrd-bound Agent with selected tools sees only `wyrd.search_tools`,
  `wyrd.describe_tool`, and `wyrd.tool` over its selection, never the
  public operation catalog. Selection decides what may be discovered; the
  exact selected tool still authorizes and records each call.
- Tenant and principal identity come from the server, never from tool input.
- Bound request size, result size, pagination, concurrency, deadlines, and
  cancellation so an authenticated tool cannot become an unbounded resource
  path.
- Before the server fetches a user- or tenant-supplied URL: resolve once,
  reject every forbidden effective address, and pin the connection to the
  screened address. See `architecture/wyrd-security-posture.md`.
- Never make an agent parse prose when a typed field can carry the meaning.

## Generated artifacts

- `mise run codegen:check` fails on drift in TypeScript wire types and error
  codes, UI problem examples, and theme tokens; `mise run codegen:regen`
  rebuilds them. Fix the source or generator, never the artifact.
- JSON Schemas are derived from `wyrd-spec` at runtime (MCP `tools/list`, the
  served OpenAPI) or transiently by the generator. None is committed.
- OpenAPI is built by `utoipa` from the mounted handlers. Prove a change
  against the served document with `mise run test:principals:integration`
  (`crates/wyrd/wyrd-server/tests/integration/pg_openapi_contract.rs`).
- The runtime MCP tool catalog is proved by the owning MCP tests, not by the
  codegen lane.
- Python `.pyi` stubs are authored, not generated; napi `index.d.ts` is
  generated. See the SDK `AGENTS.md` files.
