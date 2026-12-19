# Bifrost build timings: `s005-varB-inc-cgu16`

- Layout: unsplit (vala-bifrost-redux)
- HEAD: `0233e98206a0ac5387a02f77e049616b45f0d818` with 48 dirty paths
- Toolchain: cargo 1.99.0 (5f94df478 2026-08-27); cargo-nextest 0.9.143 (60fa45f63 2026-08-04)
- Linker: rust-lld: LLD 23.1.1 (/checkout/src/llvm-project/llvm 1b9c0d5ff9bbe7634aead059efe6b11a7eeba145) (compatible with GNU linkers)
- Release env: {'RUSTFLAGS': '-C force-frame-pointers=yes -C target-cpu=x86-64-v3', 'CARGO_PROFILE_RELEASE_DEBUG': 'line-tables-only', 'CARGO_PROFILE_RELEASE_CODEGEN_UNITS': '16', 'CARGO_PROFILE_RELEASE_INCREMENTAL': 'true', 'CARGO_PROFILE_RELEASE_LTO': 'false'}
- Host: AMD Ryzen 9 9950X 16-Core Processor, 32 logical CPUs, 92.0 GiB, Linux-7.1.5-76070105-generic-x86_64-with-glibc2.39
- Method: one warm-up and 5 timed samples per class against the warm target directory; edit classes time edit-to-completion and restore and SHA-256-verify the source after every sample. `warm_test_compile` touches each package's `src/lib.rs` (bytes unchanged) before compiling. Focused unit tests enable the owning package's `test-support` feature, which its inline tests require. Cargo timing HTML is the last sample's. Release classes run `bench:build:release` with `WYRD_BENCH_BUILD_TIMINGS=1` and parse every sample's Cargo timing report.

| Class | Median s | Min s | Max s | Samples s | Recompiled crates |
|---|---:|---:|---:|---|---|
| `release_bench_rebuild_engine` | 59.58 | 59.34 | 61.15 | 61.15, 59.58, 60.85, 59.34, 59.35 | vala-bifrost-redux, wyrd-server |
| `release_bench_rebuild_scan` | 52.01 | 50.91 | 53.09 | 53.09, 50.91, 52.17, 52.01, 51.47 | vala-bifrost-redux, wyrd-server |
| `release_bench_rebuild_fused` | 51.66 | 51.38 | 52.12 | 51.80, 51.66, 51.59, 51.38, 52.12 | vala-bifrost-redux, wyrd-server |
| `release_bench_rebuild_non_inline` | 50.24 | 48.63 | 51.20 | 51.20, 50.24, 48.63, 50.18, 50.91 | vala-bifrost-redux, wyrd-server |

Per-unit release medians, seconds from build start (`rmeta_time` is relative to the unit's start):

| Class | Unit | Start | Duration | rmeta | Overlap with server lib | Gap after server lib |
|---|---|---:|---:|---:|---:|---:|
| `release_bench_rebuild_engine` | `vala_bifrost_redux` | 0.37 | 52.46 | 6.49 | 9.75 | - |
| `release_bench_rebuild_engine` | `wyrd_server_bin` | 52.84 | 6.70 | - | - | 36.25 |
| `release_bench_rebuild_engine` | `wyrd_server_lib` | 6.92 | 9.75 | 8.14 | - | - |
| `release_bench_rebuild_scan` | `vala_bifrost_redux` | 0.35 | 44.92 | 6.53 | 8.84 | - |
| `release_bench_rebuild_scan` | `wyrd_server_bin` | 45.28 | 6.62 | - | - | 29.43 |
| `release_bench_rebuild_scan` | `wyrd_server_lib` | 6.94 | 8.84 | 7.41 | - | - |
| `release_bench_rebuild_fused` | `vala_bifrost_redux` | 0.35 | 44.65 | 6.28 | 9.02 | - |
| `release_bench_rebuild_fused` | `wyrd_server_bin` | 45.00 | 6.69 | - | - | 29.44 |
| `release_bench_rebuild_fused` | `wyrd_server_lib` | 6.68 | 9.02 | 7.62 | - | - |
| `release_bench_rebuild_non_inline` | `vala_bifrost_redux` | 0.35 | 42.90 | 6.22 | 9.01 | - |
| `release_bench_rebuild_non_inline` | `wyrd_server_bin` | 43.26 | 6.86 | - | - | 27.64 |
| `release_bench_rebuild_non_inline` | `wyrd_server_lib` | 6.63 | 9.01 | 7.34 | - | - |
