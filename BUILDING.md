# Building and release provenance

The `nvpaper` binary shipped in the companion
[omarchy-videobg](https://github.com/mayankmohan1992/omarchy-videobg) plugin is
rebuilt from this repository with a portable generic x86-64 baseline.

## Toolchain used for the recorded release binary

- Rust: `rustc 1.99.1 (58cf8f9c3 2026-10-13)`, `cargo 1.99.1 (5f94df478 2026-08-27)`
- Host/target: `x86_64-unknown-linux-gnu`
- Flags: `RUSTFLAGS="-C target-cpu=x86-64"` (portable baseline; AVX2 NV12→BGRA
  conversion is runtime-detected with `is_x86_feature_detected!("avx2")` and a
  scalar fallback)

## Build command

```sh
./scripts/build-release.sh
# or:
# RUSTFLAGS="-C target-cpu=x86-64" cargo build --release --locked
# sha256sum target/release/nvpaper
```

The release build uses `--locked`; the vendored `vendor/gpu-video` fork is
pinned via `[patch.crates-io]`, so no network is needed once crates are in
Cargo's cache.

## Recorded release binary

- Source revision: the commit containing this file (code commit; later
  documentation-only commits do not change the binary)
- `target/release/nvpaper` SHA-256:
  `d8b9747bc18ae3c789dc59a1ee9fb2de411ec05989a42fe17c06bfd6c0fa1217`
- Installed in the `omarchy-videobg` plugin at `bin/nvpaper`; that repository's
  `BINARY-PROVENANCE.md` records the exact source commit and binary hash.

Changes to Rust sources, `Cargo.toml`, `Cargo.lock`, `vendor/`, or `build.rs`
require rebuilding and updating the recorded hash and provenance mapping.
