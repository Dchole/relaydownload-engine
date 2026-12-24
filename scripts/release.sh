#!/usr/bin/env bash
# Build the ready-made downloads of the `relay` command into target/dist:
# Windows (x64) and Linux (x64 and arm64), with their checksums. Publishes nothing.
#
# Needs: cargo-zigbuild and zig (pip install cargo-zigbuild ziglang), the MinGW
# compiler x86_64-w64-mingw32-gcc, zip, python3, and
#   rustup target add x86_64-pc-windows-gnu x86_64-unknown-linux-gnu aarch64-unknown-linux-gnu
set -euo pipefail
cd "$(dirname "$0")/.."

# The oldest C library that Linux systems may have: Debian 10, Ubuntu 18.10, RHEL 8.
glibc=2.28
windows=x86_64-pc-windows-gnu
linux="x86_64-unknown-linux-gnu aarch64-unknown-linux-gnu"

if [[ -n "$(git status --porcelain)" && "${1:-}" != "--dirty" ]]; then
  echo "There are changes that aren't committed. Commit them, or pass --dirty for a trial." >&2
  exit 1
fi

out="$PWD/target/dist"
rm -rf "$out"
mkdir -p "$out"
# Keep this computer's folders out of the programs.
export CARGO_ENCODED_RUSTFLAGS="--remap-path-prefix=${CARGO_HOME:-$HOME/.cargo}=/cargo"$'\x1f'"--remap-path-prefix=$PWD=/relay"
export CARGO_TARGET_DIR="$PWD/target/release-build"
SOURCE_DATE_EPOCH="$(git log -1 --format=%ct)"
export SOURCE_DATE_EPOCH

scripts/licenses.py "$out/THIRD-PARTY-LICENSES.txt" $windows $linux

cargo build --release --locked -p relay-cli --target $windows
for t in $linux; do
  cargo zigbuild --release --locked -p relay-cli --target "$t.$glibc"
done

pack() { # triple, name
  local dir="$out/$2" bin=relay
  [[ $1 == *windows* ]] && bin=relay.exe
  mkdir "$dir"
  cp "$CARGO_TARGET_DIR/$1/release/$bin" LICENSE-MIT LICENSE-APACHE "$out/THIRD-PARTY-LICENSES.txt" "$dir/"
  find "$dir" -exec touch -d "@$SOURCE_DATE_EPOCH" {} +
  if [[ $1 == *windows* ]]; then
    (cd "$out" && zip -q -X -r "$2.zip" "$2")
  else
    tar -C "$out" --sort=name --owner=0 --group=0 --numeric-owner -cf - "$2" | gzip -9n > "$out/$2.tar.gz"
  fi
  rm -r "$dir"
}
# No version in the names, so that .../releases/latest/download/NAME keeps working.
pack $windows relay-windows-x64
pack x86_64-unknown-linux-gnu relay-linux-x64
pack aarch64-unknown-linux-gnu relay-linux-arm64

rm "$out/THIRD-PARTY-LICENSES.txt"
(cd "$out" && sha256sum relay-* > SHA256SUMS.txt)
ls -l "$out"
