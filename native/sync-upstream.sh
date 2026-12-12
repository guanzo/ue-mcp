#!/usr/bin/env bash
# Keeps this fork on upstream's stable releases (run from WSL).
#   check  daily, from pm2: when upstream has a stable release the fork lacks, queue `run` as a jobq job.
#   run    the job: merge it, build, run the fork's checks, install, push, then update the projects' plugins.
#          Writes summary.md for the morning brief.
#   projects  the plugin step alone; `check` queues it when a project's plugin lags the installed fork.
# A failure leaves the branch and the installed build as they were, and that release isn't queued again.
# Each project's plugin moves in its own worktree and lands by PR (or a local fast-forward without a remote):
# native/update-project.sh. A project that fails isn't retried for that version.
set -euo pipefail
export PATH="$HOME/.cargo/bin:$HOME/.local/bin:$HOME/.agents/bin:$PATH"
repo="$(cd "$(dirname "$0")/.." && pwd)"
cd "$repo"
branch=fork/rust-helpers
# Unreal projects whose bridge plugin follows the fork.
projects=(R:/mule-ue R:/companion)
state="$repo/.local/sync-upstream"
mkdir -p "$state"

git fetch -q upstream --tags
tag="$(git tag -l 'v*' | grep -E '^v[0-9]+\.[0-9]+\.[0-9]+$' | sort -V | tail -1)"
behind() { ! git merge-base --is-ancestor "$tag" "$branch"; }
gitbash="/mnt/c/Program Files/Git/bin/bash.exe"
installed() { grep -m1 '"version"' "$(wslpath "$(cmd.exe /c "echo %APPDATA%" 2>/dev/null | tr -d '\r')")/npm/node_modules/ue-mcp/package.json" \
  | sed 's/.*"\([^"]*\)",*/\1/'; }
# Projects whose committed plugin is older than the installed fork and that haven't failed at that version.
lagging() {
  local v p dir have ref
  v="$(installed)"
  for p in "${projects[@]}"; do
    dir="$(wslpath "$p")"
    [ -f "$dir/Plugins/UE_MCP_Bridge/.ue-mcp-install.json" ] || continue
    ref=main
    git -C "$dir" rev-parse -q --verify origin/main >/dev/null && ref=origin/main
    have="$(git -C "$dir" show "$ref":Plugins/UE_MCP_Bridge/.ue-mcp-install.json 2>/dev/null \
      | sed -n 's/.*"version": *"\([^"]*\)".*/\1/p')"
    [ "$have" = "$v" ] && continue
    grep -qxF "$p $v" "$state/project-failed" 2>/dev/null && continue
    echo "$p"
  done
}
# Updates each lagging project; prints one line per project.
update_projects() {
  local p line v
  v="$(installed)"
  for p in $(lagging); do
    if line="$("$gitbash" -lc "\"\$(cygpath '$(wslpath -w "$repo")')/native/update-project.sh\" '$p'" 2>>"$log" | tail -1)"; then
      echo "$line"
    else
      echo "$p $v" >>"$state/project-failed"
      echo "$p: the plugin update to $v failed (${line:-see the log}). Not retried for this version."
    fi
  done
}

if [ "${1:-}" = check ]; then
  if ! behind; then
    [ -n "$(lagging)" ] || exit 0
    jobq list | grep -qF "ue-mcp-fork: update project plugins" && exit 0
    jobq add --wsl --cwd "$repo" --brief --no-retry --title "ue-mcp-fork: update project plugins to $(installed)" \
      --note "Brief the user from summary.md." -- "native/sync-upstream.sh projects"
    exit 0
  fi
  [ "$(cat "$state/failed" 2>/dev/null)" = "$tag" ] && exit 0
  jobq list | grep -qF "ue-mcp-fork: merge upstream $tag" && exit 0
  jobq add --wsl --cwd "$repo" --brief --no-retry --title "ue-mcp-fork: merge upstream $tag" \
    --note "Brief the user from summary.md. On failure the fork is unchanged; offer to do the merge with them." \
    -- "native/sync-upstream.sh run"
  exit 0
fi
case "${1:-}" in run|projects) ;; *) echo "usage: $0 check|run|projects" >&2; exit 2 ;; esac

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
if [ "$1" = projects ]; then
  mapfile -t lines < <(update_projects)
  [ ${#lines[@]} -gt 0 ] || lines=("ue-mcp-fork: every project's plugin is already $(installed).")
  finish "ue-mcp-fork: project plugin updates:" "${lines[@]/#/- }" "Log: $(wslpath -w "$log")"
  exit 0
fi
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

echo "== project plugins" >>"$log"
mapfile -t bridges < <(update_projects)

lines=("ue-mcp-fork: merged upstream $tag (was $from), built, checked and installed. Claude sessions in Unreal" \
  "projects pick it up when they restart.")
[ -n "$mirrored" ] && lines+=("Upstream changed files the Rust helpers copy ($mirrored); the checks passed, but they may need porting.")
[ ${#bridges[@]} -gt 0 ] && lines+=("Project plugins:" "${bridges[@]/#/- }")
finish "${lines[@]}"
