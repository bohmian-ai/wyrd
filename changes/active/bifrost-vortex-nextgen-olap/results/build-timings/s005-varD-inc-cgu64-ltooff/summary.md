# Bifrost build timings: `s005-varD-inc-cgu64-ltooff`

- Layout: unsplit (vala-bifrost-redux)
- HEAD: `0233e98206a0ac5387a02f77e049616b45f0d818` with 48 dirty paths
- Toolchain: cargo 1.99.0 (5f94df478 2026-08-27); cargo-nextest 0.9.143 (60fa45f63 2026-08-04)
- Linker: rust-lld: LLD 23.1.1 (/checkout/src/llvm-project/llvm 1b9c0d5ff9bbe7634aead059efe6b11a7eeba145) (compatible with GNU linkers)
- Release env: {'RUSTFLAGS': '-C force-frame-pointers=yes -C target-cpu=x86-64-v3', 'CARGO_PROFILE_RELEASE_DEBUG': 'line-tables-only', 'CARGO_PROFILE_RELEASE_CODEGEN_UNITS': '64', 'CARGO_PROFILE_RELEASE_INCREMENTAL': 'true', 'CARGO_PROFILE_RELEASE_LTO': 'off'}
- Host: AMD Ryzen 9 9950X 16-Core Processor, 32 logical CPUs, 92.0 GiB, Linux-7.1.5-76070105-generic-x86_64-with-glibc2.39
- Method: one warm-up and 5 timed samples per class against the warm target directory; edit classes time edit-to-completion and restore and SHA-256-verify the source after every sample. `warm_test_compile` touches each package's `src/lib.rs` (bytes unchanged) before compiling. Focused unit tests enable the owning package's `test-support` feature, which its inline tests require. Cargo timing HTML is the last sample's. Release classes run `bench:build:release` with `WYRD_BENCH_BUILD_TIMINGS=1` and parse every sample's Cargo timing report.

| Class | Median s | Min s | Max s | Samples s | Recompiled crates |
|---|---:|---:|---:|---|---|
| `release_bench_rebuild_engine` | 27.73 | 24.67 | 30.45 | 26.88, 24.67, 30.45, 27.73, 30.26 | vala-bifrost-redux, wyrd-server |
| `release_bench_rebuild_scan` | 26.42 | 23.40 | 29.75 | 29.75, 28.22, 25.35, 26.42, 23.40 | vala-bifrost-redux, wyrd-server |
| `release_bench_rebuild_fused` | 28.89 | 24.31 | 32.59 | 28.06, 32.59, 28.89, 30.07, 24.31 | vala-bifrost-redux, wyrd-server |
| `release_bench_rebuild_non_inline` | 24.49 | 22.69 | 30.23 | 30.23, 26.52, 24.49, 22.69, 23.19 | vala-bifrost-redux, wyrd-server |

Per-unit release medians, seconds from build start (`rmeta_time` is relative to the unit's start):

| Class | Unit | Start | Duration | rmeta | Overlap with server lib | Gap after server lib |
|---|---|---:|---:|---:|---:|---:|
| `release_bench_rebuild_engine` | `vala_bifrost_redux` | 0.35 | 16.75 | 6.25 | 8.94 | - |
| `release_bench_rebuild_engine` | `wyrd_server_bin` | 20.62 | 6.99 | - | - | 0.00 |
| `release_bench_rebuild_engine` | `wyrd_server_lib` | 6.63 | 12.49 | 8.17 | - | - |
| `release_bench_rebuild_scan` | `vala_bifrost_redux` | 0.35 | 11.23 | 6.28 | 4.86 | - |
| `release_bench_rebuild_scan` | `wyrd_server_bin` | 18.10 | 7.13 | - | - | 0.00 |
| `release_bench_rebuild_scan` | `wyrd_server_lib` | 6.66 | 11.44 | 8.06 | - | - |
| `release_bench_rebuild_fused` | `vala_bifrost_redux` | 0.36 | 12.83 | 6.21 | 6.38 | - |
| `release_bench_rebuild_fused` | `wyrd_server_bin` | 18.47 | 11.74 | - | - | 0.00 |
| `release_bench_rebuild_fused` | `wyrd_server_lib` | 6.61 | 11.93 | 7.36 | - | - |
| `release_bench_rebuild_non_inline` | `vala_bifrost_redux` | 0.34 | 11.45 | 6.39 | 5.17 | - |
| `release_bench_rebuild_non_inline` | `wyrd_server_bin` | 17.78 | 6.65 | - | - | 0.00 |
| `release_bench_rebuild_non_inline` | `wyrd_server_lib` | 6.81 | 11.24 | 9.01 | - | - |
