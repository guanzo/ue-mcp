#!/usr/bin/env bash
# Build the Windows helpers (from WSL or Linux) into native/win32-x64/, where the package looks for them.
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
target="${CARGO_TARGET_DIR:-$HOME/.cache/ue-mcp-native-target}"
CARGO_TARGET_DIR="$target" cargo build --release --target x86_64-pc-windows-gnu --manifest-path "$here/Cargo.toml"
mkdir -p "$here/win32-x64"
cp "$target/x86_64-pc-windows-gnu/release/ue-mcp-shim.exe" "$target/x86_64-pc-windows-gnu/release/ue-mcp-dialogs.exe" "$here/win32-x64/"
# The message box the checks open; not shipped.
CARGO_TARGET_DIR="$target" cargo build --release --target x86_64-pc-windows-gnu --manifest-path "$here/Cargo.toml" --example dlgtest
mkdir -p "$here/test-bin"
cp "$target/x86_64-pc-windows-gnu/release/examples/dlgtest.exe" "$here/test-bin/uemcp-dlgtest.exe"
