# Bifrost build timings: `s005-varC-inc-cgu64`

- Layout: unsplit (vala-bifrost-redux)
- HEAD: `0233e98206a0ac5387a02f77e049616b45f0d818` with 48 dirty paths
- Toolchain: cargo 1.99.0 (5f94df478 2026-08-27); cargo-nextest 0.9.143 (60fa45f63 2026-08-04)
- Linker: rust-lld: LLD 23.1.1 (/checkout/src/llvm-project/llvm 1b9c0d5ff9bbe7634aead059efe6b11a7eeba145) (compatible with GNU linkers)
- Release env: {'RUSTFLAGS': '-C force-frame-pointers=yes -C target-cpu=x86-64-v3', 'CARGO_PROFILE_RELEASE_DEBUG': 'line-tables-only', 'CARGO_PROFILE_RELEASE_CODEGEN_UNITS': '64', 'CARGO_PROFILE_RELEASE_INCREMENTAL': 'true', 'CARGO_PROFILE_RELEASE_LTO': 'false'}
- Host: AMD Ryzen 9 9950X 16-Core Processor, 32 logical CPUs, 92.0 GiB, Linux-7.1.5-76070105-generic-x86_64-with-glibc2.39
- Method: one warm-up and 5 timed samples per class against the warm target directory; edit classes time edit-to-completion and restore and SHA-256-verify the source after every sample. `warm_test_compile` touches each package's `src/lib.rs` (bytes unchanged) before compiling. Focused unit tests enable the owning package's `test-support` feature, which its inline tests require. Cargo timing HTML is the last sample's. Release classes run `bench:build:release` with `WYRD_BENCH_BUILD_TIMINGS=1` and parse every sample's Cargo timing report.

| Class | Median s | Min s | Max s | Samples s | Recompiled crates |
|---|---:|---:|---:|---|---|
| `release_bench_rebuild_engine` | 50.11 | 48.80 | 52.38 | 52.38, 49.90, 50.18, 48.80, 50.11 | vala-bifrost-redux, wyrd-server |
| `release_bench_rebuild_scan` | 45.45 | 44.05 | 52.33 | 44.05, 45.97, 45.45, 52.33, 45.05 | vala-bifrost-redux, wyrd-server |
| `release_bench_rebuild_fused` | 46.01 | 43.15 | 49.13 | 47.15, 46.01, 49.13, 43.15, 43.64 | vala-bifrost-redux, wyrd-server |
| `release_bench_rebuild_non_inline` | 42.29 | 41.85 | 43.00 | 43.00, 42.29, 41.85, 42.82, 41.91 | vala-bifrost-redux, wyrd-server |

Per-unit release medians, seconds from build start (`rmeta_time` is relative to the unit's start):

| Class | Unit | Start | Duration | rmeta | Overlap with server lib | Gap after server lib |
|---|---|---:|---:|---:|---:|---:|
| `release_bench_rebuild_engine` | `vala_bifrost_redux` | 0.52 | 40.31 | 7.45 | 15.76 | - |
| `release_bench_rebuild_engine` | `wyrd_server_bin` | 40.81 | 9.22 | - | - | 16.53 |
| `release_bench_rebuild_engine` | `wyrd_server_lib` | 8.19 | 15.76 | 9.93 | - | - |
| `release_bench_rebuild_scan` | `vala_bifrost_redux` | 0.51 | 36.11 | 7.50 | 11.65 | - |
| `release_bench_rebuild_scan` | `wyrd_server_bin` | 36.68 | 8.64 | - | - | 16.59 |
| `release_bench_rebuild_scan` | `wyrd_server_lib` | 8.08 | 11.65 | 9.86 | - | - |
| `release_bench_rebuild_fused` | `vala_bifrost_redux` | 0.76 | 37.23 | 6.45 | 11.68 | - |
| `release_bench_rebuild_fused` | `wyrd_server_bin` | 37.77 | 8.10 | - | - | 17.95 |
| `release_bench_rebuild_fused` | `wyrd_server_lib` | 7.32 | 11.68 | 8.23 | - | - |
| `release_bench_rebuild_non_inline` | `vala_bifrost_redux` | 0.50 | 34.78 | 6.16 | 11.89 | - |
| `release_bench_rebuild_non_inline` | `wyrd_server_bin` | 35.13 | 7.03 | - | - | 16.72 |
| `release_bench_rebuild_non_inline` | `wyrd_server_lib` | 6.75 | 11.89 | 8.50 | - | - |
