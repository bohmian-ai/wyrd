# Deployment and Release

This document defines Wyrd's supported deployment topologies, configuration
authority, network boundaries, database lifecycle, and safe release contract.

## Supported topologies

`wyrd-server` is the only external serving surface. One logical Wyrd server may
contain multiple replicas and role-targeted pods behind one ingress.

| Topology | Tenant model | Required properties |
|---|---|---|
| Self-hosted | One or more tenants selected by the operator | One logical ingress, durable Postgres, durable object storage, persistent Scribe and Oracle audit volumes, explicit backup and recovery objectives |
| Cloud SaaS | Multi-tenant | Shared serving fleet with full tenant separation in identity, RLS, object paths, encryption, resource admission, audit, telemetry, and generated artifacts |
| Enterprise cloud | One tenant per deployment | The same server and protocol contracts, isolated storage and keys, and no in-tree commercial feature or compatibility fork |

Every topology keeps the platform login and pool. Self-hosted deployments
provision and recover tenants through it, Cloud SaaS keeps it a small audited
pool, and enterprise cloud holds it as a break-glass credential.

Replicas may enable a subset of server roles through the canonical target
configuration. Targeting changes activated subsystems and resource ownership;
it does not create another public service, protocol, or durable contract.

The ingress (the load balancer or reverse proxy in front of `wyrd-server`)
owns public addressability, request-size and connection bounds, rate limiting, and external TLS termination when TLS is not terminated
by `wyrd-server`. It does not establish tenant identity, reinterpret Wyrd
errors, retry non-idempotent writes, or buffer an unbounded query stream.

## Network and TLS boundaries

- Every external connection uses TLS. Plaintext listeners are confined to
  loopback development or a mutually authenticated, policy-enforced local
  transport boundary.
- Ingress-to-server transport is authenticated and encrypted. Forwarded client
  identity metadata is advisory; the Wyrd token remains authoritative.
- Replica-to-replica Bifrost traffic uses mutual TLS from one dedicated
  cluster CA with the fixed `wyrd-peer` identity, and every private operation
  is checked against the receiver's own state, per
  `../wyrd-security-posture.md`. The CA private key never enters a pod; pods
  mount only `ca.crt` and the shared `tls.crt`/`tls.key` at
  `WYRD_PEER_TLS_DIR`. Each replica publishes its own route through
  `WYRD_PEER_ADDRESS` (in Kubernetes, `$(POD_IP):50052` from
  `status.podIP`), and network policy admits the private port only from other
  Wyrd peer pods. Peer TLS grants no tenant identity.
- Postgres, object storage, secret providers, OIDC/JWKS endpoints, and audit
  anchors use certificate verification and explicit trust roots.
- Network policy restricts data-plane pods to required peers and dependencies.
  Source egress passes through the SSRF-screened adapter path and cannot use
  unrestricted platform-network access.
- Health, metrics, profiling, and administrative endpoints are independently
  authenticated or restricted to the operations network. They never expose
  secrets, tokens, query payloads, or tenant labels with unbounded cardinality.

## Configuration authority

Typed Rust configuration is the source of truth. Environment variables,
mounted secret files, and deployment manifests are projections into that typed
model; documentation does not define aliases that the model does not accept.

Configuration follows these rules:

1. Each setting has one canonical name, type, unit, owner, default behavior,
   validation rule, and reload classification.
2. Secrets are referenced by a secret-provider identity or mounted path and
   are redacted before logging. A secret value never appears in general
   configuration output.
3. Unknown keys, malformed values, zero or overflowed capacities, incoherent
   budgets, missing production secrets, and unsafe combinations fail startup.
4. Static values that affect storage identity, tenancy, durable formats,
   encryption, or resource geometry require a controlled restart. Dynamic
   reload is allowed only for settings whose owner defines atomic validation,
   activation, rollback, and observability.
5. Every replica emits a redacted configuration fingerprint. Replicas assigned
   the same role must agree on contract-critical values before they become
   ready.
6. Deployment tooling renders and validates configuration before rollout. It
   never silently clamps a value or falls back from a production provider to a
   local emulator.

`WYRD_DATABASE_URL` is the only required Postgres DSN in every server mode.
`WYRD_PLATFORM_DATABASE_URL` is optional and defaults to it. Operators create
every login; Wyrd creates no role and grants nothing to a named role. The
platform login runs `wyrd-server migrate` and so owns every Wyrd object.
Local and small self-hosted deployments may use one ordinary login for both;
the pool, not the login, then decides scope, so a compromise of the serving
process reaches every tenant. Production sets both URLs to separate logins:
the tenant login is not the owner, so row-level security confines it to the
bound tenant even if it sets the operator flag. Boot refuses a superuser or
`BYPASSRLS` login, a platform login that does not own Wyrd's objects, and,
with two logins, a tenant login that owns them or holds `TRUNCATE`,
`REFERENCES`, or `TRIGGER`. There is no embedded database.

Unsuffixed `WYRD_DB_*` variables tune the tenant pool. `_MIGRATOR` and
`_PLATFORM_ADMIN` suffixes tune the one-off migration pool and the platform
pool. Missing suffixed values use that role's typed defaults; they do not
inherit the application value.

### Stored-secret encryption

`[kms]` is the one typed configuration of the `WyrdKms` wrapping backend that
every recoverable stored secret uses. Its canonical environment projections
are `WYRD_KMS_*`; no other key setting, alias, or fallback exists.

| Setting | Environment | Meaning |
|---|---|---|
| `backend` | `WYRD_KMS_BACKEND` | `file`, `memory`, `gcp_kms`, `aws_kms`, or `vault_transit`; required |
| `active_key` | `WYRD_KMS_ACTIVE_KEY` | Logical reference new envelopes are wrapped under; required |
| `retained_keys` | `WYRD_KMS_RETAINED_KEYS` (comma-separated) | References still allowed to open existing envelopes |
| `key_dir` | `WYRD_KMS_KEY_DIR` | `file` only: directory of owner-only base64 32-byte key files named by reference |
| `endpoint` | `WYRD_KMS_ENDPOINT` | Remote API base URL; required for `vault_transit`, optional override for the cloud backends |
| `vault_mount` | `WYRD_KMS_VAULT_MOUNT` | `vault_transit` only: Transit mount, default `transit` |
| `vault_namespace` | `WYRD_KMS_VAULT_NAMESPACE` | `vault_transit` only: optional Enterprise namespace |
| `vault_token_file` | `WYRD_KMS_VAULT_TOKEN_FILE` | `vault_transit` only: owner-only token file, re-read per request |
| — | `WYRD_KMS_VAULT_TOKEN` | `vault_transit` only: inline token; environment only, exclusive with the file |

References are key names for `file`, `memory`, and `vault_transit`, CryptoKey
resource names (no version) for `gcp_kms`, and key ARNs (not aliases) for
`aws_kms`. GCP and AWS authenticate with the provider's standard workload
credentials (application default credentials or metadata server; the AWS
environment, web-identity, container, or instance chain), refreshed by the
provider client. Startup refuses an unknown backend, a missing or malformed
reference, an active key repeated as retained, settings that do not apply to
the selected backend, an unreadable or non-owner-only key file, both Vault
token forms, `memory` in production, and a non-`https` endpoint in
production. `memory` is explicit and ephemeral: losing the process loses every
envelope it wrote. Diagnostics name the setting, never its value, path, token,
or key. Backend identity and allowed-key changes are static and roll out by
controlled restart; no tenant or administrator action can grant the server
another key. Activating a replacement moves no stored envelope:
after every writer runs the new configuration, a platform administrator
repeats the explicit routine or recovery maintenance pass
(`POST /platform/stored-secrets/maintenance`, `wyrd platform stored-secrets
maintain`) until it reports nothing remaining.

### Human setup and acquisition configuration

`wyrd-server setup --tenant acme --server URL --admin-username alice` requires a
hidden password prompt or `--admin-password-stdin`; optional `--admin-email` is
unverified. Noninteractive callers provide username and secret stdin before a
claim is made. Passwords never enter argv or configuration dumps. Setup activates
only a usable named human admin through existing provisioning and retains separate
automation/recovery credentials. Output includes login URL/username, never password.
Completed reruns report safe status without duplicate admins/password resets;
interrupted setup uses existing operator-authorized recovery and cannot activate
ownerless. Setup/password login and local CLI device approval work without SMTP/IdP.

Private defaults are `password_enabled=true`, `signup_enabled=false`, no relay or
social credentials. Use existing revisioned platform login-settings and mail
management to enable acquisition, never another config source or Node secret.
Local public signup requires password/signup enabled plus configured SMTP; public
email verification is mandatory, not a bypass setting. Google/GitHub acquisition
also needs a verified contact (validated provider proof, or bound Wyrd email proof);
provider proof can permit social creation without SMTP. Returning social login and
bearer invitation acceptance do not require verified email. Root creation is offered
only while a method is usable; operator settings explain missing prerequisites.

Configure the existing generic SMTP relay with explicit host, port, TLS mode,
sender and optional credentials sealed through `WyrdKms`; test-send before use. Prefer validated
STARTTLS or TLS, plaintext only for an explicitly trusted local relay. No mail
credentials are bundled. Without SMTP, hide local signup, workspace discovery and
reset requests while copied invitations, setup, password login, administrator-issued
reset and CLI device login remain available. Setup/invited contacts require separate
verification for discovery/recovery. Removing SMTP disables dependent starts, not
login or valid issued reset-code redemption; signed proofs retain their deadline
while signup/their method remain enabled. Reset sends are bounded transient work,
not durable delivery: after a crash the user requests again. Invitations/test-send
report relay outcomes; public discovery/reset requests conceal account-specific
outcomes. Discovery returns verified workspace links only and still requires login.

Trusted ingress IP/CIDRs and client-address header are deployment configuration;
ignore headers from untrusted peers, normalize mapped IPv4, group IPv6 `/64` and
refuse missing signup source. Preserve revision-5 optional Turnstile settings,
`WyrdKms`-sealed secret and site key, and per-identity owned-workspace cap (default 3);
there is no mandatory challenge or deployment-wide cap. Current policy is rechecked
in Rust, and no new Node credential/encryption configuration is introduced.

## Browser-session deployment

First-party UI sessions are Rust-owned and persisted by digest in the existing
Postgres database. Node forwards the selected tenant's opaque cookie and public
origin; it needs no separate OAuth client credential or cookie-encryption key.
No UI-specific environment variable, secret file, bootstrap step, session
service, Redis instance or sticky routing is required. This does not remove
existing server signing keys, stored-secret wrapping keys, database credentials or external-provider
client configuration.

Every replica uses the existing database authority. Replacing either a Rust or
Node container, or restarting a native installation, preserves unexpired,
unrevoked sessions without sharing new Node secrets. Expiry and revocation are
checked server-side; unavailable Postgres produces an unavailable response,
never an anonymous or cached success. Headless server, CLI and SDK deployments
require no UI-session configuration. Production TLS and host-only Secure/
HttpOnly/SameSite cookies remain required; the existing loopback-only native
development exception does not authorize public plaintext deployment.

## Database logins and connection budget

| Login | Lifetime | Purpose |
|---|---|---|
| platform (`WYRD_PLATFORM_DATABASE_URL`, else `WYRD_DATABASE_URL`) | `wyrd-server migrate` and runtime | Owns every Wyrd object; audited cross-tenant operator sessions (`app.operator=on`) through `OperatorPool`; Bifrost Iceberg catalog |
| tenant (`WYRD_DATABASE_URL`) | Runtime | Tenant-scoped RLS traffic through `TenantConn`; the platform login itself in a one-login deployment |

The deployment connection budget is:

```text
replicas * (app_max + platform_admin_max)
  + concurrent_migrator_max
  + database_reserved
  <= postgres_max_connections
```

`database_reserved` is an explicit operator decision that covers administration,
replication, monitoring, failover, and extension roles. Capacity validation
uses the maximum replicas permitted by autoscaling or rollout surge, not the
steady replica count.

Transaction-mode PgBouncer requires statement-cache capacity `0` on every pool
routed through it. Tenant binding remains transaction-local. Session-scoped
state, session advisory locks, and `LISTEN`/`NOTIFY` are not used on a
transaction-pooled path.

## Persistent storage placement

- Postgres and object storage are authoritative durable systems and are not
  placed on an ephemeral pod filesystem.
- Every Scribe replica has stable node identity and a persistent local volume
  for WAL and durable staged runs. Rescheduling without that volume is a node
  loss and invokes recovery; it is not a clean restart.
- Oracle has a bounded, encrypted scratch volume for spill. Spill is disposable
  after query termination; Oracle keeps no durable local audit state.
- Audit history is written to retained `bifrost.system.audit_log` through the
  process Scribe outbox and Scribe. No pod holds durable local audit state;
  writes Scribe has not acknowledged are lost on abrupt process death or an
  expired shutdown deadline, and that loss is counted.
- Forge requires no local scratch volume: managed compaction does not enable
  DataFusion disk spilling. Its pod memory limit remains the final physical
  boundary behind estimated-memory admission.
- Volume purpose, tenant/table path grammar, encryption, capacity, inode
  budget, cleanup owner, and alert thresholds are explicit. A volume cannot be
  shared across incompatible purposes merely to increase apparent free space.

## Migration contract

Migrations are immutable, ordered, idempotent where re-entry is required, and
executed by `wyrd-server migrate` as the platform login, which must be able
to create schemas in the database. Serving processes never run DDL.

The deployment migration lease is one Postgres advisory lock for the physical
migration domain: the connected Postgres cluster/database plus the fixed
`platform`, `wyrd`, and `vala` schema set. Every release, blue/green slot, and
replica targeting that database derives the same lock key; a deployment name
or caller-controlled identifier never changes it. One dedicated direct
migrator session holds the lock for checksum verification, migration, and
post-migration validation. The migrator path bypasses transaction-mode
PgBouncer; losing the session loses the lock and fails the gate. A contender
does not wait unboundedly or serve against an intermediate schema.

The release pipeline must:

1. Back up and verify the recovery point required by the deployment's recovery
   contract.
2. Acquire one deployment-scoped migration lease.
3. Verify the source schema and application compatibility range.
4. Apply `wyrd_sql::migrate`, then `vala_sql::migrate`, so tenant-aware
   `vala.*` rows can reference Wyrd control-plane state. Skald has no step.
5. Verify schema invariants, RLS policies, role grants, required sentinels, and
   migration checksums.
6. Exit the migrate process. Application replicas re-verify migration
   versions, checksums, login posture, and forced RLS before becoming ready.

Schema changes use expand-and-contract when old and new replicas overlap.
During the overlap window, writers emit a representation readable by both
versions, readers tolerate the declared old representation, and no destructive
contract step occurs. Contracting a column, index, table, object format, or
wire field is a separate release after every supported old replica and worker
has drained.

A migration rollback is permitted only when a tested down migration preserves
all accepted data and audit evidence. Otherwise rollback means restoring the
verified backup and reconciling object storage under the recovery procedure.
Destructive best-effort SQL is not rollback.

## Rollout and version skew

Every build publishes an immutable version and contract fingerprint covering
wire protocols, durable schemas, Bifrost internal RPCs and peer contexts,
storage formats, and configuration schema.

The signed release manifest uses this versioned envelope:

```yaml
apiVersion: wyrd.release/v1
kind: ReleaseManifest
spec: { ... }
```

An unknown `apiVersion`, kind, field, or required-contract variant fails
closed. The manifest is stored beside the immutable artifact and contains:

- artifact digest and build identity;
- public schema/stub digest;
- ordered Wyrd and Vala migration-registry digests;
- configuration-schema digest;
- Bifrost RPC, peer-context, WAL, staged-run footer, claim-record, Parquet-layout,
  and Iceberg operation versions;
- minimum and maximum compatible peer/application versions for each contract;
- irreversible-format boundary; and
- provenance signature and verification identity.

Release tooling derives those values from owning sources and rejects a manual
override. The deployment gate verifies the signature, artifact digest,
database migration digests, live peer versions, configured role set, and every
declared compatibility interval before surge starts. Overlap is permitted only
when both manifests mutually accept the other version for every shared
contract. Missing or one-sided compatibility fails closed.

The official images (`docker/official/{debian,rocky}/Dockerfile`) run
`wyrd-server`, the production UI's Node BFF, and nginx; the exit of any one
stops the container. nginx serves HTTP on 8080, proxying the server's routes
(`/v1`, `/v1beta`, `/auth`, `/platform`, `/mcp`, `/.well-known`,
`/openapi.json`, `/healthz`, `/readyz`) to the server's loopback listener and
every other path to the BFF, and gRPC on 50051. Exact `/platform` and
`/platform/ui` plus its subtree are explicit page/action exceptions to that prefix
rule, routed to the BFF with exact matches and a `^~ /platform/ui/` prefix
that takes precedence over the Rust API regex. All other `/platform/*`
paths, including `/platform/browser/*`, remain Rust-owned; paths are not rewritten
and no `admin` alias or content-negotiation routing is used. Each copies a Linux server
bundle and compiles nothing; the image supplies Node.js from the pinned
official Node image. Release publishes `bohmian/wyrd:<distro>-<arch>-<version>`
for debian on amd64 and arm64 and rocky on amd64 only, each built on a native
runner from the bundle its build job recorded, then the multi-arch tags
`<distro>-<version>` and `<distro>-latest`, with debian also as `<version>` and
`latest`. A bundle links the glibc of the system that builds it, so release
builds the gnu bundles on Ubuntu 22.04 runners (glibc 2.35) and the rocky
bundle in a Rocky Linux 9 job container (glibc 2.34). The debian image is
Debian 13 (glibc 2.41), so it also runs a bundle built on any Linux host whose
glibc is no newer; the rocky image runs only a bundle built on Rocky 9.

No Wyrd image has been published yet. Until the first release, image
acceptance builds the debian image on Linux with `scripts/build.sh image` from
the reviewed commit and pins that exact build by its immutable local image ID,
recording the ID and source commit. The first release repeats the same image
journeys against the published registry digest named in its manifest.

- The ingress and peers reject protocol versions outside their declared
  compatibility set before payload decoding.
- Adjacent application versions may overlap only when the release manifest
  proves compatible database, object, wire, and peer contracts.
- Background workers, leases, tasks, staged runs, and query fragments retain
  explicit format or protocol versions. A new worker cannot claim work it
  cannot decode; an old worker cannot claim work whose writer requires newer
  semantics.
- Rollout proceeds by role and limits unavailable capacity so Scribe admission,
  Oracle interactive capacity, Forge lease progress, and Scribe outbox writes remain
  within their service objectives.
- Readiness is removed before connection drain. Shutdown stops new admission,
  cancels or hands off bounded work according to its owner, waits for durable
  settlement, and then releases runtime and volumes.
- Automatic rollback stops when the new release has emitted an irreversible
  durable format or contract. The incident commander then chooses roll-forward
  remediation or verified restore; deployment automation does not guess.

## Local server bundles

Native local servers run on three targets: `aarch64-apple-darwin`,
`x86_64-unknown-linux-gnu`, and `aarch64-unknown-linux-gnu`; Intel macOS is
not supported. Each release publishes `wyrd-server-<target>.tar.gz` for those
targets and for `x86_64-unknown-linux-gnu-rocky`, which only the rocky image
uses, each built by `scripts/build.sh bundle` on its target system and
holding `wyrd-server` and the production UI under `ui/`: the React Router v7
build (the Node listener `build/index.js`, the server bundle
`build/server/index.js`, and client assets under `build/client/`),
`package.json`, and production `node_modules`, including the packed `wyrd-ai`
SDK and the target's native addon; no Node.js executable. The bundle step loads the server bundle and its runtime
dependencies once before publishing. The release also publishes
`checksums.txt` and `checksums.txt.sig`: a raw Ed25519 signature over the
checksums made with the `WYRD_RELEASE_SIGNING_KEY` release secret.
Publication refuses a secret whose public half differs from the key the CLI
embeds (`crates/wyrd/wyrd-cli/src/server/release-signing-key.pem`).
`wyrd server install` selects the highest stable, non-draft `v<semver>`
release, refuses one outside the CLI's caret-compatible version line, and
verifies the signature and bundle digest before extracting into a staging
directory that becomes runnable only by an atomic rename and link swap; a
bundle without the server or the UI payload never replaces the current
installation. `wyrd init` runs the UI on the system Node.js (26 or
newer) at `WYRD_UI_BIND` (default `127.0.0.1:3000`), whose address is the
browser's public origin; the BFF forwards the browser's `/auth` requests to
the server.
Rotating the signing key requires a CLI release that embeds the new key.
`wyrd init` runs the installed bundle with inputs resolved as argument,
environment, saved `[dev]` setting, then prompt, saves them before any tenant
key is issued, and pins storage and Bifrost data to absolute paths so a restart
from any directory reuses the same tenant, key, and data. Ordinary `wyrd init`
starts no coding agent. Only the explicit `wyrd init guided` starts one
user-selected agent, after readiness and its MCP connection, on the terminal,
with the agent's own permissions and approvals. Wyrd owns that one child: it
reports the agent's exit and keeps serving, and on interruption or an
unexpected server or UI exit it stops and reaps the agent before the bounded
server and UI shutdown, then restores the terminal. It never stops other
editor or agent processes. Wyrd is not an agent runtime.

## Release evidence

A production release records:

- artifact identity and software bill of materials;
- signed provenance and vulnerability-policy result;
- configuration and contract fingerprints;
- migration rehearsal and checksum results;
- backup/restore qualification against the release;
- security-key and peer compatibility checks;
- targeted user journeys for enabled surfaces;
- Scribe recovery, Oracle cancellation/peer-loss, Forge reconciliation, and
  Scribe outbox write and loss evidence; and
- rollout owner, rollback boundary, and incident contacts.

Passing unit tests alone does not establish deployment readiness.
