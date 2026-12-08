//! Native port of src/daemon/shim.ts: what an MCP client launches as
//! `ue-mcp-shim <uproject>`. It finds or starts the project's daemon exactly as
//! the JS shim does and relays stdio MCP to it over the daemon's WebSocket.
//!
//! Differences from the JS shim, all for not having the TypeScript server here:
//! - `initialize` is answered with the instructions the daemon gives the shim's
//!   own initialize, or, while a cold daemon starts, with the ones it gave last
//!   time (cached beside the discovery file).
//! - When no daemon can be started, the in-process server runs as a child
//!   `node dist/index.js <uproject>` behind the same stdio.
//! - Anything that is not one project argument (CLI commands, flags, several
//!   projects, `server.mode: in-process`) runs `node dist/index.js` as is.

use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Map, Value};
use sha1::{Digest, Sha1};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::{client::IntoClientRequest, Message};

const START_TIMEOUT: Duration = Duration::from_secs(120);
const NO_STARTER_GRACE: Duration = Duration::from_secs(20);
const NPX_STARTER_GRACE: Duration = Duration::from_secs(90);
const DAEMON_LOST: i64 = -32001;
const SHIM_INITIALIZE_ID: &str = "ue-mcp-shim-initialize";
/// Used only when the package's own contract can't be read; see Pkg::daemon_api_version.
const DAEMON_API_VERSION_FALLBACK: i64 = 1;
const START_LOCK_STALE: Duration = Duration::from_secs(5 * 60);
const UNREADABLE_LOCK_GRACE: Duration = Duration::from_secs(10);
const NPX_AGE_GATE_OVERRIDE: &str = "--min-release-age=0";
/// @modelcontextprotocol/sdk's SUPPORTED_PROTOCOL_VERSIONS, newest first.
const SUPPORTED_PROTOCOL_VERSIONS: &[&str] = &["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05", "2024-10-07"];
/// How long `initialize` waits for the daemon's instructions before answering from the cache, or without.
const INIT_WAIT_CACHED: Duration = Duration::from_secs(2);
const INIT_WAIT_UNCACHED: Duration = Duration::from_secs(20);
const SPAWN_FLAG: &str = "--ue-mcp-spawn-outside-tree";

// ── logging ──────────────────────────────────────────────────────────

fn log_level_ok(level: u8) -> bool {
    let t = match std::env::var("UE_MCP_LOG_LEVEL").unwrap_or_default().to_lowercase().as_str() {
        "debug" => 10,
        "warn" => 30,
        "error" => 40,
        _ => 20,
    };
    level >= t
}
macro_rules! log {
    ($lvl:expr, $n:expr, $($a:tt)*) => {
        if log_level_ok($n) { eprintln!("[ue-mcp] {} shim: {}", $lvl, format!($($a)*)); }
    };
}
macro_rules! info { ($($a:tt)*) => { log!("info", 20, $($a)*) }; }
macro_rules! warn { ($($a:tt)*) => { log!("warn", 30, $($a)*) }; }
macro_rules! error { ($($a:tt)*) => { log!("error", 40, $($a)*) }; }

// ── package, node, paths ─────────────────────────────────────────────

struct Pkg {
    root: PathBuf,
    version: String,
    node: PathBuf,
    daemon_api_version: i64,
}

impl Pkg {
    fn locate() -> Result<Pkg, String> {
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        // <root>/native/win32-x64/ue-mcp-shim.exe
        let root = std::env::var_os("UE_MCP_PACKAGE_ROOT")
            .map(PathBuf::from)
            .or_else(|| exe.parent()?.parent()?.parent().map(Path::to_path_buf))
            .ok_or("cannot find the ue-mcp package root")?;
        let version = std::fs::read_to_string(root.join("package.json"))
            .ok()
            .and_then(|t| serde_json::from_str::<Value>(&t).ok())
            .and_then(|v| v.get("version")?.as_str().map(String::from))
            .unwrap_or_else(|| "0.0.0".into());
        let node = std::env::var_os("UE_MCP_NODE").map(PathBuf::from).or_else(find_node).ok_or("node was not found on PATH")?;
        let daemon_api_version = read_daemon_api_version(&root).unwrap_or(DAEMON_API_VERSION_FALLBACK);
        Ok(Pkg { root, version, node, daemon_api_version })
    }

    fn entry(&self) -> PathBuf {
        self.root.join("dist").join("index.js")
    }

    /// npm's npx entry beside node, as npxCliPath finds it.
    fn npx_cli(&self) -> Option<PathBuf> {
        let dir = self.node.parent()?;
        let p = if cfg!(windows) {
            dir.join("node_modules").join("npm").join("bin").join("npx-cli.js")
        } else {
            dir.join("..").join("lib").join("node_modules").join("npm").join("bin").join("npx-cli.js")
        };
        p.exists().then_some(p)
    }
}

/// The package's DAEMON_API_VERSION, read from its compiled contract so an upstream bump (1.4.16 went 1 -> 2) needs no
/// rebuild: a shim with a stale number rejects every daemon it starts and falls back to serving in process.
fn read_daemon_api_version(root: &Path) -> Option<i64> {
    let js = std::fs::read_to_string(root.join("dist").join("contract").join("daemon.js")).ok()?;
    let rest = &js[js.find("DAEMON_API_VERSION = ")? + "DAEMON_API_VERSION = ".len()..];
    rest[..rest.find(|c: char| !c.is_ascii_digit())?].parse().ok()
}

fn find_node() -> Option<PathBuf> {
    let name = if cfg!(windows) { "node.exe" } else { "node" };
    std::env::split_paths(&std::env::var_os("PATH")?).map(|d| d.join(name)).find(|p| p.is_file())
}

/// Node's path.resolve for an absolute-or-relative path: absolute, `.` and `..` folded.
fn resolve(p: &str) -> String {
    let path = Path::new(p);
    let abs = if path.is_absolute() { path.to_path_buf() } else { std::env::current_dir().unwrap_or_default().join(path) };
    let mut out = PathBuf::new();
    for c in abs.components() {
        match c {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    let s = out.to_string_lossy().to_string();
    if cfg!(windows) { s.replace('/', "\\") } else { s }
}

fn dirname(p: &str) -> String {
    Path::new(p).parent().map(|d| d.to_string_lossy().to_string()).unwrap_or_default()
}

fn normalize_project_root(dir: &str) -> String {
    dir.replace('\\', "/").trim_end_matches('/').to_lowercase()
}

fn project_key(project_dir: &str) -> String {
    let h = Sha1::digest(normalize_project_root(project_dir).as_bytes());
    h.iter().map(|b| format!("{b:02x}")).collect::<String>()[..16].to_string()
}

fn user_dir() -> PathBuf {
    let home = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).map(PathBuf::from).unwrap_or_default();
    home.join(".ue-mcp")
}

fn daemon_dir() -> PathBuf {
    std::env::var_os("UE_MCP_DAEMON_DIR").map(PathBuf::from).unwrap_or_else(|| user_dir().join("daemons"))
}

fn now_ms() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64() * 1000.0).unwrap_or(0.0)
}

// ── versions ─────────────────────────────────────────────────────────

fn parse_version(v: &str) -> Option<(u64, u64, u64, Option<String>)> {
    let v = v.trim();
    let v = v.split('+').next()?;
    let (core, pre) = match v.split_once('-') {
        Some((c, p)) => (c, Some(p.to_string())),
        None => (v, None),
    };
    let mut parts = core.split('.');
    let num = |s: Option<&str>| -> Option<u64> {
        match s {
            None => Some(0),
            Some(s) if !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) => s.parse().ok(),
            _ => None,
        }
    };
    let major = num(Some(parts.next()?))?;
    let minor = num(parts.next())?;
    let patch = num(parts.next())?;
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch, pre))
}

fn compare_prerelease(a: &Option<String>, b: &Option<String>) -> std::cmp::Ordering {
    use std::cmp::Ordering::*;
    match (a, b) {
        (None, None) => Equal,
        (None, _) => Greater,
        (_, None) => Less,
        (Some(a), Some(b)) => {
            let (l, r): (Vec<&str>, Vec<&str>) = (a.split('.').collect(), b.split('.').collect());
            for i in 0..l.len().max(r.len()) {
                let (Some(x), Some(y)) = (l.get(i), r.get(i)) else { return if l.len() < r.len() { Less } else { Greater } };
                let (xn, yn) = (x.bytes().all(|c| c.is_ascii_digit()), y.bytes().all(|c| c.is_ascii_digit()));
                let o = match (xn, yn) {
                    (true, true) => x.parse::<u64>().unwrap_or(0).cmp(&y.parse::<u64>().unwrap_or(0)),
                    (true, false) => Less,
                    (false, true) => Greater,
                    _ => x.cmp(y),
                };
                if o != Equal {
                    return o;
                }
            }
            Equal
        }
    }
}

fn compare_versions(a: &str, b: &str) -> std::cmp::Ordering {
    match (parse_version(a), parse_version(b)) {
        (Some(x), Some(y)) => (x.0, x.1, x.2).cmp(&(y.0, y.1, y.2)).then_with(|| compare_prerelease(&x.3, &y.3)),
        _ => a.cmp(b),
    }
}

/// daemonVersionFor: a binary bridge newer than this package names the daemon's version.
/// The plugin is looked for where installedBridge looks, less a live editor's instance record.
fn daemon_version_for(project_dir: &str, own: &str) -> String {
    let Some(dir) = plugin_dir(Path::new(project_dir)) else { return own.into() };
    let marker = std::fs::read_to_string(dir.join(".ue-mcp-install.json")).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok());
    let kind = marker.as_ref().and_then(|m| m.get("kind")?.as_str().map(String::from)).or_else(|| {
        if dir.join("Source").exists() {
            Some("source".into())
        } else if dir.join("Binaries").exists() {
            Some("binary".into())
        } else {
            None
        }
    });
    let version = marker
        .as_ref()
        .and_then(|m| m.get("version")?.as_str().filter(|s| !s.is_empty()).map(String::from))
        .or_else(|| {
            let t = std::fs::read_to_string(dir.join("UE_MCP_Bridge.uplugin")).ok()?;
            serde_json::from_str::<Value>(&t).ok()?.get("VersionName")?.as_str().filter(|s| !s.is_empty()).map(String::from)
        });
    match (kind.as_deref(), version) {
        (Some("binary"), Some(v)) if compare_versions(own, &v).is_lt() => v,
        _ => own.into(),
    }
}

fn plugin_dir(project_dir: &Path) -> Option<PathBuf> {
    let d = project_dir.join("Plugins").join("UE_MCP_Bridge");
    if d.join("UE_MCP_Bridge.uplugin").exists() {
        return Some(d);
    }
    fn scan(dir: &Path, depth: i32) -> Option<PathBuf> {
        if depth < 0 {
            return None;
        }
        let entries: Vec<_> = std::fs::read_dir(dir).ok()?.flatten().collect();
        if entries.iter().any(|e| e.file_type().map(|t| t.is_file()).unwrap_or(false) && e.file_name().to_string_lossy().to_lowercase() == "ue_mcp_bridge.uplugin") {
            return Some(dir.to_path_buf());
        }
        for e in entries {
            let n = e.file_name().to_string_lossy().to_string();
            if !e.file_type().map(|t| t.is_dir()).unwrap_or(false) || n == "Binaries" || n == "Intermediate" || n == "Source" {
                continue;
            }
            if let Some(hit) = scan(&e.path(), depth - 1) {
                return Some(hit);
            }
        }
        None
    }
    scan(&project_dir.join("Plugins"), 3)
}

// ── processes ────────────────────────────────────────────────────────

#[cfg(windows)]
fn is_pid_alive(pid: i64) -> bool {
    use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, ERROR_ACCESS_DENIED};
    use windows_sys::Win32::System::Threading::{GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};
    if pid <= 0 || pid > u32::MAX as i64 {
        return false;
    }
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid as u32);
        if h.is_null() {
            return GetLastError() == ERROR_ACCESS_DENIED;
        }
        let mut code = 0u32;
        let ok = GetExitCodeProcess(h, &mut code);
        CloseHandle(h);
        ok == 0 || code == 259
    }
}

#[cfg(not(windows))]
fn is_pid_alive(pid: i64) -> bool {
    pid > 0 && Path::new(&format!("/proc/{pid}")).exists()
}

/// Start `program args` with its output appended to `log`, outside this process's tree:
/// through a copy of this binary that exits once the target has started (#1274).
fn spawn_outside_tree(program: &Path, args: &[String], log: &Path) -> std::io::Result<()> {
    let exe = std::env::current_exe()?;
    let mut c = std::process::Command::new(exe);
    c.arg(SPAWN_FLAG).arg(log).arg(program).args(args).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        c.creation_flags(CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP);
    }
    let status = c.status()?;
    if status.success() { Ok(()) } else { Err(std::io::Error::other(format!("the spawn trampoline exited with {status}"))) }
}

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
#[cfg(windows)]
const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
#[cfg(windows)]
const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;

/// The trampoline's side of spawn_outside_tree.
fn trampoline(args: &[String]) -> i32 {
    let [log, program, rest @ ..] = args else { return 2 };
    let out = match std::fs::OpenOptions::new().create(true).append(true).open(log) {
        Ok(f) => f,
        Err(e) => {
            eprintln!("cannot open {log}: {e}");
            return 1;
        }
    };
    let make = |breakaway: bool| -> std::io::Result<std::process::Child> {
        let mut c = std::process::Command::new(program);
        c.args(rest).stdin(Stdio::null()).stdout(out.try_clone()?).stderr(out.try_clone()?);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            let flags = CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP;
            c.creation_flags(if breakaway { flags | CREATE_BREAKAWAY_FROM_JOB } else { flags });
        }
        #[cfg(not(windows))]
        let _ = breakaway;
        c.spawn()
    };
    // A job that forbids breakaway refuses the flag; the process then stays in the job, as Node's would.
    match make(true).or_else(|_| make(false)) {
        Ok(_) => 0,
        Err(e) => {
            eprintln!("could not start {program}: {e}");
            1
        }
    }
}

// ── discovery and the start lock ─────────────────────────────────────

#[derive(Clone, Debug)]
struct Discovery {
    pid: i64,
    port: u16,
    token: String,
    version: String,
    api_version: i64,
}

fn discovery_path(project_dir: &str) -> PathBuf {
    daemon_dir().join(format!("{}.json", project_key(project_dir)))
}

fn read_discovery(project_dir: &str) -> Option<Discovery> {
    let v: Value = serde_json::from_str(&std::fs::read_to_string(discovery_path(project_dir)).ok()?).ok()?;
    let pid = v.get("pid")?.as_f64()? as i64;
    let port = v.get("port")?.as_f64()? as u16;
    let token = v.get("token")?.as_str()?.to_string();
    if v.get("projectRoot")?.as_str()? != normalize_project_root(project_dir) {
        return None;
    }
    Some(Discovery {
        pid,
        port,
        token,
        version: v.get("version").and_then(Value::as_str).unwrap_or("0.0.0").to_string(),
        api_version: v.get("apiVersion").and_then(Value::as_f64).map(|f| f as i64).unwrap_or(0),
    })
}

/// discoveryIsStale: refused, a non-200, or another pid is proof; a timeout is not.
async fn discovery_is_stale(d: &Discovery) -> bool {
    let probe = async {
        let mut s = match tokio::net::TcpStream::connect(("127.0.0.1", d.port)).await {
            Ok(s) => s,
            Err(e) => return Some(e.kind() == std::io::ErrorKind::ConnectionRefused),
        };
        let req = format!("GET /v1/health HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nauthorization: Bearer {}\r\nConnection: close\r\n\r\n", d.port, d.token);
        if s.write_all(req.as_bytes()).await.is_err() {
            return Some(false);
        }
        let mut buf = Vec::new();
        if s.read_to_end(&mut buf).await.is_err() && buf.is_empty() {
            return Some(false);
        }
        let text = String::from_utf8_lossy(&buf);
        let Some((head, body)) = text.split_once("\r\n\r\n") else { return Some(true) };
        let status = head.lines().next().and_then(|l| l.split_whitespace().nth(1)).and_then(|c| c.parse::<u16>().ok());
        match status {
            None => return Some(true),
            Some(200) => {}
            Some(_) => return Some(true),
        }
        let body = if head.to_lowercase().contains("transfer-encoding: chunked") { dechunk(body) } else { body.to_string() };
        Some(match serde_json::from_str::<Value>(&body) {
            Ok(v) => v.get("pid").and_then(Value::as_f64).map(|p| p as i64) != Some(d.pid),
            Err(_) => true,
        })
    };
    tokio::time::timeout(Duration::from_secs(2), probe).await.ok().flatten().unwrap_or(false)
}

fn dechunk(mut s: &str) -> String {
    let mut out = String::new();
    while let Some((size, rest)) = s.split_once("\r\n") {
        let Ok(n) = usize::from_str_radix(size.trim(), 16) else { break };
        if n == 0 || rest.len() < n {
            break;
        }
        out.push_str(&rest[..n]);
        s = rest[n..].trim_start_matches("\r\n");
    }
    out
}

async fn read_answering_discovery(project_dir: &str) -> Option<Discovery> {
    let d = read_discovery(project_dir).filter(|d| is_pid_alive(d.pid))?;
    if !discovery_is_stale(&d).await {
        return Some(d);
    }
    if let Some(now) = read_discovery(project_dir) {
        if now.pid == d.pid && now.port == d.port && now.token == d.token {
            let _ = std::fs::remove_file(discovery_path(project_dir));
        }
    }
    None
}

fn live_start_lock(project_dir: &str) -> bool {
    let file = daemon_dir().join(format!("{}.start.lock", project_key(project_dir)));
    let Ok(meta) = std::fs::metadata(&file) else { return false };
    let Ok(raw) = std::fs::read_to_string(&file) else { return false };
    let parsed = serde_json::from_str::<Value>(&raw).ok().and_then(|v| Some((v.get("pid")?.as_f64()? as i64, v.get("at")?.as_f64()?)));
    match parsed {
        None => meta.modified().ok().and_then(|m| m.elapsed().ok()).map(|age| age < UNREADABLE_LOCK_GRACE).unwrap_or(true),
        Some((pid, at)) => is_pid_alive(pid) && now_ms() - at < START_LOCK_STALE.as_millis() as f64,
    }
}

fn daemon_command(pkg: &Pkg, uproject: &str, version: &str) -> Option<Vec<String>> {
    let abs = resolve(uproject);
    if version == pkg.version {
        return Some(vec![pkg.entry().to_string_lossy().to_string(), "daemon".into(), "run".into(), abs]);
    }
    let npx = pkg.npx_cli()?;
    Some(vec![
        npx.to_string_lossy().to_string(),
        "-y".into(),
        NPX_AGE_GATE_OVERRIDE.into(),
        format!("ue-mcp@{version}"),
        "daemon".into(),
        "run".into(),
        abs,
    ])
}

fn spawn_daemon(pkg: &Pkg, uproject: &str, version: &str, project_dir: &str, log: &Path) -> bool {
    let Some(args) = daemon_command(pkg, uproject, version) else {
        warn!("the bridge is {version}, newer than this ue-mcp {}, and npx was not found beside node to run it", pkg.version);
        return false;
    };
    let _ = std::fs::create_dir_all(daemon_dir());
    if let Err(e) = spawn_outside_tree(&pkg.node, &args, log) {
        warn!("could not start {} :: {e}", pkg.node.display());
    }
    let name = Path::new(project_dir).file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    info!("started daemon {version} for {name}");
    true
}

async fn ensure_daemon(pkg: &Pkg, uproject: &str) -> Result<Discovery, String> {
    let project_dir = dirname(&resolve(uproject));
    let log = daemon_dir().join(format!("{}.log", project_key(&project_dir)));
    let mut want = daemon_version_for(&project_dir, &pkg.version);
    let mut spawned_at: Option<Instant> = None;
    let mut saw_starter = false;
    let deadline = Instant::now() + START_TIMEOUT;
    while Instant::now() < deadline {
        if let Some(d) = read_answering_discovery(&project_dir).await {
            if d.api_version == pkg.daemon_api_version && compare_versions(&d.version, &want).is_ge() {
                return Ok(d);
            }
        }
        let starting = live_start_lock(&project_dir);
        if let Some(at) = spawned_at {
            if starting {
                saw_starter = true;
            } else if saw_starter || at.elapsed() > if want == pkg.version { NO_STARTER_GRACE } else { NPX_STARTER_GRACE } {
                if want == pkg.version {
                    return Err(format!("daemon for {project_dir} exited before it started; see {}", log.display()));
                }
                warn!("ue-mcp {want} did not start a daemon; starting this package's {} instead", pkg.version);
                want = pkg.version.clone();
                spawned_at = None;
                saw_starter = false;
                continue;
            }
        } else if !starting {
            if spawn_daemon(pkg, uproject, &want, &project_dir, &log) {
                spawned_at = Some(Instant::now());
            } else {
                want = pkg.version.clone();
            }
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    Err(format!("daemon for {project_dir} did not start within {}s; see {}", START_TIMEOUT.as_secs(), log.display()))
}

// ── the instructions cache ───────────────────────────────────────────

fn instructions_cache(project_dir: &str) -> PathBuf {
    daemon_dir().join(format!("{}.shim-instructions.json", project_key(project_dir)))
}

fn read_instructions_cache(project_dir: &str, version: &str) -> Option<String> {
    let v: Value = serde_json::from_str(&std::fs::read_to_string(instructions_cache(project_dir)).ok()?).ok()?;
    (v.get("version")?.as_str()? == version).then(|| v.get("instructions")?.as_str().map(String::from)).flatten()
}

fn write_instructions_cache(project_dir: &str, version: &str, text: &str) {
    let file = instructions_cache(project_dir);
    let tmp = file.with_extension(format!("{}.tmp", std::process::id()));
    let body = json!({ "version": version, "instructions": text }).to_string();
    if std::fs::write(&tmp, body).is_ok() && std::fs::rename(&tmp, &file).is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
}

// ── the relay ────────────────────────────────────────────────────────

enum Ev {
    Client(String),
    ClientEnd,
    /// A backend is connected: its generation and the channel its writer reads.
    Attached(u64, mpsc::UnboundedSender<String>),
    Backend(u64, String),
    BackendClosed(u64),
    ConnectFailed(String),
    InitTimeout,
}

fn negotiated_protocol_version(requested: Option<&Value>) -> String {
    match requested.and_then(Value::as_str) {
        Some(v) if SUPPORTED_PROTOCOL_VERSIONS.contains(&v) => v.to_string(),
        _ => SUPPORTED_PROTOCOL_VERSIONS[0].to_string(),
    }
}

fn id_key(id: &Value) -> String {
    id.to_string()
}

struct Shim {
    pkg: std::sync::Arc<Pkg>,
    uproject: String,
    project_dir: String,
    tx: mpsc::UnboundedSender<Ev>,
    out: tokio::io::Stdout,
    backend: Option<(u64, mpsc::UnboundedSender<String>)>,
    next_gen: u64,
    ready: bool,
    ever_ready: bool,
    initialize: Option<Map<String, Value>>,
    init_tx: tokio::sync::watch::Sender<Option<String>>,
    /// The client's initialize, not answered yet: waiting for the daemon's instructions.
    pending_answer: Option<Value>,
    answered_instructions: Option<String>,
    waiting: Vec<Value>,
    queue: VecDeque<String>,
    listed_early: bool,
    in_process: bool,
}

impl Shim {
    async fn write(&mut self, line: &str) {
        let mut b = String::with_capacity(line.len() + 1);
        b.push_str(line);
        b.push('\n');
        if self.out.write_all(b.as_bytes()).await.is_err() || self.out.flush().await.is_err() {
            std::process::exit(0);
        }
    }

    async fn send_value(&mut self, v: &Value) {
        self.write(&v.to_string()).await;
    }

    fn send_to_backend(&mut self, raw: String, parsed: &Value) {
        if parsed.get("id").is_some() && parsed.get("method").is_some() {
            let id = parsed["id"].clone();
            if !self.waiting.iter().any(|w| id_key(w) == id_key(&id)) {
                self.waiting.push(id);
            }
        }
        if let Some((_, b)) = &self.backend {
            let _ = b.send(raw);
        }
    }

    async fn answer_initialize(&mut self, text: String) {
        let Some(m) = self.pending_answer.take() else { return };
        self.answered_instructions = Some(text.clone());
        let mut result = Map::new();
        result.insert("protocolVersion".into(), negotiated_protocol_version(m.get("params").and_then(|p| p.get("protocolVersion"))).into());
        result.insert(
            "capabilities".into(),
            json!({ "tools": { "listChanged": true }, "resources": { "listChanged": true }, "prompts": { "listChanged": true } }),
        );
        result.insert("serverInfo".into(), json!({ "name": "ue-mcp", "version": self.pkg.version }));
        if !text.is_empty() {
            result.insert("instructions".into(), text.into());
        }
        let reply = json!({ "jsonrpc": "2.0", "id": m["id"].clone(), "result": result });
        self.send_value(&reply).await;
    }

    async fn on_client(&mut self, line: String) {
        let Ok(m) = serde_json::from_str::<Value>(&line) else { return };
        if m.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
            return;
        }
        let method = m.get("method").and_then(Value::as_str);
        let has_id = m.get("id").is_some();
        if method == Some("initialize") && has_id {
            self.initialize = m.as_object().cloned();
            self.pending_answer = Some(m.clone());
            let _ = self.init_tx.send(Some(self.client_name()));
            let wait = if read_instructions_cache(&self.project_dir, &self.pkg.version).is_some() { INIT_WAIT_CACHED } else { INIT_WAIT_UNCACHED };
            let tx = self.tx.clone();
            tokio::spawn(async move {
                tokio::time::sleep(wait).await;
                let _ = tx.send(Ev::InitTimeout);
            });
            // A backend already connected was waiting for this to introduce the client.
            if self.backend.is_some() && !self.ready {
                self.introduce();
            }
            return;
        }
        if method == Some("notifications/initialized") {
            return;
        }
        if method == Some("ping") && has_id {
            let reply = json!({ "jsonrpc": "2.0", "id": m["id"].clone(), "result": {} });
            self.send_value(&reply).await;
            return;
        }
        if self.ready {
            self.send_to_backend(line, &m);
            return;
        }
        if !self.ever_ready && method == Some("tools/list") {
            self.listed_early = true;
        }
        self.queue.push_back(line);
    }

    fn client_name(&self) -> String {
        self.initialize
            .as_ref()
            .and_then(|m| m.get("params")?.get("clientInfo")?.get("name")?.as_str().map(String::from))
            .unwrap_or_else(|| "stdio-shim".into())
    }

    /// Send the client's initialize, under the shim's own id, to the current backend.
    fn introduce(&mut self) {
        let (Some(init), Some((_, b))) = (&self.initialize, &self.backend) else { return };
        let mut m = init.clone();
        m.insert("id".into(), SHIM_INITIALIZE_ID.into());
        let _ = b.send(Value::Object(m).to_string());
    }

    async fn on_backend(&mut self, raw: String) {
        let Ok(m) = serde_json::from_str::<Value>(&raw) else { return };
        if m.get("id").is_some() && m.get("method").is_none() {
            if m["id"].as_str() == Some(SHIM_INITIALIZE_ID) {
                self.handshake_done(m).await;
                return;
            }
            let k = id_key(&m["id"]);
            self.waiting.retain(|w| id_key(w) != k);
        }
        // Re-serialized only if the frame is not one compact line already.
        if raw.contains('\n') {
            self.send_value(&m).await;
        } else {
            self.write(&raw).await;
        }
    }

    async fn handshake_done(&mut self, m: Value) {
        if let Some(e) = m.get("error") {
            error!("the server refused initialize :: {e}");
        }
        let theirs = m.get("result").and_then(|r| r.get("instructions")).and_then(Value::as_str).unwrap_or("").to_string();
        if m.get("result").is_some() {
            if !self.in_process {
                write_instructions_cache(&self.project_dir, &self.pkg.version, &theirs);
            }
            if self.pending_answer.is_some() {
                self.answer_initialize(theirs.clone()).await;
            } else if self.answered_instructions.as_deref().is_some_and(|a| a != theirs) {
                warn!("the server's initialize instructions differ from the ones this client was given; the client keeps its own until it reconnects");
            }
        }
        if let Some((_, b)) = &self.backend {
            let _ = b.send(json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }).to_string());
        }
        self.ready = true;
        let first = !self.ever_ready;
        self.ever_ready = true;
        while let Some(line) = self.queue.pop_front() {
            if let Ok(v) = serde_json::from_str::<Value>(&line) {
                self.send_to_backend(line, &v);
            }
        }
        if first && self.listed_early {
            self.send_value(&json!({ "jsonrpc": "2.0", "method": "notifications/tools/list_changed" })).await;
        }
    }

    async fn on_backend_closed(&mut self) {
        self.backend = None;
        self.ready = false;
        for id in std::mem::take(&mut self.waiting) {
            let reply = json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": { "code": DAEMON_LOST, "message": "The ue-mcp daemon stopped while this call was in flight. Its outcome is unknown: read the state back before retrying." },
            });
            self.send_value(&reply).await;
        }
        if self.in_process {
            error!("the in-process server exited");
            std::process::exit(1);
        }
        warn!("daemon connection lost; reconnecting");
        self.start_connecting(true);
    }

    fn start_connecting(&mut self, reconnect: bool) {
        self.next_gen += 1;
        let gen = self.next_gen;
        let pkg = self.pkg.clone();
        let uproject = self.uproject.clone();
        let tx = self.tx.clone();
        let init_rx = self.init_tx.subscribe();
        tokio::spawn(async move {
            let mut attempt: u32 = 0;
            loop {
                match connect_daemon(&pkg, &uproject, gen, init_rx.clone(), tx.clone()).await {
                    Ok(()) => {
                        if reconnect {
                            info!("reconnected to daemon");
                        }
                        return;
                    }
                    Err(e) if !reconnect => {
                        let _ = tx.send(Ev::ConnectFailed(e));
                        return;
                    }
                    Err(e) => {
                        if attempt == 0 {
                            warn!("daemon not reachable yet :: {e}");
                        }
                        tokio::time::sleep(Duration::from_millis((250u64 << attempt.min(5)).min(5000))).await;
                        attempt += 1;
                    }
                }
            }
        });
    }

    fn start_in_process(&mut self) {
        self.in_process = true;
        let gen = self.next_gen + 1;
        self.next_gen = gen;
        let mut c = tokio::process::Command::new(&self.pkg.node);
        c.arg(self.pkg.entry()).arg(&self.uproject).env("UE_MCP_SERVER_MODE", "in-process");
        c.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::inherit());
        #[cfg(windows)]
        c.creation_flags(CREATE_NO_WINDOW);
        let mut child = match c.spawn() {
            Ok(ch) => ch,
            Err(e) => {
                error!("could not start a server in process either :: {e}");
                std::process::exit(1);
            }
        };
        let mut stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let (btx, mut brx) = mpsc::unbounded_channel::<String>();
        tokio::spawn(async move {
            while let Some(line) = brx.recv().await {
                if stdin.write_all(format!("{line}\n").as_bytes()).await.is_err() {
                    break;
                }
            }
            // Dropping stdin ends the child's session unless it outlives its client.
        });
        let tx = self.tx.clone();
        tokio::spawn(async move {
            let mut lines = BufReader::new(stdout).lines();
            while let Ok(Some(l)) = lines.next_line().await {
                let _ = tx.send(Ev::Backend(gen, l));
            }
            let _ = child.wait().await;
            let _ = tx.send(Ev::BackendClosed(gen));
        });
        let _ = self.tx.send(Ev::Attached(gen, btx));
    }
}

/// ensureDaemon, then the socket once the client's name is known. Posts Attached and the frames.
async fn connect_daemon(
    pkg: &Pkg,
    uproject: &str,
    gen: u64,
    mut init_rx: tokio::sync::watch::Receiver<Option<String>>,
    tx: mpsc::UnboundedSender<Ev>,
) -> Result<(), String> {
    let d = ensure_daemon(pkg, uproject).await?;
    let client = loop {
        if let Some(name) = init_rx.borrow().clone() {
            break name;
        }
        if init_rx.changed().await.is_err() {
            return Err("closed".into());
        }
    };
    let mut req = format!("ws://127.0.0.1:{}/v1/mcp", d.port).into_client_request().map_err(|e| e.to_string())?;
    req.headers_mut().insert("authorization", format!("Bearer {}", d.token).parse().map_err(|_| "bad token")?);
    req.headers_mut().insert("x-ue-mcp-client", client.parse().unwrap_or_else(|_| "stdio-shim".parse().unwrap()));
    // A subagent with its own connection names its primary (upstream #2075).
    if let Some(parent) = std::env::var("UE_MCP_PARENT_SESSION").ok().filter(|p| !p.is_empty()).and_then(|p| p.parse().ok()) {
        req.headers_mut().insert("x-ue-mcp-parent", parent);
    }
    let (ws, _) = tokio_tungstenite::connect_async(req).await.map_err(|e| e.to_string())?;
    let (mut sink, mut stream) = ws.split();
    let (btx, mut brx) = mpsc::unbounded_channel::<String>();
    tokio::spawn(async move {
        while let Some(text) = brx.recv().await {
            if sink.send(Message::Text(text.into())).await.is_err() {
                break;
            }
        }
        let _ = sink.close().await;
    });
    let _ = tx.send(Ev::Attached(gen, btx));
    let rtx = tx.clone();
    tokio::spawn(async move {
        while let Some(msg) = stream.next().await {
            match msg {
                Ok(Message::Text(t)) => {
                    let _ = rtx.send(Ev::Backend(gen, t.to_string()));
                }
                Ok(Message::Binary(b)) => {
                    let _ = rtx.send(Ev::Backend(gen, String::from_utf8_lossy(&b).to_string()));
                }
                Ok(Message::Close(_)) | Err(_) => break,
                _ => {}
            }
        }
        let _ = rtx.send(Ev::BackendClosed(gen));
    });
    Ok(())
}

/// Anything other than one .uproject to serve goes to the Node CLI unchanged.
fn run_node_cli(pkg: &Pkg, args: &[String]) -> i32 {
    let mut c = std::process::Command::new(&pkg.node);
    c.arg(pkg.entry()).args(args);
    match c.status() {
        Ok(s) => s.code().unwrap_or(1),
        Err(e) => {
            error!("could not start node :: {e}");
            1
        }
    }
}

/// resolveServerMode, for the env var and `server.mode` in ue-mcp.yml.
fn configured_in_process(project_dir: &str) -> bool {
    match std::env::var("UE_MCP_SERVER_MODE").map(|v| v.trim().to_lowercase()) {
        Ok(v) if v == "in-process" => return true,
        Ok(v) if v == "daemon" => return false,
        _ => {}
    }
    let Ok(text) = std::fs::read_to_string(Path::new(project_dir).join("ue-mcp.yml")) else { return false };
    let mut in_server: Option<usize> = None;
    for line in text.lines() {
        let indent = line.len() - line.trim_start().len();
        let t = line.trim();
        if t.is_empty() || t.starts_with('#') {
            continue;
        }
        if let Some(i) = in_server {
            if indent <= i {
                in_server = None;
            } else if let Some(v) = t.strip_prefix("mode:") {
                return v.split('#').next().unwrap_or("").trim().trim_matches(|c| c == '"' || c == '\'').to_lowercase() == "in-process";
            }
        }
        if t == "server:" {
            in_server = Some(indent);
        }
    }
    false
}

/// Rust's spawn on Windows passes every inheritable handle on, and the client's pipes are inheritable: a daemon
/// started from here would hold the client's stdio open for its whole life. Node passes only the stdio it is given.
#[cfg(windows)]
fn keep_stdio_to_self() {
    use windows_sys::Win32::Foundation::{SetHandleInformation, HANDLE_FLAG_INHERIT};
    use windows_sys::Win32::System::Console::{GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE};
    for which in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
        unsafe {
            let h = GetStdHandle(which);
            if !h.is_null() && h != windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE {
                SetHandleInformation(h, HANDLE_FLAG_INHERIT, 0);
            }
        }
    }
}
#[cfg(not(windows))]
fn keep_stdio_to_self() {}

fn main() {
    keep_stdio_to_self();
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some(SPAWN_FLAG) {
        std::process::exit(trampoline(&args[1..]));
    }
    let pkg = match Pkg::locate() {
        Ok(p) => p,
        Err(e) => {
            error!("{e}");
            std::process::exit(1);
        }
    };
    let positional: Vec<&String> = args.iter().filter(|a| !a.starts_with('-')).collect();
    let serve = positional.len() == 1 && positional.len() == args.len() && positional[0].to_lowercase().ends_with(".uproject");
    if !serve || configured_in_process(&dirname(&resolve(&args[0]))) {
        std::process::exit(run_node_cli(&pkg, &args));
    }
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("runtime");
    rt.block_on(run(pkg, args[0].clone()));
}

async fn run(pkg: Pkg, uproject: String) {
    let (tx, mut rx) = mpsc::unbounded_channel::<Ev>();
    let (init_tx, _) = tokio::sync::watch::channel(None);
    let project_dir = dirname(&resolve(&uproject));
    let mut shim = Shim {
        pkg: std::sync::Arc::new(pkg),
        uproject,
        project_dir,
        tx: tx.clone(),
        out: tokio::io::stdout(),
        backend: None,
        next_gen: 0,
        ready: false,
        ever_ready: false,
        initialize: None,
        init_tx,
        pending_answer: None,
        answered_instructions: None,
        waiting: Vec::new(),
        queue: VecDeque::new(),
        listed_early: false,
        in_process: false,
    };

    let stdin_tx = tx.clone();
    tokio::spawn(async move {
        let mut r = BufReader::new(tokio::io::stdin());
        let mut buf = Vec::new();
        loop {
            buf.clear();
            match r.read_until(b'\n', &mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    if buf.last() != Some(&b'\n') {
                        // A partial last line is never a message, as in the SDK's ReadBuffer.
                        break;
                    }
                    buf.pop();
                    if buf.last() == Some(&b'\r') {
                        buf.pop();
                    }
                    let _ = stdin_tx.send(Ev::Client(String::from_utf8_lossy(&buf).to_string()));
                }
            }
        }
        let _ = stdin_tx.send(Ev::ClientEnd);
    });

    shim.start_connecting(false);

    while let Some(ev) = rx.recv().await {
        match ev {
            Ev::Client(line) => shim.on_client(line).await,
            Ev::ClientEnd => {
                shim.backend = None;
                // Give writers a moment to flush their close.
                tokio::time::sleep(Duration::from_millis(50)).await;
                std::process::exit(0);
            }
            Ev::Attached(gen, b) => {
                if gen != shim.next_gen {
                    continue;
                }
                shim.backend = Some((gen, b));
                shim.ready = false;
                shim.introduce();
            }
            Ev::Backend(gen, raw) => {
                if shim.backend.as_ref().map(|b| b.0) == Some(gen) {
                    shim.on_backend(raw).await;
                }
            }
            Ev::BackendClosed(gen) => {
                if shim.backend.as_ref().map(|b| b.0) == Some(gen) {
                    shim.on_backend_closed().await;
                }
            }
            Ev::ConnectFailed(e) => {
                warn!("daemon unavailable; serving in process :: {e}");
                shim.start_in_process();
            }
            Ev::InitTimeout => {
                if shim.pending_answer.is_some() {
                    let cached = read_instructions_cache(&shim.project_dir, &shim.pkg.version).unwrap_or_default();
                    shim.answer_initialize(cached).await;
                }
            }
        }
    }
}
