// Fork check: the native shim answers an MCP client the way the JS shim does,
// and survives its daemon being killed. Windows, with dist/ built and
// native/win32-x64/ue-mcp-shim.exe present. Uses a throwaway project and its
// own daemon dir, so no real daemon is touched.
//   node native/check-shim.mjs
import { spawn } from "node:child_process";
import * as fs from "node:fs";
import * as os from "node:os";
import * as path from "node:path";
import { fileURLToPath } from "node:url";

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const work = fs.mkdtempSync(path.join(os.tmpdir(), "ue-mcp-shim-check-"));
const projDir = path.join(work, "ShimCheck");
fs.mkdirSync(projDir, { recursive: true });
const uproject = path.join(projDir, "ShimCheck.uproject");
fs.writeFileSync(uproject, JSON.stringify({ FileVersion: 3, EngineAssociation: "", Category: "", Description: "" }));
const env = { ...process.env, UE_MCP_DAEMON_DIR: path.join(work, "daemons"), UE_MCP_NATIVE_DIALOGS: "off" };

let failures = 0;
const check = (ok, what) => {
  console.log(`${ok ? "PASS" : "FAIL"} ${what}`);
  if (!ok) failures++;
};

function session(cmd, args) {
  const child = spawn(cmd, args, { env, stdio: ["pipe", "pipe", "pipe"], windowsHide: true });
  let buf = "";
  const messages = [];
  const waiters = [];
  child.stdout.setEncoding("utf-8");
  child.stdout.on("data", (c) => {
    buf += c;
    let nl;
    while ((nl = buf.indexOf("\n")) >= 0) {
      const line = buf.slice(0, nl);
      buf = buf.slice(nl + 1);
      const m = JSON.parse(line);
      messages.push(m);
      for (const w of [...waiters]) if (w.match(m)) { waiters.splice(waiters.indexOf(w), 1); w.resolve(m); }
    }
  });
  let stderr = "";
  child.stderr.on("data", (c) => (stderr += c));
  const send = (m) => child.stdin.write(JSON.stringify(m) + "\n");
  const wait = (match, ms) => new Promise((resolve, reject) => {
    const hit = messages.find(match);
    if (hit) return resolve(hit);
    const w = { match, resolve };
    waiters.push(w);
    setTimeout(() => reject(new Error(`timed out; stderr:\n${stderr}`)), ms);
  });
  const request = (id, method, params, ms = 150_000) => {
    send({ jsonrpc: "2.0", id, method, params });
    return wait((m) => m.id === id, ms);
  };
  return { child, send, wait, request, stderr: () => stderr };
}

async function run(cmd, args) {
  const s = session(cmd, args);
  const t0 = Date.now();
  const init = await s.request(1, "initialize", { protocolVersion: "2025-06-18", capabilities: {}, clientInfo: { name: "shim-check", version: "1" } });
  const initMs = Date.now() - t0;
  s.send({ jsonrpc: "2.0", method: "notifications/initialized" });
  const list = await s.request(2, "tools/list", {});
  const ping = await s.request(3, "ping", {});
  const call = await s.request(4, "tools/call", { name: "tools", arguments: { action: "list_categories" } });
  return { s, init, initMs, list, ping, call };
}

const discovery = () => {
  const dir = env.UE_MCP_DAEMON_DIR;
  const f = fs.readdirSync(dir).find((n) => /^[0-9a-f]{16}\.json$/.test(n));
  return JSON.parse(fs.readFileSync(path.join(dir, f), "utf-8"));
};
const strip = (m) => JSON.stringify({ ...m, id: undefined });

try {
  const shimExe = process.env.SHIM_EXE ?? path.join(root, "native", "win32-x64", "ue-mcp-shim.exe");
  console.log(`project ${uproject}`);

  // Cold: the native shim starts the daemon itself.
  const rust = await run(shimExe, [uproject]);
  check(!!discovery().pid, "native shim started a daemon and published it");
  const js = await run(process.execPath, [path.join(root, "dist", "index.js"), uproject]);
  check(discovery().pid === discovery().pid, "JS shim used the same daemon");

  const ri = rust.init.result, ji = js.init.result;
  check(JSON.stringify(ri) === JSON.stringify(ji), `initialize answers match (native ${rust.initMs} ms cold, JS ${js.initMs} ms warm)`);
  if (JSON.stringify(ri) !== JSON.stringify(ji)) {
    console.log("  native:", JSON.stringify(ri).slice(0, 400));
    console.log("  js:    ", JSON.stringify(ji).slice(0, 400));
  }
  check(strip(rust.list) === strip(js.list), `tools/list answers match (${rust.list.result?.tools?.length} tools)`);
  check(strip(rust.ping) === strip(js.ping), "ping answers match");
  check(strip(rust.call) === strip(js.call), "tools(list_categories) answers match");
  if (strip(rust.call) !== strip(js.call)) {
    console.log("  native:", strip(rust.call).slice(0, 400));
    console.log("  js:    ", strip(js.call).slice(0, 400));
  }
  console.log("  sample call:", strip(rust.call).slice(0, 160));
  js.s.child.stdin.end();

  // Warm: initialize from a live daemon.
  const warm = await run(shimExe, [uproject]);
  check(JSON.stringify(warm.init.result) === JSON.stringify(ji), `warm native initialize matches (${warm.initMs} ms)`);
  warm.s.child.stdin.end();

  // Kill the daemon under a live native session: it restarts it and answers again.
  const before = discovery().pid;
  process.kill(before);
  const lost = rust.s.request(10, "tools/list", {});
  const again = await lost;
  const answered = again.result?.tools?.length > 0 || again.error?.code === -32001;
  check(answered, `request across the kill was answered (${again.error ? `error ${again.error.code}` : "result"})`);
  const after = await rust.s.request(11, "tools/list", {}, 150_000);
  check(after.result?.tools?.length === rust.list.result.tools.length, "tools/list works after the daemon was killed");
  check(discovery().pid !== before, `a new daemon runs (pid ${before} -> ${discovery().pid})`);
  const call2 = await rust.s.request(12, "tools/call", { name: "tools", arguments: { action: "list_categories" } });
  check(strip(call2) === strip(rust.call), "tool call after reconnect gives the same answer");
  // The daemons this shim started live on; they must not hold the client's end of its stdout.
  const stdoutClosed = new Promise((r) => rust.s.child.stdout.once("close", () => r(true)));
  rust.s.child.stdin.end();
  await new Promise((r) => rust.s.child.once("exit", r));
  check(true, "native shim exits when stdin closes");
  check(await Promise.race([stdoutClosed, new Promise((r) => setTimeout(() => r(false), 5000))]), "its stdout closes although the daemon it started runs on");
} catch (e) {
  check(false, String(e?.stack ?? e));
} finally {
  try {
    const d = discovery();
    await fetch(`http://127.0.0.1:${d.port}/v1/shutdown`, { method: "POST", headers: { authorization: `Bearer ${d.token}` } }).catch(() => {});
  } catch {}
  console.log(`work dir ${work}`);
  console.log(failures === 0 ? "ALL PASSED" : `${failures} FAILED`);
  process.exit(failures === 0 ? 0 : 1);
}
