#!/usr/bin/env bash
# Run the same checks as CI, locally. Optional: pass --windows to also
# cross-compile for Windows (needs: rustup target add x86_64-pc-windows-gnu,
# and the MinGW compiler x86_64-w64-mingw32-gcc), and build the installer if
# NSIS (makensis) is installed.
set -euo pipefail
cd "$(dirname "$0")/.."

step() { printf '\n== %s\n' "$1"; }

step "formatting";  cargo fmt --all --check
step "clippy";      cargo clippy --workspace --all-targets -q -- -D warnings
step "tests";       cargo test --workspace -q
step "release build"; cargo build --release -p dm -p dm-app -p dm-native-host -q
step "ring fallback builds"; cargo check -p dm -p dm-manager -p dm-app -q --no-default-features --features ring
if [[ "${1:-}" == "--windows" ]]; then
  step "Windows build"; cargo build --release -p dm -p dm-app -p dm-native-host -q --target x86_64-pc-windows-gnu
  if command -v makensis > /dev/null; then
    step "Windows installer"; scripts/windows-installer.sh > /dev/null
  fi
fi
printf '\nAll checks passed.\n'
