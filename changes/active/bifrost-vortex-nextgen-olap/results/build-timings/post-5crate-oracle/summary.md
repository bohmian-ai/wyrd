# Bifrost build timings: `post-5crate-oracle`

- Layout: split (bifrost-storage, bifrost-ingest, bifrost-forge, bifrost-execution, bifrost-oracle)
- HEAD: `3a182d8e57f7487d84a599a3bc52372539f95bc7` with 329 dirty paths
- Toolchain: cargo 1.99.0 (5f94df478 2026-08-27); cargo-nextest 0.9.143 (60fa45f63 2026-08-04)
- Linker: rust-lld: LLD 23.1.1 (/checkout/src/llvm-project/llvm 1b9c0d5ff9bbe7634aead059efe6b11a7eeba145) (compatible with GNU linkers)
- Release env: None
- Host: AMD Ryzen 9 9950X 16-Core Processor, 32 logical CPUs, 92.0 GiB, Linux-7.1.5-76070105-generic-x86_64-with-glibc2.39
- Method: one warm-up and 5 timed samples per class against the warm target directory; edit classes time edit-to-completion and restore and SHA-256-verify the source after every sample. `warm_test_compile` touches each package's `src/lib.rs` (bytes unchanged) before compiling. Focused unit tests enable the owning package's `test-support` feature, which its inline tests require. Cargo timing HTML is the last sample's. Release classes run `bench:build:release` with `WYRD_BENCH_BUILD_TIMINGS=1` and parse every sample's Cargo timing report.

| Class | Median s | Min s | Max s | Samples s | Recompiled crates |
|---|---:|---:|---:|---|---|
| `oracle_test_only_edit` | 8.39 | 6.98 | 8.66 | 8.39, 8.66, 8.65, 7.22, 6.98 | bifrost-oracle |
