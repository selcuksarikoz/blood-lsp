#!/bin/sh
set -eu
root=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
destination=${1:-"$HOME/.local/bin"}
build="$root/tools/blood-lsp/target-local"
cargo build --locked --manifest-path "$root/tools/blood-lsp/Cargo.toml" --target-dir "$build" --release --bin blood-lsp --no-default-features
mkdir -p "$destination"
install -m 755 "$build/release/blood-lsp" "$destination/blood-lsp"
printf 'Installed %s/blood-lsp\nIn Zed, run “zed: install dev extension” and select %s\n' "$destination" "$root"
