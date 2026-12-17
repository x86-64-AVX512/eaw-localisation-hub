//! Thread-affine desktop primitives used by the launcher and updater.
use std::{
    os::windows::ffi::OsStringExt,
    path::{Path, PathBuf},
};
use windows::{
    Win32::{
        Foundation::*,
        System::{Com::*, ProcessStatus::K32EnumProcesses, Threading::*},
        UI::{Shell::*, WindowsAndMessaging::*},
    },
    core::{HSTRING, PWSTR, Result, w},
};

struct Owned(HANDLE);
impl Drop for Owned {
    fn drop(&mut self) {
        // SAFETY: exclusively owned successful creation/open result.
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

pub struct MutexGuard(Owned);
impl MutexGuard {
    pub fn acquire(name: &str) -> Result<Option<Self>> {
        Self::acquire_timeout(name, 0)
    }
    pub fn acquire_timeout(name: &str, timeout_ms: u32) -> Result<Option<Self>> {
        // SAFETY: non-inherited handle, name lives through call. HANDLE is !Send so
        // ReleaseMutex will execute on this same thread.
        unsafe {
            let handle = Owned(CreateMutexW(None, false, &HSTRING::from(name))?);
            match WaitForSingleObject(handle.0, timeout_ms) {
                WAIT_OBJECT_0 | WAIT_ABANDONED => Ok(Some(Self(handle))),
                WAIT_TIMEOUT => Ok(None),
                _ => Err(windows::core::Error::from_thread()),
            }
        }
    }
}
impl Drop for MutexGuard {
    fn drop(&mut self) {
        // SAFETY: created only after acquiring ownership on this thread.
        unsafe {
            let _ = ReleaseMutex(self.0.0);
        }
    }
}

/// Named manual-reset Win32 event for cross-process coordination (e.g. update
/// cancellation and stop-gate signalling).
pub struct NamedEvent {
    handle: Owned,
    reset_on_drop: bool,
}

impl NamedEvent {
    pub fn create(name: &str, initially_signaled: bool, reset_on_drop: bool) -> Result<Self> {
        // SAFETY: non-inherited handle, name lives through call.
        let handle = unsafe {
            Owned(CreateEventW(
                None,
                true,
                initially_signaled,
                &HSTRING::from(name),
            )?)
        };
        if initially_signaled {
            // Ensure signaled state even if an existing handle kept the kernel object alive.
            // SAFETY: handle was just created/opened with full event rights.
            unsafe { SetEvent(handle.0)? };
        }
        Ok(Self {
            handle,
            reset_on_drop,
        })
    }

    pub fn is_signaled(&self) -> bool {
        // SAFETY: handle is valid for the lifetime of Self.
        unsafe { WaitForSingleObject(self.handle.0, 0) == WAIT_OBJECT_0 }
    }

    pub fn set(&self) -> Result<()> {
        // SAFETY: handle was created with full event rights and is still open.
        unsafe { SetEvent(self.handle.0) }
    }

    pub fn open_wait(name: &str) -> Result<Option<Self>> {
        // SAFETY: opens an existing named event with SYNCHRONIZE only; closed by Owned.
        match unsafe { OpenEventW(SYNCHRONIZATION_SYNCHRONIZE, false, &HSTRING::from(name)) } {
            Ok(h) => Ok(Some(Self {
                handle: Owned(h),
                reset_on_drop: false,
            })),
            Err(e) if e.code() == ERROR_FILE_NOT_FOUND.to_hresult() => Ok(None),
            Err(e) => Err(e),
        }
    }

    pub fn wait_ms(&self, ms: u32) -> Result<bool> {
        // SAFETY: handle is valid for the lifetime of Self.
        match unsafe { WaitForSingleObject(self.handle.0, ms) } {
            WAIT_OBJECT_0 => Ok(true),
            WAIT_TIMEOUT => Ok(false),
            _ => Err(windows::core::Error::from_thread()),
        }
    }

    pub fn signal_existing(name: &str) -> Result<bool> {
        // SAFETY: opens an existing named event with modify rights only; closed by Owned.
        let handle = match unsafe { OpenEventW(EVENT_MODIFY_STATE, false, &HSTRING::from(name)) } {
            Ok(h) => Owned(h),
            Err(e) if e.code() == ERROR_FILE_NOT_FOUND.to_hresult() => return Ok(false),
            Err(e) => return Err(e),
        };
        // SAFETY: handle is a valid event with EVENT_MODIFY_STATE.
        unsafe { SetEvent(handle.0)? };
        Ok(true)
    }

    pub fn is_open_and_signaled(name: &str) -> bool {
        // SAFETY: opens an existing named event with SYNCHRONIZE only; closed by Owned.
        let Ok(handle) =
            (unsafe { OpenEventW(SYNCHRONIZATION_SYNCHRONIZE, false, &HSTRING::from(name)) })
        else {
            return false;
        };
        let owned = Owned(handle);
        // SAFETY: owned holds a valid SYNCHRONIZE handle.
        unsafe { WaitForSingleObject(owned.0, 0) == WAIT_OBJECT_0 }
    }
}

impl Drop for NamedEvent {
    fn drop(&mut self) {
        if self.reset_on_drop {
            // SAFETY: handle was created with full event rights and is still open.
            unsafe {
                let _ = ResetEvent(self.handle.0);
            }
        }
    }
}

pub struct Process {
    handle: Owned,
    pid: u32,
}
impl Process {
    fn open_with(pid: u32, access: PROCESS_ACCESS_RIGHTS) -> Result<Self> {
        // SAFETY: request a non-inheritable process handle, closed by Owned.
        let handle = unsafe { OpenProcess(access, false, pid)? };
        Ok(Self {
            handle: Owned(handle),
            pid,
        })
    }
    pub fn open(pid: u32) -> Result<Self> {
        Self::open_with(
            pid,
            PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE | PROCESS_TERMINATE,
        )
    }
    pub fn open_query_sync(pid: u32) -> Result<Self> {
        Self::open_with(pid, PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE)
    }
    fn if_running_with(pid: u32, access: PROCESS_ACCESS_RIGHTS) -> Result<Option<Self>> {
        match Self::open_with(pid, access) {
            Ok(p) if p.wait(0)? => Ok(None),
            Ok(p) => Ok(Some(p)),
            Err(e) if e.code() == ERROR_INVALID_PARAMETER.to_hresult() && pid != 0 => Ok(None),
            Err(e) => Err(e),
        }
    }
    pub fn if_running(pid: u32) -> Result<Option<Self>> {
        Self::if_running_with(
            pid,
            PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE | PROCESS_TERMINATE,
        )
    }
    pub fn if_running_query_sync(pid: u32) -> Result<Option<Self>> {
        Self::if_running_with(pid, PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE)
    }

    pub fn image(&self) -> Result<PathBuf> {
        let mut buf = vec![0u16; 32768];
        let mut size = buf.len() as u32;
        // SAFETY: size specifies writable buffer capacity in UTF-16 units.
        unsafe {
            QueryFullProcessImageNameW(
                self.handle.0,
                PROCESS_NAME_WIN32,
                PWSTR(buf.as_mut_ptr()),
                &mut size,
            )?;
        }
        Ok(std::ffi::OsString::from_wide(&buf[..size as usize]).into())
    }
    pub fn started_ticks(&self) -> Result<u64> {
        let mut start = FILETIME::default();
        // SAFETY: four distinct initialized output slots and a live query handle.
        unsafe {
            GetProcessTimes(
                self.handle.0,
                &mut start,
                &mut FILETIME::default(),
                &mut FILETIME::default(),
                &mut FILETIME::default(),
            )?;
        }
        Ok(
            ((u64::from(start.dwHighDateTime) << 32) | u64::from(start.dwLowDateTime))
                + 504911232000000000,
        )
    }
    pub fn wait(&self, ms: u32) -> Result<bool> {
        // SAFETY: synchronize access is held for the lifetime of the call.
        match unsafe { WaitForSingleObject(self.handle.0, ms) } {
            WAIT_OBJECT_0 => Ok(true),
            WAIT_TIMEOUT => Ok(false),
            _ => Err(windows::core::Error::from_thread()),
        }
    }
    pub fn close_windows(&self) -> Result<()> {
        unsafe extern "system" fn close(hwnd: HWND, param: LPARAM) -> windows::core::BOOL {
            let mut pid = 0;
            // SAFETY: supplied by EnumWindows. Only a value message is posted.
            unsafe {
                GetWindowThreadProcessId(hwnd, Some(&mut pid));
                if pid == param.0 as u32 && IsWindowVisible(hwnd).as_bool() {
                    let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
                }
            }
            true.into()
        }
        // SAFETY: callback carries only a numeric pid.
        unsafe { EnumWindows(Some(close), LPARAM(self.pid as isize)) }
    }
    pub fn terminate(&self) -> Result<()> {
        if self.wait(0)? {
            return Ok(());
        }
        // SAFETY: use the held handle, never reopen a possibly recycled PID.
        unsafe { TerminateProcess(self.handle.0, 1) }
    }
}

pub fn is_access_denied(error: &windows::core::Error) -> bool {
    error.code() == ERROR_ACCESS_DENIED.to_hresult()
}

fn equal_ordinal_ignore_case(left: &std::ffi::OsStr, right: &std::ffi::OsStr) -> bool {
    use std::os::windows::ffi::OsStrExt;
    use windows::Win32::Globalization::{CSTR_EQUAL, CompareStringOrdinal};
    let a: Vec<u16> = left.encode_wide().collect();
    let b: Vec<u16> = right.encode_wide().collect();
    if a.is_empty() && b.is_empty() {
        return true;
    }
    if i32::try_from(a.len()).is_err() || i32::try_from(b.len()).is_err() {
        return false;
    }
    // SAFETY: Both slices are valid UTF-16 buffers whose lengths fit in i32.
    unsafe { CompareStringOrdinal(&a, &b, true) == CSTR_EQUAL }
}

/// Compare native path components using Windows ordinal Unicode case folding,
/// not raw strings containing mixed separators or ASCII-only folding.
pub fn same_image_path(image: &Path, expected: &Path) -> bool {
    let mut parts = expected.components();
    image.components().all(|part| {
        parts
            .next()
            .is_some_and(|other| equal_ordinal_ignore_case(part.as_os_str(), other.as_os_str()))
    }) && parts.next().is_none()
}

/// A shortcut or scheduled task starts a console-subsystem program in its own
/// console. Do not detach when launched from the user's existing terminal.
pub fn detach_private_console() {
    use windows::Win32::System::Console::{
        FreeConsole, GetConsoleProcessList, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
        SetStdHandle,
    };
    let mut pids = [0; 2];
    // SAFETY: the slice size is supplied by the binding. FreeConsole affects
    // only this process, and is used only when no other process shares it.
    // Clearing STD_* handles afterward prevents child Command::spawn() calls from
    // trying to DuplicateHandle a dead console pseudo-handle (ERROR_NOT_SUPPORTED / 50).
    unsafe {
        if GetConsoleProcessList(&mut pids) == 1
            && pids[0] == std::process::id()
            && FreeConsole().is_ok()
        {
            for std_id in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
                let _ = SetStdHandle(std_id, HANDLE::default());
            }
        }
    }
}

pub fn processes_at(path: &Path) -> Result<Vec<Process>> {
    let mut ids = vec![0u32; 1024];
    loop {
        let mut bytes = 0;
        let cap = size_of_val(ids.as_slice()) as u32;
        // SAFETY: cap is the buffer size in bytes and bytes is a separate output.
        unsafe {
            K32EnumProcesses(ids.as_mut_ptr(), cap, &mut bytes).ok()?;
        }
        if bytes < cap {
            ids.truncate(bytes as usize / 4);
            break;
        }
        ids.resize(ids.len() * 2, 0);
    }
    Ok(ids
        .into_iter()
        .filter_map(|id| Process::open(id).ok())
        .filter(|p| p.image().is_ok_and(|image| same_image_path(&image, path)))
        .collect())
}

/// None means that the user declined elevation.
pub fn run_setup(file: &Path, args: &str) -> Result<Option<u32>> {
    let file = HSTRING::from(file.as_os_str());
    let args = HSTRING::from(args);
    let mut info = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC,
        lpVerb: w!("runas"),
        lpFile: windows::core::PCWSTR(file.as_ptr()),
        lpParameters: windows::core::PCWSTR(args.as_ptr()),
        nShow: SW_SHOWNORMAL.0,
        ..Default::default()
    };
    // SAFETY: STA initialized and balanced on this thread. Strings live through
    // synchronous ShellExecuteExW, and only the returned process handle is owned.
    unsafe {
        CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()?;
        let result = ShellExecuteExW(&mut info);
        CoUninitialize();
        if let Err(e) = result {
            if e.code() == ERROR_CANCELLED.to_hresult() {
                return Ok(None);
            }
            return Err(e);
        }
        if info.hProcess.is_invalid() {
            return Err(E_FAIL.into());
        }
        let process = Owned(info.hProcess);
        if WaitForSingleObject(process.0, INFINITE) != WAIT_OBJECT_0 {
            return Err(windows::core::Error::from_thread());
        }
        let mut code = 0;
        GetExitCodeProcess(process.0, &mut code)?;
        Ok(Some(code))
    }
}

pub fn codex_help(message: &str) -> Result<()> {
    let text = HSTRING::from(message);
    // SAFETY: modal call with no owner, valid UTF-16 strings; only open a fixed help URL.
    unsafe {
        if MessageBoxW(
            None,
            &text,
            w!("EaW Localisation Hub"),
            MB_YESNO | MB_ICONINFORMATION,
        ) == IDYES
            && ShellExecuteW(
                None,
                w!("open"),
                w!("https://learn.chatgpt.com/docs/codex/cli#getting-started"),
                None,
                None,
                SW_SHOWNORMAL,
            )
            .0 as isize
                <= 32
        {
            return Err(E_FAIL.into());
        }
    }
    Ok(())
}

pub fn local_date() -> String {
    // SAFETY: returns the local clock by value.
    let date = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
    format!("{:04}-{:02}-{:02}", date.wYear, date.wMonth, date.wDay)
}

pub fn register_interactive_task(name: &str, xml: &str) -> Result<()> {
    task_definition(Some(name), xml)
}

pub fn validate_task_xml(xml: &str) -> Result<()> {
    task_definition(None, xml)
}

fn task_definition(name: Option<&str>, xml: &str) -> Result<()> {
    use windows::Win32::System::{TaskScheduler::*, Variant::VARIANT};
    use windows::core::BSTR;
    struct Apartment;
    impl Drop for Apartment {
        fn drop(&mut self) {
            // SAFETY: guard is created only after successful CoInitializeEx on this thread.
            unsafe { CoUninitialize() }
        }
    }
    // SAFETY: all interfaces and BSTRs are apartment-local and dropped before
    // uninitialization. Empty VARIANTs use the current interactive user.
    unsafe {
        CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()?;
        let _apt = Apartment;
        let scheduler: ITaskService = CoCreateInstance(&TaskScheduler, None, CLSCTX_INPROC_SERVER)?;
        let empty = VARIANT::default();
        scheduler.Connect(&empty, &empty, &empty, &empty)?;
        let Some(name) = name else {
            return scheduler.NewTask(0)?.SetXmlText(&BSTR::from(xml));
        };
        let folder = scheduler.GetFolder(&BSTR::from("\\"))?;
        folder.RegisterTask(
            &BSTR::from(name),
            &BSTR::from(xml),
            TASK_CREATE_OR_UPDATE.0,
            &empty,
            &empty,
            TASK_LOGON_INTERACTIVE_TOKEN,
            &empty,
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn image_paths_accept_mixed_separators_and_unicode_case_but_not_sibling_installs() {
        let image = Path::new(r"C:\Программы\Иван\Hub\review\EaWReview.exe");
        assert!(same_image_path(
            image,
            Path::new(r"c:\программы\ИВАН\Hub\Review/EaWReview.exe")
        ));
        assert!(!same_image_path(
            image,
            Path::new(r"C:\Программы\Иван\Hub2\review\EaWReview.exe")
        ));
        assert!(!same_image_path(image, image.parent().unwrap()));
        assert!(!same_image_path(image.parent().unwrap(), image));
    }

    #[test]
    fn mutex_excludes_another_thread_and_process_identity_is_stable() {
        let pid = std::process::id();
        let p = Process::if_running(pid).unwrap().unwrap();
        let ticks = p.started_ticks().unwrap();
        assert!(ticks > 621355968000000000);
        assert_eq!(ticks, Process::open(pid).unwrap().started_ticks().unwrap());
        assert_eq!(p.image().unwrap(), std::env::current_exe().unwrap());
        let name = format!(r"Local\EaWHubTest-{pid}");
        let guard = MutexGuard::acquire(&name).unwrap().unwrap();
        std::thread::scope(|s| {
            s.spawn(|| assert!(MutexGuard::acquire(&name).unwrap().is_none()))
                .join()
                .unwrap()
        });
        drop(guard);
        assert!(MutexGuard::acquire(&name).unwrap().is_some());
    }

    #[test]
    fn named_event_coordinates_cancellation_and_resets_on_drop() {
        let cancel_name = format!(r"Local\EaWHubTestCancel-{}", std::process::id());
        assert!(!NamedEvent::signal_existing(&cancel_name).unwrap());
        let cancel = NamedEvent::create(&cancel_name, false, false).unwrap();
        assert!(!cancel.is_signaled());
        assert!(NamedEvent::signal_existing(&cancel_name).unwrap());
        assert!(cancel.is_signaled());
        drop(cancel);

        let gate_name = format!(r"Local\EaWHubTestGate-{}", std::process::id());
        assert!(!NamedEvent::is_open_and_signaled(&gate_name));
        let gate = NamedEvent::create(&gate_name, true, true).unwrap();
        assert!(NamedEvent::is_open_and_signaled(&gate_name));
        drop(gate);
        assert!(!NamedEvent::is_open_and_signaled(&gate_name));

        let go_name = format!(r"Local\EaWHubTestGo-{}", std::process::id());
        assert!(NamedEvent::open_wait(&go_name).unwrap().is_none());
        let parent_go = NamedEvent::create(&go_name, false, false).unwrap();
        let worker_go = NamedEvent::open_wait(&go_name).unwrap().unwrap();
        assert!(!worker_go.wait_ms(1).unwrap());
        parent_go.set().unwrap();
        drop(parent_go);
        assert!(worker_go.wait_ms(10).unwrap());
    }
}
