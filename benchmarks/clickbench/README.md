# Wyrd Bifrost — ClickBench Suite

Official self-contained [ClickHouse ClickBench](https://benchmark.clickhouse.com/) suite for Wyrd Bifrost (`tuned: no`, Apache Iceberg + Vortex).

## Files

- [`benchmark.sh`](benchmark.sh) — Self-contained runner supporting both official production submissions (zero env vars) and local `mise` development runs.
- [`create.sql`](create.sql) — Canonical 105-column `hits` schema normalized for Apache Iceberg (`bifrost.datasets.hits`).
- [`queries.sql`](queries.sql) — Exact 43 canonical ClickBench SQL queries (`Q00`–`Q42`, one per line).

## Official Submission Run (e.g., AWS `c6a.4xlarge`)

Run with zero environment variables on a clean host (root recommended so OS page caches are dropped before cold queries):

```bash
./benchmarks/clickbench/benchmark.sh
```

What this does:
1. Resolves installed `wyrd-server` and `capacity` (or fetches the pinned `WYRD_VERSION`, default `latest`).
2. Uses full native host CPU and memory (`tuned: no`, no `WYRD_CPU_LIMIT` override).
3. Downloads ClickBench's official 100-file partitioned Parquet dataset (`hits_{0..99}.parquet`, 99,997,497 rows) into `~/.cache/wyrd/clickbench/hits_partitioned` if absent.
4. Starts an isolated PostgreSQL instance (unless `DATABASE_URL` is already provided) and `wyrd-server`, ingests all 100M rows into `bifrost.datasets.hits`, drops OS page caches when running as root, and restarts `wyrd-server`.
5. Runs all 43 queries for `TRIES=3` runs each (1 cold + 2 hot).
6. Writes the ClickBench submission JSON to `benchmarks/clickbench/results/<machine>.json` alongside `result.json` and `summary.md` under `target/benchmarks/clickbench/<timestamp>/`.

## Local Development Runs (via `mise`)

`mise run benchmark:bifrost:clickbench` builds `target/profiling/dist/{wyrd-server,capacity}` (`bench:build`) and invokes `benchmarks/clickbench/benchmark.sh` with the local 16-vCPU / 32-GiB pod override (`WYRD_CPU_LIMIT=16`, `WYRD_MEMORY_LIMIT_BYTES=34359738368`):

```bash
# 1-file (~1M row) smoke with DataFusion result verification
mise run benchmark:bifrost:clickbench -- --files 1 --verify --allow-dirty

# Full 100M-row run, saving reusable state for fast follow-up query runs
mise run benchmark:bifrost:clickbench -- --keep-state /tmp/clickbench-state-100 --verify

# Fast query-only run reusing pre-loaded state + CPU profiling on selected queries
mise run benchmark:bifrost:clickbench -- --reuse-state /tmp/clickbench-state-100 --queries 20,28,33 --profile cpu --allow-dirty
```

## Environment Variables

| Variable | Default | Purpose |
|---|---|---|
| `WYRD_VERSION` | `latest` | Pinned release tag to download when binaries are not installed |
| `WYRD_CAPACITY_BIN` | auto | Override path to `capacity` binary |
| `WYRD_SERVER_BIN` | auto | Override path to `wyrd-server` binary |
| `WYRD_CPU_LIMIT` | unset | Optional vCPU cap (forwarded as `WYRD_BIFROST_EFFECTIVE_CPU`) |
| `WYRD_MEMORY_LIMIT_BYTES` | unset | Optional memory cap in bytes (forwarded as `WYRD_BIFROST_PROCESS_MEMORY_LIMIT_BYTES`) |
| `DATABASE_URL` | unset | Existing PostgreSQL DSN; if unset, wraps with `scripts/postgres/with-test-postgres.sh` |
| `TRIES` / `CLICKBENCH_RUNS` | `3` | Runs per query (1 cold + 2 hot) |
| `CLICKBENCH_DATA_DIR` | `~/.cache/wyrd/clickbench/hits_partitioned` | Parquet partition cache directory |
| `CLICKBENCH_RESULTS_DIR` | `benchmarks/clickbench/results` | Destination directory for `<machine>.json` |
| `CLICKBENCH_MACHINE` | auto | Machine label for `results/<machine>.json` (auto-detects EC2 instance type) |
| `CLICKBENCH_FILES` | unset (`100`) | Partition count (`--files`) |
| `CLICKBENCH_QUERIES` | unset (all 43) | Comma-separated query indices (`--queries`) |
| `CLICKBENCH_REUSE_STATE` | unset | Pre-loaded state directory (`--reuse-state`) |
| `CLICKBENCH_VERIFY` | `0` | Set `1` to enable `--verify` |
| `CLICKBENCH_PROFILE` | unset | Profiling mode (`cpu`, `heap`, or `both`) |
| `CLICKBENCH_ALLOW_DIRTY` | `0` | Set `1` to allow a dirty git tree (`--allow-dirty`) |
| `CLICKBENCH_EXTRA_ARGS` | unset | Extra flags forwarded to `capacity clickbench` |
