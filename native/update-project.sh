#!/usr/bin/env bash
# Moves one Unreal project's bridge plugin to the installed ue-mcp-fork's version (run from Windows Git Bash).
#   update-project.sh <project dir>
# Works in a fresh worktree off main, so the main checkout and any open editor are untouched: install the plugin,
# build the editor (the install does it), commit. With a GitHub remote it pushes and opens a PR (the project's
# reviewer merges it); without one it fast-forwards the local main. The worktree is removed either way.
# Prints one line saying what happened; exits non-zero on failure, leaving the worktree for a look.
set -euo pipefail
proj="$(cd "$1" && pwd)"
ver="$(sed -n 's/.*"version": *"\([^"]*\)".*/\1/p' "$APPDATA/npm/node_modules/ue-mcp/package.json" | head -1)"
plugin=Plugins/UE_MCP_Bridge
# The network drops now and then (a failed DNS lookup once cost a finished build its PR): try a few times.
retry() { local i; for i in 1 2 3 4 5; do "$@" && return 0; sleep 60; done; return 1; }
have() { sed -n 's/.*"version": *"\([^"]*\)".*/\1/p' "$1/$plugin/.ue-mcp-install.json" 2>/dev/null; }

cd "$proj"
[ -d "$plugin" ] || { echo "$proj: no ue-mcp plugin; skipped"; exit 0; }
remote="$(git remote get-url origin 2>/dev/null || true)"
base=main
if [ -n "$remote" ]; then
  retry git fetch -q origin main
  base=origin/main
fi
[ "$(git show "$base:$plugin/.ue-mcp-install.json" | sed -n 's/.*"version": *"\([^"]*\)".*/\1/p')" = "$ver" ] \
  && { echo "$proj: plugin already $ver"; exit 0; }

name="ue-mcp-$ver"
wt="$proj/.worktrees/$name"
if [ -n "$remote" ] && gh pr list --head "$name" --state open --json number -q '.[0].number' | grep -q .; then
  echo "$proj: a PR for $name is already open"; exit 0
fi
[ -d "$wt" ] || ue worktree new "$name" --base "$base" >/dev/null
cd "$wt"

ue-mcp update "$wt" --apply-only
[ "$(have "$wt")" = "$ver" ] || { echo "$proj: the install didn't reach $ver (worktree kept: $wt)"; exit 1; }
git add -A
git diff --cached --quiet && { echo "$proj: nothing changed (worktree kept: $wt)"; exit 1; }
git commit -q -m "build(deps): update the ue-mcp bridge plugin to $ver" \
  -m "Installed and built by ue-mcp-fork's upstream sync (native/update-project.sh)."

done_msg=""
if [ -n "$remote" ]; then
  retry git push -q -u origin "$name" || { echo "$proj: couldn't push $name (worktree kept: $wt)"; exit 1; }
  url="$(retry gh pr create --base main --head "$name" --title "build(deps): update the ue-mcp bridge plugin to $ver" \
    --body "Automatic update of the vendored ue-mcp editor plugin to $ver, the version ue-mcp-fork now runs. The
editor built with it in a fresh worktree before this PR was opened.")"
  done_msg="$proj: plugin $ver built; PR $url"
else
  cd "$proj"
  [ "$(git branch --show-current)" = main ] || { echo "$proj: main checkout isn't on main; $name left unmerged"; exit 1; }
  git merge -q --ff-only "$name" || { echo "$proj: main moved on; $name left unmerged"; exit 1; }
  done_msg="$proj: plugin $ver built and merged into main"
fi

cd "$proj"
git worktree unlock "$wt" 2>/dev/null || true
git worktree remove --force "$wt"
if [ -z "$remote" ]; then git branch -q -d "$name"; else git branch -q -D "$name"; fi
echo "$done_msg"
