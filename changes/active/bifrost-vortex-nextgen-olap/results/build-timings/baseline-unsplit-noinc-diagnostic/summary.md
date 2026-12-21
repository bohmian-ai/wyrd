# Bifrost build timings: `baseline`

- Layout: unsplit (vala-bifrost-redux)
- HEAD: `0233e98206a0ac5387a02f77e049616b45f0d818` with 47 dirty paths
- Toolchain: cargo 1.99.0 (5f94df478 2026-08-27); cargo-nextest 0.9.143 (60fa45f63 2026-08-04)
- Host: AMD Ryzen 9 9950X 16-Core Processor, 32 logical CPUs, 92.0 GiB, Linux-7.1.5-76070105-generic-x86_64-with-glibc2.39
- Method: one warm-up and 5 timed samples per class against the warm target directory; edit classes time edit-to-completion and restore and SHA-256-verify the source after every sample. `warm_test_compile` touches each package's `src/lib.rs` (bytes unchanged) before compiling. Focused unit tests enable the owning package's `test-support` feature, which its inline tests require. Cargo timing HTML is the last sample's; `bench:build:release` runs through its own mise task, so its classes carry no Cargo timing report.

| Class | Median s | Min s | Max s | Samples s | Recompiled crates |
|---|---:|---:|---:|---|---|
| `warm_noop_check` | 0.28 | 0.28 | 0.29 | 0.28, 0.28, 0.29, 0.28, 0.29 | none |
| `engine_private_edit` | 20.17 | 19.70 | 20.86 | 20.17, 19.90, 19.70, 20.86, 20.47 | vala-bifrost-redux |
| `scan_private_edit` | 20.55 | 16.80 | 23.56 | 16.89, 23.56, 21.31, 20.55, 16.80 | vala-bifrost-redux |
| `fused_private_edit` | 20.04 | 18.39 | 21.47 | 21.47, 20.19, 20.04, 18.39, 19.79 | vala-bifrost-redux |
| `oracle_test_only_edit` | 19.62 | 17.05 | 19.86 | 19.62, 17.05, 19.66, 19.86, 19.52 | vala-bifrost-redux |
| `scribe_private_edit` | 20.19 | 19.76 | 20.46 | 20.46, 19.84, 20.29, 20.19, 19.76 | vala-bifrost-redux |
| `forge_private_edit` | 20.02 | 16.80 | 21.43 | 19.78, 20.15, 21.43, 20.02, 16.80 | vala-bifrost-redux |
| `server_only_edit` | 15.15 | 13.63 | 20.98 | 16.01, 15.15, 14.99, 13.63, 20.98 | wyrd-server |
| `warm_test_compile` | 22.93 | 20.67 | 27.44 | 20.93, 26.75, 20.67, 27.44, 22.93 | vala-bifrost-redux |
