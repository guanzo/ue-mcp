#!/usr/bin/env bash
# Install this fork as the global ue-mcp on Windows (run from WSL after build.sh and the TypeScript build).
# npm pack drops the helpers (the root .gitignore ignores *.exe), so they are copied in after.
set -euo pipefail
repo="$(cd "$(dirname "$0")/.." && pwd)"
cd "$repo"
version="$(grep -m1 '"version"' package.json | sed 's/.*"\([^"]*\)",*/\1/')"
root="$(wslpath "$(cmd.exe /c "npm.cmd root -g" 2>/dev/null | tr -d '\r')")"
global="$root/ue-mcp"
helpers="$global/native/win32-x64"
# Live sessions and daemons run the installed helpers. Windows won't delete a running exe but will move it, so
# they go to a folder beside the package before npm replaces it; whatever has stopped since is cleared next time.
parked="$root/.ue-mcp-running-helpers"
mkdir -p "$parked"
find "$parked" -name '*.exe' -exec trash {} \; 2>/dev/null || true
for f in "$helpers"/*.exe; do
  [ -e "$f" ] && mv "$f" "$parked/$(basename "$f" .exe).$(date +%s%N).exe"
done
if [ "${1:-}" != "--helpers-only" ]; then
  cmd.exe /c "npm.cmd pack --ignore-scripts" >/dev/null
  cmd.exe /c "npm.cmd install -g --no-audit --no-fund ue-mcp-$version.tgz"
  rm -f "ue-mcp-$version.tgz"
fi
mkdir -p "$helpers"
cp native/win32-x64/ue-mcp-shim.exe native/win32-x64/ue-mcp-dialogs.exe "$helpers/"
echo "installed $version at $(wslpath -w "$global")"
