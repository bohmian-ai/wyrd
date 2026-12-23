# Protected execution

Protected execution is opt in. An operator hosts private Cards, artifacts,
gateway configuration and execution records on a separately isolated Wyrd
deployment. Customer credentials and networks must have no access to that
deployment, its databases, object storage, backups, logs or providers. The
public deployment never registers its private graph as ordinary Cards.
Private dependencies use native immutable Card pins on the isolated server.
Its trusted hosts, operators and providers can observe private content.

## Configure and publish

Set `[[protected_verifiers]]` in the public server configuration. Each entry
binds one tenant and public Verifier identity to an HTTPS origin, exact private
Verifier and subject UIDs, separate execution and inspection credential files,
publisher and inspector principal IDs, and a map of private check IDs to
approved public IDs. Loopback HTTP is accepted for local development. Credential
files must be regular owner only files. See the example in
`examples/requirements/protected.toml.example`.

Provision private Cards on the isolated deployment under its authorized tenant
publisher. Give the execution credential only the fixed Verifier's run rights
and the fixed subject's required access. Give the inspection credential read
access to the private root. Restrict private tool, network and gateway authority
to the reviewed graph and approved providers; never give this service a broad
customer data credential. Pin all referenced Cards and review the complete
graph, including materialized children, before configuring the binding. The
public server accepts inline JSON only and permits no route, tool or reference
overrides. Customer subject access is checked independently on the public server.

An allowlisted tenant principal with `cards:write` can publish or revoke the
configured binding. An allowlisted inspector with `cards:read` can inspect the
private root. These allowlists are server owned; wildcard tenant grants and
role changes cannot add principals. Platform administrators have no implicit
tenant access. The publication stores a digest of the binding; a changed
destination, private pin or projection mapping requires a new public identity.
Publication and inspection are audited. Configure and deploy the same binding
on every public API replica before publishing.
Publication refuses an identity already held by an ordinary Verifier. Once
published, the identity remains reserved for protected execution even after
revocation. Ordinary declarations cannot replace it.

`POST /v1/protected/verifiers/execute` requires `verifier:run` for the public
identity and current read access to the customer subject. It returns a public
execution ID. `GET /v1/protected/verifiers/results/{id}` separately requires
`protected_results:read` and `executions:read` for the subject, together with
current Card read access. Card read grants normally inherit execution read,
so the protected-results grant provides the independent result capability. Revocation of
the publication denies both execution and result reads. The public database
contains only the public identity, subject and projected outcomes. The result
uses fixed reasons and only mapped check IDs. It excludes model responses,
statements, citations, actual values, steps, tool calls and private references.
There is no download or replay route for private content on the public server.
The native result and diagnostics remain on the isolated deployment.

## Customer rules and credential rotation

The optional `requirements` selection pins customer Requirement and RequirementSet
Cards by UID. `public_rule_checks` maps public check IDs to the selected exact
rules. Each mapped private check must have the same inline statement as its
customer rule. The operator reviews the private evaluator when publishing.
Every selected rule must be mapped. The publisher and each execution or result
reader need current access to all selected sets and members. Changing a
selection requires a new public Verifier identity and publication.

Replace the owner-only credential files atomically to rotate the two service
tokens. The server reopens and validates both files for each upstream request.
Use distinct credentials with the execution and inspection permissions
described above. Expired, unreadable or identical tokens fail closed.

## History and retention

Verification inputs, outputs and results use the native retained tables. Their
requirement index and protected projections have the same retained lifetime
under the current table policy. Historical reads may use deprecated or deleted
Card tombstones when the reader still has the exact source grants. New runs
require active sources. The current native verification tables have no
expiration or supported per-result deletion operation. Any future deletion or
expiration policy must remove the associated index and projections in the same
lifecycle before it is enabled. Database-level deletion outside the supported
workflow also requires an operator to remove those copies.

Raw `bifrost.verification.execution_events.value` contains recoverable state.
For executions with registered requirements, Oracle masks the value for
non-SYSTEM readers before user expressions and filters. The marker is recorded
from the first revision and retained during recovery. Authorized execution
inspection and publication routes apply current source grants to content.
Ordinary inline checkpoints retain their existing query representation and
authorization. Deploy compatible writers before enabling requirement writes.
Isolate any data written by intermediate versions that lack the marker.

Raw `bifrost.verification.execution_outputs.output` values for executions
containing registered requirements are masked for non-SYSTEM readers.
Authorized execution inspection checks current source grants before restoring
statements and lineage. Ordinary outputs retain their existing representation
and query permissions. A null check can reveal that a result is restricted.

The output marker assumes that records predating Spec 01 contain only ordinary
requirements. Do not run an intermediate Spec 01 writer against a deployment
that will use this mask. If such writers have already written records, isolate
the deployment and migrate or remove those records before enabling access.

## Trust and recovery

The isolated deployment, its network, credential handling and model providers
are part of the trusted boundary. A private verifier can send data to its
configured provider and tools. Prompt injection and repeated verdicts can reveal
information indirectly; limit tool authority and requests, and review outputs
and provider retention. Sentinel tests detect specific regressions and cannot
prove secrecy. Host administrators can inspect their own processes.

Protected writes are disabled when no binding is configured. Apply migrations
and deploy compatible public servers before enabling bindings. Isolate the
private deployment from older readers and workers throughout rollout. To roll
back, revoke publications and remove the public bindings before starting older
servers; keep the private deployment, credentials and backups isolated. Do not
copy private Cards into a database reachable by an older binary. Recover by
deploying a compatible version, restoring bindings, verifying pins and
republishing. A changed binding requires a new public identity.

## Requirement Card rollout

Set `allow_requirement_writes = true` in the server configuration to register
Requirement and RequirementSet Cards and Verifiers that reference them. The
default is false. Upgrade every reader, worker, exporter and listing client
first: older clients with exhaustive Card kind decoders reject mixed listings
containing the new kinds. Once new Cards exist, disabling writes alone does
not make an older binary safe. Keep the compatible readers in service, or
isolate the affected database during recovery.
