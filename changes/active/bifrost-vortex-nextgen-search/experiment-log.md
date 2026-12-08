# Wyrd Bifrost + Vortex Next-Gen Search — Experiment Log

> **Governing Standard:** [agent_docs/experimental-design-implementation.md](../../../agent_docs/experimental-design-implementation.md)
> **Authoritative Plan:** [plan.md](plan.md)
> **Machine-Readable Ledger:** [results/ledger.jsonl](results/ledger.jsonl)

---

## Competitive Reference Baselines (1B OTel Logs, `serenedb/searchbench`, `n2-standard-32`)

| Engine | Geomean *(lower = better)* | Load Time (s) | On-Disk Size (GB) | Source |
|---|---:|---:|---:|---|
| SereneDB | `1.11×` | `310` | `112` | `serenedb/searchbench` |
| ClickHouse-sorted | `2.24×` | `401` | `167` | `serenedb/searchbench` |
| Quickwit | `2.65×` | `6,735` | `128` | `serenedb/searchbench` |
| Elasticsearch (dsl) | `3.45×` | `11,911` | `153` | `serenedb/searchbench` |
| ClickHouse (unsorted) | `9.60×` | `395` | `190` | `serenedb/searchbench` |
| VictoriaLogs | `26.51×` | `5,565` | `50.2` | `serenedb/searchbench` |

---

## `S0` — Auto-Managed Embedded PG, SearchBench Harness & Control Baseline *(PRE-REGISTERED)*

- **Status:** Pre-registered (not yet executed).
- **Changed Variable:** Standalone Docker-free embedded Postgres (`wyrd-server/src/boot/embedded_postgres.rs`, non-superuser `wyrd` role + `wyrd` DB) + self-contained `benchmarks/searchbench/` adapter pinning upstream `serenedb/searchbench` commit and mapping all 92 queries.
- **Hypothesis:** Establishes reproducible `1M` / `100M` / `1B` control baseline (`S0`) before `wyrd.text.v1` indexing (`S1`), with unindexed full-text scans expected to be scan-bound on `Body` (providing clean baseline for `S1`–`S4b` ablations).
- **Measurements:** *(Pending `S0` execution.)*
- **Verdict:** *(Pending.)*
