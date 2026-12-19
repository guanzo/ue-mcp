"""Stops ue-mcp project daemons nobody is using.

ue-mcp's own 30-minute idle exit sometimes never fires (a timed-out editor call
leaves it marked busy), so a daemon and its ~130 MB PowerShell dialog watcher can
sit for hours. A daemon is stopped when two checks in a row see no MCP client, no
call in flight and no editor attached. Sessions restart it on their next call.
"""

import json
import os
import sys
import urllib.request
from pathlib import Path

DAEMONS = Path(os.environ.get("UE_MCP_DAEMON_DIR") or Path.home() / ".ue-mcp" / "daemons")
STATE = Path.home() / ".ue-mcp" / "idle-check.json"


def call(rec: dict, method: str, path: str) -> dict:
    req = urllib.request.Request(
        f"http://127.0.0.1:{rec['port']}{path}",
        method=method,
        headers={"Authorization": "Bearer " + rec["token"]},
    )
    with urllib.request.urlopen(req, timeout=5) as r:
        body = r.read()
    return json.loads(body) if body else {}


def main() -> int:
    seen_idle: dict[str, int] = json.loads(STATE.read_text()) if STATE.exists() else {}
    idle_now: dict[str, int] = {}
    for f in sorted(DAEMONS.glob("*.json")):
        try:
            rec = json.loads(f.read_text())
            health = call(rec, "GET", "/v1/health")
        except (OSError, ValueError, KeyError):
            continue  # stale record of a daemon that already exited
        pid = int(health["pid"])
        idle = (
            health.get("clients", 0) == 0
            and health.get("inflight", 0) == 0
            and not any(e.get("connected") for e in health.get("editors", []))
        )
        root = health.get("projectRoot", f.stem)
        if not idle:
            continue
        if seen_idle.get(f.stem) == pid:
            call(rec, "POST", "/v1/shutdown")
            print(f"stopped idle ue-mcp daemon for {root} (pid {pid})")
        else:
            idle_now[f.stem] = pid
            print(f"{root} idle; stops next check if still idle")
    STATE.write_text(json.dumps(idle_now))
    return 0


if __name__ == "__main__":
    sys.exit(main())
