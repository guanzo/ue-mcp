// node native/probe.mjs <shim.exe> <uproject>: initialize, tools/list and a read-only call through a shim; prints its memory.
import { spawn, execFileSync } from "node:child_process";
const [shim, uproject] = process.argv.slice(2);
const child = spawn(shim, [uproject], { stdio: ["pipe", "pipe", "inherit"], windowsHide: true });
let buf = "";
const waiters = new Map();
child.stdout.setEncoding("utf-8");
child.stdout.on("data", (c) => {
  buf += c;
  let nl;
  while ((nl = buf.indexOf("\n")) >= 0) {
    const m = JSON.parse(buf.slice(0, nl));
    buf = buf.slice(nl + 1);
    waiters.get(m.id)?.(m);
  }
});
const req = (id, method, params) => new Promise((r) => { waiters.set(id, r); child.stdin.write(JSON.stringify({ jsonrpc: "2.0", id, method, params }) + "\n"); });
const t0 = Date.now();
const init = await req(1, "initialize", { protocolVersion: "2025-06-18", capabilities: {}, clientInfo: { name: "probe", version: "1" } });
console.log(`initialize in ${Date.now() - t0} ms; server ${JSON.stringify(init.result.serverInfo)}; instructions ${init.result.instructions?.length ?? 0} chars`);
child.stdin.write(JSON.stringify({ jsonrpc: "2.0", method: "notifications/initialized" }) + "\n");
const list = await req(2, "tools/list", {});
console.log(`tools: ${list.result.tools.map((t) => t.name).join(", ")}`);
const call = await req(3, "tools/call", { name: "tools", arguments: { action: "list_categories" } });
console.log(`list_categories: ${call.result.isError ? "ERROR " : ""}${call.result.content[0].text.slice(0, 80).replace(/\s+/g, " ")}`);
const ws = execFileSync("powershell.exe", ["-NoProfile", "-Command", `$p=Get-Process -Id ${child.pid}; '{0:N1} MB working set, {1:N1} MB private' -f ($p.WorkingSet64/1MB), ($p.PrivateMemorySize64/1MB)`], { encoding: "utf-8", windowsHide: true });
console.log(`shim memory: ${ws.trim()}`);
child.stdin.end();
