#!/usr/bin/env bash
# Reproducible portable release build for the bundled nvpaper binary.
# AVX2 paths are selected at runtime; the baseline stays generic x86-64.
set -euo pipefail
cd "$(dirname "$0")/.."
export RUSTFLAGS="${RUSTFLAGS:--C target-cpu=x86-64}"
cargo build --release --locked
sha256sum target/release/nvpaper
