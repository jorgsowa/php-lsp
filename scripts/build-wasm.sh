#!/bin/sh
# Builds the php-lsp-wasm reactor (wasm/README.md) into <dir>/php-lsp.wasm.
set -eu
out=${1:?output directory}

CARGO_PROFILE_RELEASE_STRIP=symbols cargo build --release -p php-lsp-wasm --target wasm32-wasip1

mkdir -p "$out"
cp target/wasm32-wasip1/release/php_lsp_wasm.wasm "$out/php-lsp.wasm"
sha256sum "$out/php-lsp.wasm" 2>/dev/null || shasum -a 256 "$out/php-lsp.wasm"
