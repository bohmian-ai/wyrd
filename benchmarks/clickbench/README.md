# Wyrd Bifrost — ClickBench Suite

ClickHouse ClickBench runner for Wyrd Bifrost (`tuned: no`, Apache Iceberg + Vortex).

## Files

- [`benchmark.sh`](benchmark.sh) — ClickBench runner supporting standalone runs (zero env vars) and local `mise` runs.
- [`flush-caches.sh`](flush-caches.sh) — OS page-cache flush helper (global `/proc/sys/vm/drop_caches` when root or passwordless `sudo`; verified per-file `fsync` + `POSIX_FADV_DONTNEED` + `mincore(2)` zero-resident check when unprivileged on Linux; set `CLICKBENCH_REQUIRE_GLOBAL_CACHE_DROP=1` to fail closed unless global kernel drop is available).
- [`create.sql`](create.sql) — Canonical 105-column `hits` schema (`NOT NULL`, sorted by `CounterID, EventDate, UserID, EventTime, WatchID`, zero Bloom filters in `tuned: no`).
- [`queries.sql`](queries.sql) — Single canonical copy of the 43 ClickBench SQL queries (`Q00`–`Q42`, one per line, embedded directly by `capacity clickbench`).

## Standalone / Official Run (e.g., AWS `c6a.4xlarge` as root)

```bash
CLICKBENCH_REQUIRE_GLOBAL_CACHE_DROP=1 ./benchmarks/clickbench/benchmark.sh
```

What this does:
1. Resolves installed `capacity` and adjacent `wyrd-server` (or local `target/profiling/dist`).
2. Uses full native host CPU and memory (`tuned: no`, zero Bloom filters, 5-column sort key).
3. Downloads ClickBench's official monolithic Parquet dataset (`hits.parquet`, 99,997,497 rows) into `~/.cache/wyrd/clickbench/hits_single` if absent and runs `sync` outside the timed load window.
4. Starts an isolated PostgreSQL catalog (unless `DATABASE_URL` is provided) and `wyrd-server`, ingests all 99,997,497 rows into `bifrost.datasets.hits` with `SELECT COUNT(*)` + `fsync` + `sync` inside the timed load window, and enforces the `99,997,497`-row and `>= 5 GB` partial-load guards.
5. Measures cold `startup_time` (median of 3 adjusted cold restarts polling `SELECT 1` every 10 ms minus fastest of 3 warm checks and half the polling gap).
6. For every query (`Q00`–`Q42`), stops `wyrd-server`, flushes OS page caches via `flush-caches.sh` (covering both object storage and `.wyrd` workdir), restarts `wyrd-server`, and runs `TRIES=3` repetitions (1 true cold + 2 hot).
7. Measures final on-disk `data_size` after Q42 before shutdown and writes dated ClickBench JSON to `benchmarks/clickbench/results/YYYYMMDD/<machine>.json` (only for clean, full, unprofiled `dist` runs).

## Local Development Runs (via `mise`)

`mise run benchmark:bifrost:clickbench` builds `target/profiling/dist/{wyrd-server,capacity}` (`bench:build`) and enforces a fail-closed Linux cgroup + SMT-pinned affinity of **16 vCPUs (8 physical cores × 2 SMT threads) and 32 GiB RAM** (`MemoryMax=34359738368`, `MemorySwapMax=0`) for both writes and reads, verifying `Cpus_allowed_list`, `sched_getaffinity`, `memory.max`, and `memory.swap.max` inside the exact execution scope before launching `capacity`.

> **Catalog PostgreSQL scope note:** When `DATABASE_URL` is unset, `benchmark.sh` wraps execution with `scripts/postgres/with-test-postgres.sh`, which runs a Docker PostgreSQL metadata catalog (`tmpfs`) outside the `wyrd-server` cgroup and across restarts (all table data, Iceberg manifests, and WAL live under `wyrd-server`'s disk-backed storage/workdir). For an official production ClickBench submission, run on a dedicated host with root `/proc/sys/vm/drop_caches` (`CLICKBENCH_REQUIRE_GLOBAL_CACHE_DROP=1`) and a disk-backed PostgreSQL catalog included in the host lifecycle.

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
| `CLICKBENCH_DATA_DIR` | `~/.cache/wyrd/clickbench/hits_single` | Monolithic `hits.parquet` cache directory |
| `CLICKBENCH_RESULTS_DIR` | `benchmarks/clickbench/results` | Destination directory for `<machine>.json` |
| `CLICKBENCH_MACHINE` | auto | Machine label for `results/<machine>.json` (auto-detects EC2 instance type) |
| `CLICKBENCH_FILES` | unset (`100`) | Partition count (`--files`; `< 100` uses partitioned smoke subset) |
| `CLICKBENCH_QUERIES` | unset (all 43) | Comma-separated query indices (`--queries`) |
| `CLICKBENCH_REUSE_STATE` | unset | Pre-loaded state directory (`--reuse-state`) |
| `CLICKBENCH_VERIFY` | `0` | Set `1` to enable `--verify` |
| `CLICKBENCH_PROFILE` | unset | Profiling mode (`cpu` or `heap`) |
| `CLICKBENCH_LINUX_CGROUP_CAP` | `0` (`1` via `mise`) | Enforce `MemoryMax` + SMT-paired `taskset` on Linux for reads and writes |
| `CLICKBENCH_ALLOW_DIRTY` | `0` | Set `1` to allow a dirty git tree (`--allow-dirty`) |
| `CLICKBENCH_EXTRA_ARGS` | unset | Extra flags forwarded to `capacity clickbench` |
