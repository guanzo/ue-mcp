# Fork notes

This is db-lyon/ue-mcp with two Windows memory savings. Everything else is upstream.

| Upstream | Here | Memory |
|---|---|---|
| Each MCP client runs `npx ue-mcp <uproject>`: npx node, cmd, and a node shim (~37 MB per session) | `native/win32-x64/ue-mcp-shim.exe <uproject>`, a Rust port of `src/daemon/shim.ts` | ~3 MB per session |
| The daemon's native-dialog scan is a resident PowerShell (~125 MB, ~2% of a core) | `native/win32-x64/ue-mcp-dialogs.exe`, same args and JSON lines | ~7 MB, ~0% CPU |

## What differs

- `native/`: the Rust crate (`ue-mcp-shim`, `ue-mcp-dialogs`), `build.sh`, and two Windows checks.
- `src/editor/native-dialogs.ts`: uses `ue-mcp-dialogs.exe` for the scan and the press when it is present;
  `UE_MCP_NATIVE_DIALOG_HELPER=powershell` forces the old scripts.
- `package.json`: ships `native/win32-x64`.
- `native/ue-mcp-idle.py`: every 15 min (`ue-mcp-idle` in `~/.agents/config/jobs.toml`, Windows Python) stops
  a daemon seen twice in a row with no client, no call in flight and no editor attached. The daemon's own 30-min
  idle exit also counts open event streams as busy, so a daemon could sit for hours.

The native shim starts daemons with the same command the JS shim does (`node dist/index.js daemon run
<uproject>` from this package, or `npx ue-mcp@<bridge version>` for a newer binary bridge) and reads the same
discovery files and start lock. Behaviour it cannot share with the TypeScript server:

- `initialize` is answered with the instructions the daemon sends the shim; while a cold daemon starts, with the
  ones it sent last time (`~/.ue-mcp/daemons/<key>.shim-instructions.json`), or none on the very first start
  after 20 s.
- When no daemon can start, it runs `node dist/index.js <uproject>` in process behind the same stdio.
- Any other command line (CLI commands, flags, several projects, `server.mode: in-process`) is handed to
  `node dist/index.js` unchanged.
- The bridge-version rule reads the plugin's install marker but not a live editor's instance record.
- The daemon API version it accepts is read from the package's `dist/contract/daemon.js`, so an upstream bump
  (1.4.16 went 1 -> 2) needs no rebuild.

## Build, check, install (Windows, from WSL)

    native/build.sh                                  # needs the x86_64-pc-windows-gnu target
    cmd.exe /c "npm ci && npx tsc && npx tsx scripts/generate-default-config.ts && npx tsx scripts/generate-tool-metadata.ts"
    cmd.exe /c "node native\check-shim.mjs"         # native vs JS shim on a throwaway project, plus a daemon kill
    cmd.exe /c "node native\check-dialogs.mjs"      # opens an off-screen message box; scan and press vs PowerShell
    native/install.sh                                # npm pack + install -g, then copies the helpers in
    native/install.sh --helpers-only                 # swap just the exes; safe while sessions run

An MCP client then runs `%APPDATA%\npm\node_modules\ue-mcp\native\win32-x64\ue-mcp-shim.exe <uproject>`.

## Following upstream

`native/sync-upstream.sh check` runs daily from pm2 (`ue-mcp-fork-sync` in `~/.agents/config/jobs.toml`).
When upstream has a stable release (vX.Y.Z, no betas) this branch lacks, it queues `sync-upstream.sh run` as a
jobq job with `--brief`: merge, build, both checks, install, push, and a summary.md the morning brief reports. A
failure resets the branch, leaves the install alone and records the tag in `.local/sync-upstream/failed`, so it isn't
retried until a newer release or until that file is removed.

Then the bridge plugin in each project listed in the script (`projects=`) moves to the installed version through
`native/update-project.sh` (run in Windows Git Bash): a fresh worktree off main, `ue-mcp update --apply-only`
(which builds the editor), a commit, then a PR when the project has a GitHub remote (its reviewer merges) or a
fast-forward of local main when it doesn't. The main checkout and open editors are never touched. On days with no
new release, `check` queues `sync-upstream.sh projects` when a project's main still has an older plugin. A failed
project is recorded in `.local/sync-upstream/project-failed` and not retried for that version.

The release notice and `ue-mcp update` are off here (`src/core/fork.ts`): npm's ue-mcp is upstream without the
helpers. `ue-mcp update <project> --apply-only` still installs this build's bridge.

## Merging a new upstream release by hand

    git fetch upstream --tags && git merge vX.Y.Z

Then check `src/daemon/shim.ts`, `src/daemon/discovery.ts`, `src/daemon/start-lock.ts` and
`src/editor/native-dialogs.ts` for changes the Rust side must follow (`git diff vOLD vX.Y.Z -- <those>`), bump
`SUPPORTED_PROTOCOL_VERSIONS` in the shim if the MCP SDK changed it, and run both checks.
