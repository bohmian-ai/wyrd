# Bifrost build timings: `post-5crate`

- Layout: split (bifrost-storage, bifrost-ingest, bifrost-forge, bifrost-execution, bifrost-oracle)
- HEAD: `3a182d8e57f7487d84a599a3bc52372539f95bc7` with 309 dirty paths
- Toolchain: cargo 1.99.0 (5f94df478 2026-08-27); cargo-nextest 0.9.143 (60fa45f63 2026-08-04)
- Linker: rust-lld: LLD 23.1.1 (/checkout/src/llvm-project/llvm 1b9c0d5ff9bbe7634aead059efe6b11a7eeba145) (compatible with GNU linkers)
- Release env: {'RUSTFLAGS': '-C force-frame-pointers=yes -C target-cpu=x86-64-v3', 'CARGO_PROFILE_RELEASE_DEBUG': 'line-tables-only', 'CARGO_PROFILE_RELEASE_CODEGEN_UNITS': '64', 'CARGO_PROFILE_RELEASE_INCREMENTAL': 'true', 'CARGO_PROFILE_RELEASE_LTO': 'off'}
- Host: AMD Ryzen 9 9950X 16-Core Processor, 32 logical CPUs, 92.0 GiB, Linux-7.1.5-76070105-generic-x86_64-with-glibc2.39
- Method: one warm-up and 5 timed samples per class against the warm target directory; edit classes time edit-to-completion and restore and SHA-256-verify the source after every sample. `warm_test_compile` touches each package's `src/lib.rs` (bytes unchanged) before compiling. Focused unit tests enable the owning package's `test-support` feature, which its inline tests require. Cargo timing HTML is the last sample's. Release classes run `bench:build:release` with `WYRD_BENCH_BUILD_TIMINGS=1` and parse every sample's Cargo timing report.

| Class | Median s | Min s | Max s | Samples s | Recompiled crates |
|---|---:|---:|---:|---|---|
| `warm_noop_check` | 0.31 | 0.28 | 0.32 | 0.31, 0.30, 0.32, 0.31, 0.28 | none |
| `engine_private_edit` | 6.80 | 5.88 | 9.86 | 6.88, 6.80, 6.25, 5.88, 9.86 | bifrost-storage |
| `scan_private_edit` | 13.20 | 11.83 | 15.06 | 15.06, 14.46, 13.20, 12.42, 11.83 | bifrost-execution |
| `fused_private_edit` | 14.17 | 12.56 | 16.19 | 14.17, 16.19, 13.46, 12.56, 15.08 | bifrost-execution |
| `oracle_test_only_edit` | 12.46 | 11.72 | 14.18 | 11.72, 14.09, 12.46, 12.04, 14.18 | bifrost-execution |
| `scribe_private_edit` | 5.82 | 5.29 | 9.14 | 5.29, 5.39, 9.14, 7.27, 5.82 | bifrost-ingest |
| `forge_private_edit` | 6.07 | 5.52 | 6.51 | 6.51, 6.20, 5.79, 6.07, 5.52 | bifrost-forge |
| `server_only_edit` | 18.66 | 14.20 | 23.42 | 14.20, 18.66, 23.42, 15.91, 22.91 | wyrd-server |
| `warm_test_compile` | 23.64 | 21.40 | 32.68 | 32.68, 24.52, 23.64, 22.56, 21.40 | bifrost-execution, bifrost-forge, bifrost-ingest, bifrost-oracle, bifrost-storage |
| `release_bench_rebuild_engine` | 24.23 | 20.60 | 28.82 | 23.81, 24.23, 28.82, 25.74, 20.60 | bifrost-execution, bifrost-forge, bifrost-ingest, bifrost-oracle, bifrost-storage, wyrd-server |
| `release_bench_rebuild_scan` | 24.47 | 18.36 | 29.42 | 25.07, 24.47, 29.42, 23.49, 18.36 | bifrost-execution, bifrost-oracle, wyrd-server |
| `release_bench_rebuild_fused` | 20.14 | 17.09 | 21.95 | 21.95, 18.19, 20.47, 17.09, 20.14 | bifrost-execution, bifrost-oracle, wyrd-server |
| `release_bench_rebuild_non_inline` | 23.18 | 22.05 | 28.83 | 24.13, 22.30, 28.83, 23.18, 22.05 | bifrost-execution, bifrost-oracle, wyrd-server |

Per-unit release medians, seconds from build start (`rmeta_time` is relative to the unit's start):

| Class | Unit | Start | Duration | rmeta | Overlap with server lib | Gap after server lib |
|---|---|---:|---:|---:|---:|---:|
| `release_bench_rebuild_engine` | `bifrost_execution` | 1.50 | 6.78 | 2.83 | 1.85 | - |
| `release_bench_rebuild_engine` | `bifrost_forge` | 1.49 | 1.36 | 0.98 | 0.00 | - |
| `release_bench_rebuild_engine` | `bifrost_ingest` | 1.50 | 2.06 | 1.23 | 0.00 | - |
| `release_bench_rebuild_engine` | `bifrost_oracle` | 4.33 | 2.36 | 1.72 | 0.60 | - |
| `release_bench_rebuild_engine` | `bifrost_storage` | 0.33 | 1.83 | 1.16 | 0.00 | - |
| `release_bench_rebuild_engine` | `wyrd_server_bin` | 18.05 | 7.13 | - | - | 0.00 |
| `release_bench_rebuild_engine` | `wyrd_server_lib` | 6.04 | 9.44 | 7.11 | - | - |
| `release_bench_rebuild_scan` | `bifrost_execution` | 0.34 | 4.19 | 2.30 | 0.34 | - |
| `release_bench_rebuild_scan` | `bifrost_oracle` | 2.66 | 2.34 | 1.49 | 0.77 | - |
| `release_bench_rebuild_scan` | `wyrd_server_bin` | 13.14 | 11.58 | - | - | 0.00 |
| `release_bench_rebuild_scan` | `wyrd_server_lib` | 4.18 | 8.90 | 6.81 | - | - |
| `release_bench_rebuild_fused` | `bifrost_execution` | 0.34 | 4.22 | 2.33 | 0.30 | - |
| `release_bench_rebuild_fused` | `bifrost_oracle` | 2.68 | 2.19 | 1.55 | 0.60 | - |
| `release_bench_rebuild_fused` | `wyrd_server_bin` | 12.80 | 7.47 | - | - | 0.00 |
| `release_bench_rebuild_fused` | `wyrd_server_lib` | 4.26 | 8.54 | 6.83 | - | - |
| `release_bench_rebuild_non_inline` | `bifrost_execution` | 0.33 | 4.28 | 2.32 | 0.43 | - |
| `release_bench_rebuild_non_inline` | `bifrost_oracle` | 2.66 | 2.17 | 1.47 | 0.67 | - |
| `release_bench_rebuild_non_inline` | `wyrd_server_bin` | 13.04 | 9.92 | - | - | 0.00 |
| `release_bench_rebuild_non_inline` | `wyrd_server_lib` | 4.16 | 8.83 | 6.85 | - | - |
