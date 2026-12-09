use std::mem::size_of_val;
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{
    CloseHandle, E_FAIL, ERROR_ALREADY_EXISTS, GetLastError, HANDLE, HWND, LPARAM, WAIT_ABANDONED,
    WAIT_OBJECT_0, WPARAM,
};
use windows::Win32::Globalization::{CSTR_EQUAL, CompareStringOrdinal};
use windows::Win32::System::DataExchange::COPYDATASTRUCT;
use windows::Win32::System::Threading::{
    CreateMutexW, OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
    QueryFullProcessImageNameW, ReleaseMutex, WaitForSingleObject,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AllowSetForegroundWindow, EnumWindows, GetPropW, GetWindowThreadProcessId, RemovePropW,
    SMTO_ABORTIFHUNG, SMTO_BLOCK, SendMessageTimeoutW, SetPropW, WM_COPYDATA,
};
use windows::core::{BOOL, Error, HSTRING, PCWSTR, PWSTR, Result};

use crate::launch::MAX_COPYDATA_BYTES;

const NAVIGATE_COPYDATA: usize = 0x45415746;

struct Handle(HANDLE);

impl Drop for Handle {
    fn drop(&mut self) {
        // SAFETY: Each successful Win32 handle acquisition is wrapped once and the guard owns it.
        let _ = unsafe { CloseHandle(self.0) };
    }
}

pub(crate) struct Owner(Handle);

impl Drop for Owner {
    fn drop(&mut self) {
        // SAFETY: The guard is created only after this UI thread obtains mutex ownership and is
        // dropped on that same thread before the owning handle is closed.
        let _ = unsafe { ReleaseMutex(self.0.0) };
    }
}

pub(crate) enum Election {
    Owner(Owner),
    Forwarded,
}

pub(crate) fn property(key: &str) -> HSTRING {
    HSTRING::from(format!("EaWLocalisationHubReviewWindow-{key}"))
}

pub(crate) fn elect(key: &str, executable: &Path, payload: &[u16]) -> Result<Election> {
    let name = HSTRING::from(format!("Local\\EaWLocalisationHubEnglishOriginal-{key}"));
    // SAFETY: The name is NUL-terminated. Last error is read immediately to distinguish a newly
    // owned mutex from an existing mutex, for which CreateMutexW ignores the owner flag.
    let (handle, existed) = unsafe {
        let handle = CreateMutexW(None, true, PCWSTR(name.as_ptr()))?;
        (Handle(handle), GetLastError() == ERROR_ALREADY_EXISTS)
    };
    if !existed {
        return Ok(Election::Owner(Owner(handle)));
    }

    let mut search = Search {
        property: property(key),
        executable: executable.as_os_str().encode_wide().collect(),
        payload,
        forwarded: false,
    };
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        // SAFETY: Enumeration is synchronous on this thread. The context remains live, exclusive,
        // and at a stable address until every callback returns.
        let _ = unsafe {
            EnumWindows(
                Some(find_window),
                LPARAM((&mut search as *mut Search<'_>) as isize),
            )
        };
        if search.forwarded {
            return Ok(Election::Forwarded);
        }
        if Instant::now() >= deadline {
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    // SAFETY: The mutex handle remains live and this process owns no lock on it yet.
    let waited = unsafe { WaitForSingleObject(handle.0, 1000) };
    if matches!(waited, WAIT_OBJECT_0 | WAIT_ABANDONED) {
        Ok(Election::Owner(Owner(handle)))
    } else {
        Err(Error::from_hresult(E_FAIL))
    }
}

struct Search<'a> {
    property: HSTRING,
    executable: Vec<u16>,
    payload: &'a [u16],
    forwarded: bool,
}

unsafe extern "system" fn find_window(window: HWND, context: LPARAM) -> BOOL {
    // SAFETY: `elect` passes a live exclusive Search to this synchronous EnumWindows callback.
    let search = unsafe { &mut *(context.0 as *mut Search<'_>) };
    // SAFETY: Windows supplies the HWND and the property string remains NUL-terminated and live.
    if unsafe { GetPropW(window, PCWSTR(search.property.as_ptr())) }.is_invalid() {
        return true.into();
    }
    if let Some(pid) = window_owner(window, &search.executable) {
        search.forwarded = send(window, pid, search.payload);
    }
    (!search.forwarded).into()
}

fn window_owner(window: HWND, executable: &[u16]) -> Option<u32> {
    let mut pid = 0;
    let mut image = vec![0_u16; 32_768];
    let mut length = image.len() as u32;
    // SAFETY: All outputs reference writable live memory. The process handle is acquired with query
    // rights and closed after comparing the returned UTF-16 image path by ordinal case folding.
    unsafe {
        if GetWindowThreadProcessId(window, Some(&mut pid)) == 0 {
            return None;
        }
        let process = Handle(OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?);
        QueryFullProcessImageNameW(
            process.0,
            PROCESS_NAME_WIN32,
            PWSTR(image.as_mut_ptr()),
            &mut length,
        )
        .ok()?;
        (CompareStringOrdinal(&image[..length as usize], executable, true) == CSTR_EQUAL)
            .then_some(pid)
    }
}

fn send(window: HWND, pid: u32, payload: &[u16]) -> bool {
    let data = COPYDATASTRUCT {
        dwData: NAVIGATE_COPYDATA,
        cbData: size_of_val(payload) as u32,
        lpData: payload.as_ptr().cast_mut().cast(),
    };
    let mut handled = 0;
    // SAFETY: WM_COPYDATA marshals this structure and its payload synchronously across processes;
    // both buffers stay live for the call. The receiver may restore and foreground its own HWND.
    unsafe {
        let _ = AllowSetForegroundWindow(pid);
        SendMessageTimeoutW(
            window,
            WM_COPYDATA,
            WPARAM(0),
            LPARAM((&data as *const COPYDATASTRUCT) as isize),
            SMTO_ABORTIFHUNG | SMTO_BLOCK,
            2000,
            Some(&mut handled),
        )
        .0 != 0
            && handled != 0
    }
}

pub(crate) fn publish(window: HWND, property: &HSTRING) -> Result<()> {
    // SAFETY: We own this window and its property. The HWND serves only as a nonzero marker.
    unsafe { SetPropW(window, PCWSTR(property.as_ptr()), Some(HANDLE(window.0))) }
}

pub(crate) fn unpublish(window: HWND, property: &HSTRING) {
    // SAFETY: This property was published on the same live HWND; its value owns no resource.
    let _ = unsafe { RemovePropW(window, PCWSTR(property.as_ptr())) };
}

/// Called only for WM_COPYDATA on the receiving window, before the window procedure returns.
pub(crate) unsafe fn copy_payload(parameter: LPARAM) -> Option<String> {
    // SAFETY: WM_COPYDATA provides a readable COPYDATASTRUCT for the lifetime of the callback.
    let data = unsafe { (parameter.0 as *const COPYDATASTRUCT).as_ref()? };
    let size = data.cbData as usize;
    if data.dwData != NAVIGATE_COPYDATA
        || data.lpData.is_null()
        || !(2..=MAX_COPYDATA_BYTES).contains(&size)
        || !size.is_multiple_of(2)
    {
        return None;
    }
    // SAFETY: WM_COPYDATA makes `cbData` bytes readable. A byte slice also supports an unaligned
    // sender buffer. Copy the units since the data belongs to the message, not the window.
    let bytes = unsafe { std::slice::from_raw_parts(data.lpData.cast::<u8>(), size) };
    let text: Vec<_> = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .copied()
        .map(u16::from_le_bytes)
        .collect();
    String::from_utf16(text.strip_suffix(&[0])?).ok()
}
