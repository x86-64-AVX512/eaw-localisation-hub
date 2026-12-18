//! Thread-owned notification area icon. No Rust references cross WndProc.
use std::sync::OnceLock;
use windows::{
    Win32::{
        Foundation::*,
        System::{LibraryLoader::GetModuleHandleW, Registry::*},
        UI::{Shell::*, WindowsAndMessaging::*},
    },
    core::{HSTRING, Result, w},
};

const CLASS: windows::core::PCWSTR = w!("EaWHubNativeTray");
const CALLBACK: u32 = WM_APP + 1;
const ACTIVATE: u32 = WM_APP + 2;
const RESTORE: u32 = WM_APP + 3;
const QUIT: u32 = WM_APP + 4;
static TASKBAR: OnceLock<u32> = OnceLock::new();

unsafe extern "system" fn procedure(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let forward = if TASKBAR.get() == Some(&msg) {
        RESTORE
    } else if msg == WM_CLOSE {
        QUIT
    } else {
        // SAFETY: pass the original arguments through to the system window procedure.
        return unsafe { DefWindowProcW(hwnd, msg, wp, lp) };
    };
    // SAFETY: queue a value message; handle belongs to the calling thread.
    unsafe {
        let _ = PostMessageW(Some(hwnd), forward, WPARAM(0), LPARAM(0));
    }
    LRESULT(0)
}

pub fn activate_existing() -> Result<()> {
    // SAFETY: fixed class name and a value-only message.
    unsafe {
        let hwnd = FindWindowW(CLASS, None)?;
        PostMessageW(Some(hwnd), ACTIVATE, WPARAM(0), LPARAM(0))
    }
}

fn copy_text(buf: &mut [u16], s: &str) {
    buf.fill(0);
    let mut n = 0;
    for c in s.chars() {
        let end = n + c.len_utf16();
        if end >= buf.len() {
            break;
        }
        c.encode_utf16(&mut buf[n..end]);
        n = end;
    }
}

struct Icon(NOTIFYICONDATAW);
impl Drop for Icon {
    fn drop(&mut self) {
        // SAFETY: this wrapper owns the window and icon registration, not the shared HICON.
        unsafe {
            let _ = Shell_NotifyIconW(NIM_DELETE, &self.0);
            let _ = DestroyWindow(self.0.hWnd);
        }
    }
}
impl Icon {
    fn add(&self) -> bool {
        // SAFETY: fully initialized structure with valid shared icon and live HWND.
        unsafe { Shell_NotifyIconW(NIM_ADD, &self.0).as_bool() }
    }
    fn notify(&self, text: &str) {
        let mut data = self.0;
        data.uFlags = NIF_INFO;
        data.dwInfoFlags = NIIF_INFO;
        copy_text(&mut data.szInfoTitle, "EaW Hub");
        copy_text(&mut data.szInfo, text);
        // SAFETY: Shell reads the bounded buffers synchronously.
        unsafe {
            let _ = Shell_NotifyIconW(NIM_MODIFY, &data);
        }
    }
    fn menu(&self, labels: &[String]) -> Result<Option<usize>> {
        struct Popup(HMENU);
        impl Drop for Popup {
            fn drop(&mut self) {
                // SAFETY: menu is owned, never attached to a window.
                unsafe {
                    let _ = DestroyMenu(self.0);
                }
            }
        }
        // SAFETY: all handles remain valid on this GUI thread and AppendMenuW copies labels.
        unsafe {
            let popup = Popup(CreatePopupMenu()?);
            for (i, s) in labels.iter().enumerate() {
                AppendMenuW(popup.0, MF_STRING, i + 1, &HSTRING::from(s))?;
            }
            let mut pos = POINT::default();
            GetCursorPos(&mut pos)?;
            let hwnd = self.0.hWnd;
            let _ = SetForegroundWindow(hwnd);
            let id = TrackPopupMenu(
                popup.0,
                TPM_RETURNCMD | TPM_RIGHTBUTTON,
                pos.x,
                pos.y,
                None,
                hwnd,
                None,
            )
            .0;
            let _ = PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0));
            Ok((id as usize).checked_sub(1).filter(|i| *i < labels.len()))
        }
    }
}

pub enum Event {
    Select(usize),
    Poll,
    Exit,
}
pub enum Reply {
    Continue,
    Notify(String),
    Exit,
}
pub fn run(labels: &[String], handler: impl FnMut(Event) -> Reply) -> Result<()> {
    run_with_ready(labels, || true, handler)
}

/// Starts the native tray message loop and invokes `on_window_created` right after the
/// top-level tray HWND is created (so `FindWindowW` / `close_for_update()` can see it).
/// Returning `false` from `on_window_created` aborts startup cleanly before showing the icon.
pub fn run_with_ready(
    labels: &[String],
    on_window_created: impl FnOnce() -> bool,
    mut handler: impl FnMut(Event) -> Reply,
) -> Result<()> {
    // SAFETY: create an invisible top-level window to receive Explorer broadcasts.
    // Class and callback are static. No user-data pointers are stored.
    let icon = unsafe {
        let msg = RegisterWindowMessageW(w!("TaskbarCreated"));
        if msg == 0 {
            return Err(windows::core::Error::from_thread());
        }
        let _ = TASKBAR.set(msg);
        let instance: HINSTANCE = GetModuleHandleW(None)?.into();
        let class = WNDCLASSW {
            lpfnWndProc: Some(procedure),
            hInstance: instance,
            lpszClassName: CLASS,
            ..Default::default()
        };
        if RegisterClassW(&class) == 0 && GetLastError() != ERROR_CLASS_ALREADY_EXISTS {
            return Err(windows::core::Error::from_thread());
        }
        let image = LoadIconW(None, IDI_APPLICATION)?;
        let hwnd = CreateWindowExW(
            WS_EX_TOOLWINDOW,
            CLASS,
            w!("EaW Hub"),
            WS_POPUP,
            0,
            0,
            0,
            0,
            None,
            None,
            Some(instance),
            None,
        )?;
        let mut icon = Icon(NOTIFYICONDATAW {
            cbSize: size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: hwnd,
            uID: 1,
            uFlags: NIF_ICON | NIF_TIP | NIF_MESSAGE,
            uCallbackMessage: CALLBACK,
            hIcon: image,
            ..Default::default()
        });
        copy_text(&mut icon.0.szTip, "EaW Localisation Hub");
        if SetTimer(Some(hwnd), 1, 250, None) == 0 {
            return Err(windows::core::Error::from_thread());
        }
        icon
    };
    if !on_window_created() {
        return Ok(());
    }
    let mut registered = icon.add();
    loop {
        let mut m = MSG::default();
        // SAFETY: GetMessage initializes m on success on the current thread.
        match unsafe { GetMessageW(&mut m, None, 0, 0) }.0 {
            -1 => return Err(windows::core::Error::from_thread()),
            0 => return Ok(()),
            _ => {}
        }
        let event = match m.message {
            WM_TIMER if m.hwnd == icon.0.hWnd => {
                if !registered {
                    registered = icon.add()
                }
                Event::Poll
            }
            RESTORE => {
                registered = icon.add();
                continue;
            }
            ACTIVATE => Event::Select(0),
            QUIT => Event::Exit,
            CALLBACK => match m.lParam.0 as u32 {
                WM_LBUTTONDBLCLK => Event::Select(0),
                WM_RBUTTONUP => {
                    let Some(id) = icon.menu(labels)? else {
                        continue;
                    };
                    Event::Select(id)
                }
                _ => continue,
            },
            _ => {
                // SAFETY: valid message received from this thread's message queue.
                unsafe {
                    let _ = TranslateMessage(&m);
                    DispatchMessageW(&m);
                }
                continue;
            }
        };
        match handler(event) {
            Reply::Continue => {}
            Reply::Notify(text) => icon.notify(&text),
            Reply::Exit => return Ok(()),
        }
    }
}

pub fn is_autostart_enabled() -> bool {
    let key = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Run");
    let name = w!("EaWLocalisationHubAgent");
    let mut size = 0u32;
    // SAFETY: probing value existence with NULL output buffer and initialized size.
    let reg_present = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            key,
            name,
            RRF_RT_REG_SZ,
            None,
            None,
            Some(&mut size),
        )
    } == ERROR_SUCCESS
        && size > 2;
    if reg_present {
        return true;
    }
    crate::startup_dir()
        .is_ok_and(|startup| startup.join("EaW Localisation Hub Agent.lnk").is_file())
}

pub fn set_autostart(enabled: bool) -> Result<()> {
    let key = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Run");
    let name = w!("EaWLocalisationHubAgent");
    if enabled {
        let exe = std::env::current_exe().map_err(|_| windows::core::Error::from_thread())?;
        let data: Vec<_> = format!("\"{}\" tray --start", exe.display())
            .encode_utf16()
            .chain([0])
            .collect();
        // SAFETY: REG_SZ size includes the terminating UTF-16 zero; HKCU is predefined.
        unsafe {
            RegSetKeyValueW(
                HKEY_CURRENT_USER,
                key,
                name,
                REG_SZ.0,
                Some(data.as_ptr().cast()),
                size_of_val(data.as_slice()) as u32,
            )
            .ok()?
        }
    } else {
        // SAFETY: only the named startup value is removed.
        let result = unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, key, name) };
        if result != ERROR_FILE_NOT_FOUND {
            result.ok()?
        }
    }
    // Remove any legacy PowerShell Startup folder shortcut so both mechanisms never coexist.
    if let Ok(startup) = crate::startup_dir() {
        let legacy = startup.join("EaW Localisation Hub Agent.lnk");
        if let Err(err) = std::fs::remove_file(legacy)
            && err.kind() != std::io::ErrorKind::NotFound
        {
            let _ = err;
        }
    }
    Ok(())
}
/// Ask the tray in this installation to release its image before Setup.
pub fn close_for_update(exe: &std::path::Path) -> Result<()> {
    // SAFETY: class name is static, pid is an initialized output. Only numeric
    // messages cross process boundaries; the process handle pins the PID.
    unsafe {
        let Ok(hwnd) = FindWindowW(CLASS, None) else {
            return Ok(());
        };
        let mut pid = 0;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid == 0 {
            return Ok(());
        }
        let Some(p) = crate::desktop::Process::if_running_query_sync(pid)? else {
            return Ok(());
        };
        if crate::desktop::same_image_path(&p.image()?, exe) {
            if let Err(err) = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0)) {
                if p.wait(0)? {
                    return Ok(());
                }
                return Err(err);
            }
            if !p.wait(15000)? {
                return Err(ERROR_TIMEOUT.to_hresult().into());
            }
        }
    }
    Ok(())
}

pub fn activate_panel(pid: u32) -> Result<()> {
    unsafe extern "system" fn activate(hwnd: HWND, param: LPARAM) -> windows::core::BOOL {
        let mut owner = 0;
        // SAFETY: only act on visible top-level windows owned by the requested PID.
        // No Rust state or references escape the callback.
        unsafe {
            GetWindowThreadProcessId(hwnd, Some(&mut owner));
            if owner == param.0 as u32 && IsWindowVisible(hwnd).as_bool() {
                if IsIconic(hwnd).as_bool() {
                    let _ = ShowWindowAsync(hwnd, SW_RESTORE);
                }
                if !SetForegroundWindow(hwnd).as_bool() {
                    let _ = FlashWindowEx(&FLASHWINFO {
                        cbSize: size_of::<FLASHWINFO>() as u32,
                        hwnd,
                        dwFlags: FLASHW_ALL,
                        uCount: 3,
                        dwTimeout: 0,
                    });
                }
            }
        }
        true.into()
    }
    // SAFETY: synchronous enumeration with numeric callback argument.
    unsafe { EnumWindows(Some(activate), LPARAM(pid as isize)) }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn shell_text_does_not_split_surrogate_pairs() {
        let mut buf = [1; 4];
        copy_text(&mut buf, "Я😀x");
        assert_eq!(&buf[..3], &"Я😀".encode_utf16().collect::<Vec<_>>());
        assert_eq!(buf[3], 0);
        copy_text(&mut buf, "ab😀");
        assert_eq!(buf, [97, 98, 0, 0]);
    }
}

pub use crate::desktop::detach_private_console;

#[cfg(test)]
mod shell_tests {
    use super::*;
    #[test]
    #[ignore = "requires an interactive desktop; briefly registers a test tray icon"]
    fn activate_and_exit() {
        let mut requested = false;
        let mut activated = false;
        run(&["Settings".into()], |event| match event {
            Event::Poll if !requested => {
                requested = true;
                activate_existing().unwrap();
                Reply::Continue
            }
            Event::Select(0) => {
                activated = true;
                Reply::Exit
            }
            _ => Reply::Exit,
        })
        .unwrap();
        assert!(activated)
    }
}
