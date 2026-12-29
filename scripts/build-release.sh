#!/bin/sh
set -eu
root=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
target=${1:-$(rustc -vV | sed -n 's/^host: //p')}
out=${2:-"$root/dist"}
build="$root/tools/blood-lsp/target-release"
cargo build --locked --manifest-path "$root/tools/blood-lsp/Cargo.toml" --target-dir "$build" --target "$target" --release --bin blood-lsp --no-default-features
mkdir -p "$out"
archive="blood-lsp-$target.tar.gz"
tar -czf "$out/$archive" -C "$build/$target/release" blood-lsp
(cd "$out" && shasum -a 256 "$archive" > "$archive.sha256")
printf 'Created %s/%s\n' "$out" "$archive"
