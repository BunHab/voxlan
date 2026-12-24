#!/usr/bin/env bash
# Runs a build with everything that makes voxlan smaller but needs nightly Rust, which is mostly
# compiling the standard library along with it: scripts/small.sh <target> <command...>
set -euo pipefail
target=$1
shift
export RUSTUP_TOOLCHAIN=nightly-2026-12-20
rustup toolchain install "$RUSTUP_TOOLCHAIN" --profile minimal -c rust-src -t "$target"
export CARGO_UNSTABLE_BUILD_STD=std,panic_abort
export CARGO_UNSTABLE_BUILD_STD_FEATURES=optimize_for_size
flags="-Zunstable-options -Cpanic=immediate-abort -Zlocation-detail=none"
case $target in
  *-android) flags+=" -Cforce-unwind-tables=no -Clink-arg=-Wl,--icf=all -Clink-arg=-Wl,--pack-dyn-relocs=android" ;;
  *-apple-*) flags+=" -Cforce-unwind-tables=no" ;;
esac
export RUSTFLAGS=$flags
exec "$@"
