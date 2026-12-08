//! Drop-in for native-dialogs.ts's PowerShell scripts.
//!
//!   ue-mcp-dialogs watch <parentPid> <intervalMs> <name,name,...>
//!     `{"ready":true}`, then one `{"dialogs":[...]}` line when the list changes
//!     and every 10 s regardless. Exits when the parent exits or stdout closes.
//!   ue-mcp-dialogs press <hwnd> <pid> <labelBase64> <waitMs>
//!     Prints the press code the PowerShell press script prints.
#![cfg_attr(not(windows), allow(dead_code))]

#[cfg(windows)]
fn main() {
    std::process::exit(win::run(std::env::args().skip(1).collect()));
}

#[cfg(not(windows))]
fn main() {
    eprintln!("ue-mcp-dialogs runs on Windows only");
    std::process::exit(2);
}

#[cfg(windows)]
mod win {
    use base64::Engine;
    use serde::Serialize;
    use std::collections::{HashMap, HashSet};
    use std::ffi::c_void;
    use std::io::Write;
    use std::time::{Duration, Instant};
    use windows_sys::Win32::Foundation::*;
    use windows_sys::Win32::System::Threading::*;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::IsWindowEnabled;
    use windows_sys::Win32::UI::WindowsAndMessaging::*;

    #[link(name = "ntdll")]
    extern "system" {
        fn NtQueryInformationProcess(h: HANDLE, class: u32, info: *mut c_void, len: u32, ret: *mut u32) -> i32;
    }
    #[link(name = "user32")]
    extern "system" {
        fn InternalGetWindowText(h: HWND, s: *mut u16, n: i32) -> i32;
        fn IsHungAppWindow(h: HWND) -> BOOL;
    }

    #[derive(Serialize, PartialEq)]
    #[serde(rename_all = "camelCase")]
    struct Ctl {
        class_name: String,
        text: String,
        id: i32,
        visible: bool,
        enabled: bool,
    }

    #[derive(Serialize, PartialEq)]
    #[serde(rename_all = "camelCase")]
    struct Dlg {
        hwnd: String,
        pid: u32,
        process_name: String,
        command_line: Option<String>,
        class_name: String,
        title: String,
        hung: bool,
        controls: Vec<Ctl>,
    }

    fn wstr(buf: &[u16], n: i32) -> String {
        String::from_utf16_lossy(&buf[..n.max(0) as usize])
    }

    fn text(h: HWND) -> String {
        let mut b = vec![0u16; 4096];
        let n = unsafe { InternalGetWindowText(h, b.as_mut_ptr(), b.len() as i32) };
        wstr(&b, n)
    }

    fn class(h: HWND) -> String {
        let mut b = [0u16; 256];
        let n = unsafe { GetClassNameW(h, b.as_mut_ptr(), b.len() as i32) };
        wstr(&b, n)
    }

    fn window_pid(h: HWND) -> u32 {
        let mut pid = 0u32;
        unsafe { GetWindowThreadProcessId(h, &mut pid) };
        pid
    }

    unsafe extern "system" fn collect(h: HWND, l: LPARAM) -> BOOL {
        (*(l as *mut Vec<HWND>)).push(h);
        1
    }

    fn top_windows() -> Vec<HWND> {
        let mut v: Vec<HWND> = Vec::new();
        unsafe { EnumWindows(Some(collect), &mut v as *mut _ as LPARAM) };
        v
    }

    fn children(h: HWND) -> Vec<HWND> {
        let mut v: Vec<HWND> = Vec::new();
        unsafe { EnumChildWindows(h, Some(collect), &mut v as *mut _ as LPARAM) };
        v
    }

    /// The image name without `.exe`, as .NET's Process.ProcessName gives it.
    fn process_name(pid: u32) -> Option<String> {
        unsafe {
            let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if h.is_null() {
                return None;
            }
            let mut buf = vec![0u16; 32768];
            let mut len = buf.len() as u32;
            let ok = QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, buf.as_mut_ptr(), &mut len);
            CloseHandle(h);
            if ok == 0 {
                return None;
            }
            let full = String::from_utf16_lossy(&buf[..len as usize]);
            let file = full.rsplit(['\\', '/']).next().unwrap_or(&full).to_string();
            Some(match file.len().checked_sub(4) {
                Some(i) if file.is_char_boundary(i) && file[i..].eq_ignore_ascii_case(".exe") => file[..i].to_string(),
                _ => file,
            })
        }
    }

    fn command_line(pid: u32) -> Option<String> {
        unsafe {
            let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if h.is_null() {
                return None;
            }
            const PROCESS_COMMAND_LINE_INFORMATION: u32 = 60;
            let mut len = 0u32;
            NtQueryInformationProcess(h, PROCESS_COMMAND_LINE_INFORMATION, std::ptr::null_mut(), 0, &mut len);
            let mut result = None;
            if len > 0 {
                // A UNICODE_STRING header followed by its buffer; u64 keeps the pointer aligned.
                let mut buf = vec![0u64; (len as usize + 7) / 8];
                if NtQueryInformationProcess(h, PROCESS_COMMAND_LINE_INFORMATION, buf.as_mut_ptr() as *mut c_void, len, &mut len) >= 0 {
                    let base = buf.as_ptr() as *const u8;
                    let bytes = *(base as *const u16) as usize;
                    let ptr = *(base.add(8) as *const *const u16);
                    if !ptr.is_null() {
                        result = Some(String::from_utf16_lossy(std::slice::from_raw_parts(ptr, bytes / 2)));
                    }
                }
            }
            CloseHandle(h);
            result
        }
    }

    /// The script listed the named processes first and then their windows; finding the visible
    /// dialogs first and naming only their owners gives the same list at a fraction of the cost.
    fn scan(names: &HashSet<String>, cmd: &mut HashMap<u32, Option<String>>) -> Vec<Dlg> {
        let mut found = Vec::new();
        let mut owners: HashMap<u32, Option<String>> = HashMap::new();
        for h in top_windows() {
            if unsafe { IsWindowVisible(h) } == 0 || class(h) != "#32770" {
                continue;
            }
            let pid = window_pid(h);
            let pname = owners
                .entry(pid)
                .or_insert_with(|| process_name(pid).filter(|n| names.contains(&n.to_lowercase())))
                .clone();
            let Some(pname) = pname else { continue };
            let controls = children(h)
                .into_iter()
                .map(|c| Ctl {
                    class_name: class(c),
                    text: text(c),
                    id: unsafe { GetDlgCtrlID(c) },
                    visible: unsafe { IsWindowVisible(c) } != 0,
                    enabled: unsafe { IsWindowEnabled(c) } != 0,
                })
                .collect();
            let command_line = cmd.entry(pid).or_insert_with(|| command_line(pid)).clone();
            found.push(Dlg {
                hwnd: (h as isize as i64).to_string(),
                pid,
                process_name: pname,
                command_line,
                class_name: "#32770".into(),
                title: text(h),
                hung: unsafe { IsHungAppWindow(h) } != 0,
                controls,
            });
        }
        // Command lines are kept per pid while it shows a dialog, so a reused pid is read afresh.
        cmd.retain(|pid, _| found.iter().any(|d| d.pid == *pid));
        found
    }

    fn watch(parent: u32, interval_ms: u32, names: &str) -> i32 {
        let names: HashSet<String> = names
            .split(',')
            .filter(|n| !n.is_empty() && n.chars().all(|c| c.is_ascii_alphanumeric() || "_.-".contains(c)))
            .map(|n| n.to_lowercase())
            .collect();
        let parent_h = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, parent) };
        if parent_h.is_null() {
            return 0;
        }
        let mut out = std::io::stdout().lock();
        if writeln!(out, "{{\"ready\":true}}").and_then(|_| out.flush()).is_err() {
            return 0;
        }
        let mut cmd: HashMap<u32, Option<String>> = HashMap::new();
        let mut last = String::new();
        let mut beat = Instant::now();
        loop {
            let found = scan(&names, &mut cmd);
            let json = serde_json::json!({ "dialogs": found }).to_string();
            if json != last || beat.elapsed() >= Duration::from_secs(10) {
                if writeln!(out, "{json}").and_then(|_| out.flush()).is_err() {
                    return 0;
                }
                last = json;
                beat = Instant::now();
            }
            if unsafe { WaitForSingleObject(parent_h, interval_ms) } != WAIT_TIMEOUT {
                return 0;
            }
        }
    }

    fn clean(label: &str) -> String {
        label.replace("&&", "\u{1}").replace('&', "").replace('\u{1}', "&").trim().to_string()
    }

    /// 0 pressed and closed, 1 pressed and still open, 2 no such window, 3 another process,
    /// 4 not a dialog, 5 no such button, 6 the button is disabled.
    fn press(hwnd: i64, pid: u32, label: &str, wait_ms: u32) -> i32 {
        let h = hwnd as isize as HWND;
        unsafe {
            if IsWindow(h) == 0 {
                return 2;
            }
            if window_pid(h) != pid {
                return 3;
            }
            if class(h) != "#32770" {
                return 4;
            }
            let want = label.to_lowercase();
            let target = children(h).into_iter().find(|&c| {
                class(c).eq_ignore_ascii_case("Button") && IsWindowVisible(c) != 0 && clean(&text(c)).to_lowercase() == want
            });
            let Some(target) = target else { return 5 };
            if IsWindowEnabled(target) == 0 {
                return 6;
            }
            let id = GetDlgCtrlID(target);
            PostMessageW(h, WM_COMMAND, (id & 0xFFFF) as WPARAM, target as LPARAM);
            let mut waited = 0;
            while waited < wait_ms {
                std::thread::sleep(Duration::from_millis(100));
                waited += 100;
                if IsWindow(h) == 0 || IsWindowVisible(h) == 0 {
                    return 0;
                }
            }
            1
        }
    }

    pub fn run(args: Vec<String>) -> i32 {
        let usage = || {
            eprintln!("usage: ue-mcp-dialogs watch <parentPid> <intervalMs> <names>\n       ue-mcp-dialogs press <hwnd> <pid> <labelBase64> <waitMs>");
            2
        };
        match args.first().map(String::as_str) {
            Some("watch") if args.len() == 4 => {
                let (Ok(parent), Ok(interval)) = (args[1].parse(), args[2].parse()) else { return usage() };
                watch(parent, interval, &args[3])
            }
            Some("press") if args.len() == 5 => {
                let (Ok(hwnd), Ok(pid), Ok(wait)) = (args[1].parse(), args[2].parse(), args[4].parse()) else { return usage() };
                let Ok(raw) = base64::engine::general_purpose::STANDARD.decode(&args[3]) else { return usage() };
                let code = press(hwnd, pid, &String::from_utf8_lossy(&raw), wait);
                println!("{code}");
                0
            }
            _ => usage(),
        }
    }
}
