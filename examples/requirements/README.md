# Requirements

The Verifier declares one rule directly, then selects it through two sets and
directly in a binding. Two mapped checks have different IDs and both run.

With a Wyrd server and credentials configured:

```sh
wyrd declare examples/requirements/verifier.yaml
wyrd resolve-requirements examples/requirements/selection.yaml
```

Use `wyrd requirement-history request.yaml` to page actual invocations of an
exact rule. The request contains `rule`, optional `subject`, `limit` and
`after` fields. The continuation position comes from the previous response.
History records the original evidence slot names used by each check. Reading
their contents requires the normal execution evidence permissions.
The equivalent MCP operations are `cards.resolve_requirements` and
`cards.requirement_history`.

The manifest contains one rule with `direct: true` and two `set_refs`. The
response in `manifest.example.json` illustrates the shape; a real server assigns
its own UIDs. The server verifies every pin again when the Verifier registers
and runs. The integration journey in `pg_requirements.rs` runs this graph with
passing and failing evidence and pages its history.

A pulled bundle can be declared with `wyrd declare <bundle-directory>`.
Its root retains the exact child pins, which must still be readable in the
destination tenant. Use a complete pull when the root has artifacts.

The versioned response schema is
[`requirement-manifest-v1.schema.json`](../../crates/wyrd-spec/schemas/requirement-manifest-v1.schema.json).
Enable `allow_requirement_writes` after completing the rollout described in
the protected execution documentation.

For protected execution, provision the private graph on an isolated Wyrd server
and configure the public deployment using `protected.toml.example`. See
[`architecture/protected-execution.md`](../../architecture/protected-execution.md)
for the isolation and rollout requirements. The protected integration journey
starts two deployments and exercises publication, inspection, execution,
projection and revocation.

The CLI provides `wyrd protected publish`, `revoke` and `inspect` with a
selection document containing `verifier`. `wyrd protected execute` takes a
document with `verifier`, `subject` and `inputs`; `wyrd protected result` takes
the returned execution ID. MCP exposes the corresponding `protected.*`
operations. Each operation checks the caller's current grants on the server.
