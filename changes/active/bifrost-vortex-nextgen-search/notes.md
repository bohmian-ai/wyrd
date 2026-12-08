# Bifrost + Vortex Next-Gen Search — Design Notes

> **Status:** Early Design Notes (Exploratory — not yet an approved spec or implementation plan).
>
> **Companion Packet:** [../bifrost-vortex-nextgen-olap/plan.md](../bifrost-vortex-nextgen-olap/plan.md)
> **Experimental Standard:** [../../../agent_docs/experimental-design-implementation.md](../../../agent_docs/experimental-design-implementation.md)

---

## 1. Control Plane vs. Data Plane: Auto-Managed Embedded Postgres (Zero-Setup Standalone UX)

### Architectural Rationale (Why Keep Postgres for OLTP Control Plane)
- **OLAP / Search vs. OLTP have opposite physics:** Bifrost (immutable Vortex + Iceberg) is optimized for high-throughput append-only columnar analytics and search, not single-row mutable state transitions (`UPDATE`/`DELETE`/`UNIQUE`/`FOR UPDATE SKIP LOCKED`), cross-table ACID transactions, or high-frequency small commits (auth/RBAC, API key revocation, Cards/relationships, Verifier runs, Gateway admission, Iceberg CAS catalog pointers).
- **Industry precedent:** ClickHouse (ClickHouse Keeper + Postgres in Cloud), Snowflake (FoundationDB), and Databricks (Postgres/MySQL Unity Catalog) all keep a dedicated OLTP/coordination store separate from their columnar engine.
- **Goal:** Deliver a **zero-setup, Docker-free single-command standalone UX** (`wyrd-server`) without building a custom distributed metadata store or splitting into dual SQL dialects.

### Proposal: Auto-Managed Embedded Postgres (`~200 LOC`, `0` New Cargo Dependencies)

1. **Boot Behavior (Zero Impact on Production/SaaS):**
   - **`DATABASE_URL` set:** Completely bypassed; production/multi-replica/SaaS behavior is 100% unchanged.
   - **`DATABASE_URL` unset (standalone / local / benchmarks):** `wyrd-server` automatically boots a private local Postgres instance. Fail fast with a clear `WyrdError` if multi-replica/cluster mode is enabled without an explicit `DATABASE_URL`.

2. **Binary Resolution (`0` New Crates):**
   Reuse `wyrd-server`'s existing `reqwest`, `sha2`, `tar`/`flate2`, `tokio::process::Command`, and `sqlx` (do **not** add `pg_embed` or `postgresql_embedded`, avoiding transitive bloat and third-party binary mirrors):
   1. Check sibling `postgres/` directory next to `wyrd-server` (supports offline/air-gapped release bundles).
   2. Check local cache `~/.cache/wyrd/postgres/<pg-version>/<platform>/bin/`.
   3. Check matching Postgres major version on `PATH`.
   4. Otherwise, download once from a pinned Wyrd-hosted tarball (`linux-x86_64`, `linux-arm64`, `darwin-arm64`, ~30 MB each), verify pinned SHA-256, and unpack into `~/.cache/wyrd/postgres/`.

3. **Runtime Lifecycle (`crates/wyrd/wyrd-server/src/boot/embedded_postgres.rs`):**
   - **Data directory:** `<data-dir>/pgdata` (persisted across restarts).
   - **First run:** `initdb -D <pgdata> -U postgres --auth=trust --encoding=UTF8`, then bootstrap a **non-superuser** `wyrd` application role + create the `wyrd` database (required by `architecture/wyrd-security-posture.md:37`, which forbids server boot as a PostgreSQL superuser).
   - **Start:** Spawn `postgres` bound strictly to `127.0.0.1:<free-port>` (never externally reachable), wait for readiness, and pass `postgres://wyrd@127.0.0.1:<port>/wyrd` straight into existing `wyrd-sql` + `vala-sql` pool and migrations.
   - **Shutdown:** On `SIGTERM`/`SIGINT`, run `pg_ctl -D <pgdata> -m fast stop` with a bounded timeout; handle stale `postmaster.pid` cleanly on restart.
   - **Platform & security safety:** Reject UID 0 (`root`) with a clear error message (no credential switching, no `cfg(target_os)` gating — works identically across macOS arm64, Linux x86_64, and Linux arm64).

4. **Payoff:**
   - Standalone `wyrd-server` runs with zero Docker and zero manual Postgres install while keeping **100% one code path** (`wyrd-sql`, `vala-sql`, migrations, `LISTEN/NOTIFY`).
   - Benchmark harnesses (ClickBench, 1B Log Challenge) become 100% Docker-free.

---

## 2. 1 Billion Log Challenge — Plans & Architecture Notes *(To Be Discussed)*

*(Placeholder for upcoming design discussion on full-text / log search, indexing, ingest, storage footprint, and query latency targets for the 1 Billion Log Challenge.)*
