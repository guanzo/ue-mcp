// Fork check: the native dialog scanner reports and presses a real message box
// the way the PowerShell scripts do. Windows, with dist/ built and
// native/build.sh run.   node native/check-dialogs.mjs
import { spawn, execFileSync } from "node:child_process";
import * as path from "node:path";
import { fileURLToPath } from "node:url";

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const { NativeDialogWatcher, pressNativeDialog } = await import(new URL("../dist/editor/native-dialogs.js", import.meta.url).href);
const dlgtest = path.join(root, "native", "test-bin", "uemcp-dlgtest.exe");
const fakeProject = "C:\\ShimCheck\\Fake.uproject";

let failures = 0;
const check = (ok, what) => {
  console.log(`${ok ? "PASS" : "FAIL"} ${what}`);
  if (!ok) failures++;
};
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

function workingSetMb(pid) {
  const out = execFileSync("powershell.exe", ["-NoProfile", "-Command", `(Get-Process -Id ${pid}).WorkingSet64`], { encoding: "utf-8", windowsHide: true });
  return Math.round(Number(out.trim()) / 1048576 * 10) / 10;
}
function cpuSeconds(pid) {
  const out = execFileSync("powershell.exe", ["-NoProfile", "-Command", `(Get-Process -Id ${pid}).TotalProcessorTime.TotalSeconds`], { encoding: "utf-8", windowsHide: true });
  return Number(out.trim());
}

async function observe(helper) {
  process.env.UE_MCP_NATIVE_DIALOG_HELPER = helper;
  const box = spawn(dlgtest, [fakeProject], { stdio: "ignore" });
  const w = new NativeDialogWatcher({ processNames: ["uemcp-dlgtest"] });
  const seen = new Promise((resolve) => w.subscribe((list) => list.length > 0 && resolve(list)));
  const t0 = Date.now();
  const list = await Promise.race([seen, sleep(30_000).then(() => [])]);
  console.log(`  [${helper}] saw ${list.length} after ${Date.now() - t0} ms`);
  const firstMs = Date.now() - t0;
  const pid = w.child?.pid;
  const cpu0 = cpuSeconds(pid);
  await sleep(10_000);
  const cpu = cpuSeconds(pid) - cpu0;
  const mem = workingSetMb(pid);
  return { w, box, list, firstMs, mem, cpu };
}

// One phase per helper, so each sees only its own box.
async function phase(helper) {
  const r = await observe(helper);
  const pressed = await pressNativeDialog({ hwnd: r.list[0]?.hwnd ?? "1", button: "Cancel" }, fakeProject, { watcher: r.w });
  const missing = await pressNativeDialog({ hwnd: "1", button: "OK" }, fakeProject, { watcher: r.w });
  const exitCode = await Promise.race([new Promise((res) => (r.box.exitCode !== null ? res(r.box.exitCode) : r.box.once("exit", res))), sleep(10_000).then(() => "running")]);
  await sleep(1500);
  const after = r.w.list().length;
  const child = r.w.child;
  r.w.stop();
  try { r.box.kill(); } catch {}
  await sleep(500);
  return { ...r, pressed, missing, exitCode, after, stopped: child.exitCode !== null || child.signalCode !== null };
}

const ps = await phase("powershell");
const rs = await phase("native");
const norm = (list) => JSON.stringify(list.map((d) => ({ ...d, hwnd: "-", pid: 0 })));
check(ps.list.length === 1 && rs.list.length === 1, `each sees the one dialog (powershell ${ps.list.length}, native ${rs.list.length})`);
check(norm(ps.list) === norm(rs.list), "the dialogs read the same");
console.log("  native:", JSON.stringify(rs.list[0]));
if (norm(ps.list) !== norm(rs.list)) console.log("  powershell:", JSON.stringify(ps.list[0]));
check(rs.list[0]?.projectPath === fakeProject && rs.list[0]?.kind === "assert", "native reads the owner's project and the kind");
for (const r of [ps, rs]) {
  const h = r === ps ? "powershell" : "native";
  check(r.pressed.pressed && r.pressed.closed && r.exitCode === 2, `${h} press of Cancel closed the box (${JSON.stringify(r.pressed)}, exit ${r.exitCode})`);
  check(!r.missing.pressed, `${h}: a dialog that is not listed is refused`);
  check(r.after === 0, `${h} scan reports the dialog gone`);
  check(r.stopped, `${h} scanner ends when stopped`);
}
console.log(`  first report: powershell ${ps.firstMs} ms, native ${rs.firstMs} ms`);
console.log(`  working set: powershell ${ps.mem} MB, native ${rs.mem} MB`);
console.log(`  CPU over 10 s with a dialog up: powershell ${ps.cpu.toFixed(2)} s, native ${rs.cpu.toFixed(2)} s`);
console.log(failures === 0 ? "ALL PASSED" : `${failures} FAILED`);
process.exit(failures === 0 ? 0 : 1);
