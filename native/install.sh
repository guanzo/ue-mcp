#!/usr/bin/env bash
# Install this fork as the global ue-mcp on Windows (run from WSL after build.sh and the TypeScript build).
# npm pack drops the helpers (the root .gitignore ignores *.exe), so they are copied in after.
set -euo pipefail
repo="$(cd "$(dirname "$0")/.." && pwd)"
cd "$repo"
version="$(node -p "require('./package.json').version" 2>/dev/null || grep -m1 '"version"' package.json | sed 's/.*"\([^"]*\)",*/\1/')"
global="$(wslpath "$(cmd.exe /c "npm.cmd root -g" 2>/dev/null | tr -d '\r')")/ue-mcp"
helpers="$global/native/win32-x64"
# Live sessions run the installed shim and a running exe can't be replaced, only renamed:
# with --helpers-only just the helpers are swapped, which is safe while sessions run.
if [ "${1:-}" != "--helpers-only" ]; then
  cmd.exe /c "npm.cmd pack --ignore-scripts" >/dev/null
  cmd.exe /c "npm.cmd install -g --no-audit --no-fund ue-mcp-$version.tgz"
  rm -f "ue-mcp-$version.tgz"
fi
mkdir -p "$helpers"
for exe in ue-mcp-shim ue-mcp-dialogs; do
  [ -f "$helpers/$exe.old.exe" ] && trash "$helpers/$exe.old.exe" 2>/dev/null || true
  [ -f "$helpers/$exe.exe" ] && mv "$helpers/$exe.exe" "$helpers/$exe.old.exe"
  cp "native/win32-x64/$exe.exe" "$helpers/$exe.exe"
done
echo "installed $version at $(wslpath -w "$global")"
