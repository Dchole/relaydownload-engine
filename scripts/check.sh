#!/usr/bin/env bash
# Run the same checks as CI, locally. Optional: pass --windows to also
# cross-compile for Windows (needs: rustup target add x86_64-pc-windows-gnu,
# and the MinGW compiler x86_64-w64-mingw32-gcc).
set -euo pipefail
cd "$(dirname "$0")/.."

step() { printf '\n== %s\n' "$1"; }

step "formatting";  cargo fmt --all --check
step "clippy";      cargo clippy --workspace --all-targets -q -- -D warnings
step "tests";       cargo test --workspace -q
step "release build"; cargo build --release -p relay-cli -q
step "the README's example, in a program of its own"
# Outside this workspace, as other people build it.
example="$PWD/target/readme-example"
mkdir -p "$example/src"
sed -n '/^```rust$/,/^```$/p' README.md | sed '/^```/d' > "$example/src/main.rs"
cat > "$example/Cargo.toml" <<EOF
[package]
name = "readme-example"
version = "0.0.0"
edition = "2021"
[dependencies]
relay-engine = { path = "../../crates/engine" }
relay-manager = { path = "../../crates/manager" }
tokio = { version = "1", features = ["full"] }
tokio-util = "0.7"
[workspace]
EOF
cp Cargo.lock "$example/Cargo.lock"
CARGO_TARGET_DIR="$PWD/target" cargo check -q --manifest-path "$example/Cargo.toml"
step "ring fallback builds"; cargo check -p relay-cli -p relay-manager -q --no-default-features --features ring
if [[ "${1:-}" == "--windows" ]]; then
  step "Windows build"; cargo build --release -p relay-cli -q --target x86_64-pc-windows-gnu
fi
printf '\nAll checks passed.\n'
