//! Shows one native message box and exits when it is answered; for check-dialogs.mjs.
//! The box is kept off-screen and never takes focus, so a check run does not disturb the desktop.
#[cfg(windows)]
fn main() {
    use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
    use windows_sys::Win32::System::Threading::GetCurrentThreadId;
    use windows_sys::Win32::UI::WindowsAndMessaging::*;
    static mut ORIGINAL: isize = 0;
    unsafe extern "system" fn proc_(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
        if m == WM_WINDOWPOSCHANGING {
            let p = &mut *(l as *mut WINDOWPOS);
            p.x = -32000;
            p.y = -32000;
            p.flags = (p.flags & !SWP_NOMOVE) | SWP_NOACTIVATE;
        }
        CallWindowProcW(std::mem::transmute::<isize, WNDPROC>(ORIGINAL), h, m, w, l)
    }
    unsafe extern "system" fn hook(code: i32, w: WPARAM, l: LPARAM) -> LRESULT {
        if code == HCBT_CREATEWND as i32 && ORIGINAL == 0 {
            let mut cls = [0u16; 16];
            let n = GetClassNameW(w as HWND, cls.as_mut_ptr(), 16);
            if String::from_utf16_lossy(&cls[..n.max(0) as usize]) == "#32770" {
                let cs = (*(l as *const CBT_CREATEWNDW)).lpcs;
                (*cs).x = -32000;
                (*cs).y = -32000;
                ORIGINAL = SetWindowLongPtrW(w as HWND, GWLP_WNDPROC, proc_ as *const () as isize);
            }
        } else if code == HCBT_ACTIVATE as i32 {
            return 1;
        }
        CallNextHookEx(std::ptr::null_mut(), code, w, l)
    }
    // The off-screen move above doesn't always hold (the box has shown up centered on a monitor). Once the box has
    // laid itself out, make it fully transparent and move it again; it stays a real dialog for the watcher.
    unsafe extern "system" fn after(code: i32, w: WPARAM, l: LPARAM) -> LRESULT {
        if code >= 0 {
            let m = &*(l as *const CWPRETSTRUCT);
            if m.message == WM_INITDIALOG {
                let ex = GetWindowLongPtrW(m.hwnd, GWL_EXSTYLE);
                SetWindowLongPtrW(m.hwnd, GWL_EXSTYLE, ex | WS_EX_LAYERED as isize);
                SetLayeredWindowAttributes(m.hwnd, 0, 0, LWA_ALPHA);
                SetWindowPos(m.hwnd, std::ptr::null_mut(), -32000, -32000, 0, 0, SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE);
            }
        }
        CallNextHookEx(std::ptr::null_mut(), code, w, l)
    }
    let w = |s: &str| s.encode_utf16().chain(Some(0)).collect::<Vec<u16>>();
    unsafe { SetWindowsHookExW(WH_CBT, Some(hook), std::ptr::null_mut(), GetCurrentThreadId()) };
    unsafe { SetWindowsHookExW(WH_CALLWNDPROCRET, Some(after), std::ptr::null_mut(), GetCurrentThreadId()) };
    let code = unsafe { MessageBoxW(std::ptr::null_mut(), w("Assertion failed: shim check\r\nSecond line").as_ptr(), w("Message").as_ptr(), MB_RETRYCANCEL | MB_ICONWARNING) };
    std::process::exit(code);
}
#[cfg(not(windows))]
fn main() {}
