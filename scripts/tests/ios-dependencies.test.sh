#!/usr/bin/env bash
# What each Apple host links, read from Cargo's resolved graph (no compilation),
# and the extension registry as the iPad builds it.
set -euo pipefail
HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
cd "${HERE}/../.."

fail() { echo "FAIL: $*" >&2; exit 1; }
# One "name version features" line per package.
packages() {
    cargo tree --locked -p "$1" --target "$2" -e normal --prefix none -f '{p} [{f}]' | sort -u
}
has() { grep -q "^$2 v" <<<"$1"; }

ipad="$(packages onecad-ios aarch64-apple-ios)"
simulator="$(packages onecad-ios aarch64-apple-ios-sim)"
mac="$(packages onecad-ui aarch64-apple-darwin)"
linux="$(packages onecad-ui x86_64-unknown-linux-gnu)"

for crate in wasmtime wasmtime-environ cranelift-codegen; do
    has "$mac" "$crate" || fail "the macOS host lost $crate"
    if has "$ipad" "$crate" || has "$simulator" "$crate"; then fail "the iPad app links $crate"; fi
done
has "$ipad" onecad-extension-host || fail 'the iPad app lost the extension registry'
echo 'ok: only the desktop host links the extension guest runtime'

for graph in "$ipad" "$simulator" "$mac"; do
    grep -q '^sha2 v0\.10\..*[[,]asm[],]' <<<"$graph" || fail 'an arm64 Apple build hashes in software'
done
if has "$linux" sha2-asm; then fail 'x86_64 needs no assembler backend'; fi
echo 'ok: arm64 builds use the hardware SHA-256 backend'

cargo test --locked -p onecad-extension-host --no-default-features --test without_sandbox
