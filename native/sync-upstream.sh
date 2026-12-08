#!/usr/bin/env bash
# Keeps this fork on upstream's stable releases (run from WSL).
#   check  daily, from pm2: when upstream has a stable release the fork lacks, queue `run` as a jobq job.
#   run    the job: merge it, build, run the fork's checks, install, push. Writes summary.md for the morning brief.
# A failure leaves the branch and the installed build as they were, and that release isn't queued again.
set -euo pipefail
export PATH="$HOME/.cargo/bin:$HOME/.local/bin:$HOME/.agents/bin:$PATH"
repo="$(cd "$(dirname "$0")/.." && pwd)"
cd "$repo"
branch=fork/rust-helpers
# Unreal projects whose bridge plugin the brief reports on; the job doesn't touch them.
projects=(R:/mule-ue R:/companion)
state="$repo/.local/sync-upstream"
mkdir -p "$state"

git fetch -q upstream --tags
tag="$(git tag -l 'v*' | grep -E '^v[0-9]+\.[0-9]+\.[0-9]+$' | sort -V | tail -1)"
behind() { ! git merge-base --is-ancestor "$tag" "$branch"; }

if [ "${1:-}" = check ]; then
  behind || exit 0
  [ "$(cat "$state/failed" 2>/dev/null)" = "$tag" ] && exit 0
  jobq list | grep -qF "ue-mcp-fork: merge upstream $tag" && exit 0
  jobq add --wsl --cwd "$repo" --brief --no-retry --title "ue-mcp-fork: merge upstream $tag" \
    --note "Brief the user from summary.md. On failure the fork is unchanged; offer to do the merge with them." \
    -- "native/sync-upstream.sh run"
  exit 0
fi
[ "${1:-}" = run ] || { echo "usage: $0 check|run" >&2; exit 2; }

out="${JOBQ_OUT:-$state}"
mkdir -p "$out"
summary="$out/summary.md"
log="$out/sync.log"
: >"$log"
before="$(git rev-parse HEAD)"
from="$(git describe --tags --abbrev=0 --match 'v[0-9]*' --exclude '*-*' HEAD)"

finish() {
  printf '%s\n' "$@" >"$summary"
  cat "$summary"
}
fail() {
  local why="$1" installed="${2:-The installed ue-mcp-fork is unchanged (still $from).}"
  [ "$(git rev-parse HEAD)" != "$before" ] && git reset -q --hard "$before"
  echo "$tag" >"$state/failed"
  finish "ue-mcp-fork: upstream $tag was NOT merged. $why" \
    "$installed This release won't be retried automatically." \
    "Log: $(wslpath -w "$log")"
  exit 1
}
step() { echo "== $1" >>"$log"; shift; "$@" >>"$log" 2>&1; }
win() { cmd.exe /c "cd /d $(wslpath -w "$repo") && $1"; }

behind || { finish "ue-mcp-fork already has upstream $tag; nothing to do."; exit 0; }
[ "$(git branch --show-current)" = "$branch" ] || fail "The checkout isn't on $branch."
[ -z "$(git status --porcelain --untracked-files=no)" ] || fail "The checkout has uncommitted changes."

if ! git merge -q --no-edit -m "Merge upstream $tag" "$tag" >>"$log" 2>&1; then
  conflicts="$(git diff --name-only --diff-filter=U | tr '\n' ' ')"
  git merge --abort
  fail "The merge conflicts in: $conflicts"
fi
# The Rust shim and dialog helper mirror these; a change here may need porting even when the checks pass.
mirrored="$(git diff --name-only "$from" "$tag" -- src/daemon/shim.ts src/daemon/discovery.ts \
  src/daemon/start-lock.ts src/editor/native-dialogs.ts | tr '\n' ' ')"

step "native build" native/build.sh || fail "The Rust helpers didn't build."
step "ts build" win "npm.cmd ci --no-audit --no-fund && npx.cmd tsc && npx.cmd tsx scripts/generate-default-config.ts && npx.cmd tsx scripts/generate-tool-metadata.ts" \
  || fail "The TypeScript build failed."
step "shim check" win "node native\\check-shim.mjs" || fail "The shim check failed (Rust shim no longer matches upstream's)."
step "dialog check" win "node native\\check-dialogs.mjs" || fail "The dialog check failed."
step "install" native/install.sh || fail "Installing failed partway." \
  "Claude sessions may not reach Unreal until ue-mcp-fork is reinstalled (native/install.sh from its $from checkout)."
step "push" git push -q origin "$branch" || true

bridges=""
for p in "${projects[@]}"; do
  marker="$(wslpath "$p")/Plugins/UE_MCP_Bridge/.ue-mcp-install.json"
  v="$(grep -o '"version": *"[^"]*"' "$marker" 2>/dev/null | sed 's/.*"\([^"]*\)"$/\1/')"
  [ -n "$v" ] && [ "$v" != "${tag#v}" ] && bridges+="$p ($v) "
done

lines=("ue-mcp-fork: merged upstream $tag (was $from), built, checked and installed. Claude sessions in Unreal" \
  "projects pick it up when they restart.")
[ -n "$mirrored" ] && lines+=("Upstream changed files the Rust helpers copy ($mirrored); the checks passed, but they may need porting.")
[ -n "$bridges" ] && lines+=("The Unreal add-on is still the old version in: $bridges. Updating it changes the project's" \
  "files and rebuilds the editor, so it was left for the user: with the editor closed, run" \
  "\`ue-mcp update <project> --apply-only\`.")
finish "${lines[@]}"
