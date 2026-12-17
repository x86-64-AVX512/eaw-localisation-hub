#![cfg(windows)]

pub mod credentials;
pub mod desktop;
pub mod file_identity;
pub mod instance_lock;
mod local_data;
mod tcp;
pub mod tray;

pub use local_data::{UiLanguage, documents_dir, local_data_dir, startup_dir};
pub use tcp::owns_loopback_listener;

pub fn pick_localisation(
    directory: &std::path::Path,
) -> std::io::Result<Option<std::path::PathBuf>> {
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use windows::Win32::UI::Controls::Dialogs::{
        CommDlgExtendedError, GetOpenFileNameW, OFN_EXPLORER, OFN_FILEMUSTEXIST, OFN_NOCHANGEDIR,
        OPENFILENAMEW,
    };
    use windows::core::{PCWSTR, PWSTR, w};

    let initial: Vec<_> = directory.as_os_str().encode_wide().chain([0]).collect();
    let mut buffer = vec![0u16; 32768];
    let mut dialog = OPENFILENAMEW {
        lStructSize: size_of::<OPENFILENAMEW>() as u32,
        lpstrFile: PWSTR(buffer.as_mut_ptr()),
        nMaxFile: buffer.len() as u32,
        lpstrInitialDir: PCWSTR(initial.as_ptr()),
        lpstrTitle: w!("EaW Hub Review"),
        lpstrFilter: w!("Localisation (*.yml, *.yaml)\0*.yml;*.yaml\0"),
        Flags: OFN_EXPLORER | OFN_FILEMUSTEXIST | OFN_NOCHANGEDIR,
        ..Default::default()
    };
    // SAFETY: All UTF-16 inputs outlive the modal call. The output buffer is
    // exclusively borrowed and nMaxFile specifies its capacity in UTF-16 units.
    if !unsafe { GetOpenFileNameW(&mut dialog) }.as_bool() {
        // SAFETY: Read the common dialog error on the calling thread immediately after failure.
        let code = unsafe { CommDlgExtendedError() }.0;
        if code == 0 {
            return Ok(None);
        }
        return Err(std::io::Error::other(format!("File dialog error {code}")));
    }
    let len = buffer.iter().position(|&c| c == 0).unwrap_or(buffer.len());
    Ok(Some(std::ffi::OsString::from_wide(&buffer[..len]).into()))
}

pub fn pick_folder(
    initial: Option<&std::path::Path>,
    title: &str,
) -> std::io::Result<Option<std::path::PathBuf>> {
    pick_shell_item(initial, title, true)
}

pub fn pick_file(
    initial: Option<&std::path::Path>,
    title: &str,
) -> std::io::Result<Option<std::path::PathBuf>> {
    pick_shell_item(initial, title, false)
}

fn pick_shell_item(
    initial: Option<&std::path::Path>,
    title: &str,
    folders_only: bool,
) -> std::io::Result<Option<std::path::PathBuf>> {
    let initial = initial.map(std::path::Path::to_path_buf);
    let title = title.to_owned();
    // Run the STA COM dialog on a dedicated thread so a reused worker thread that previously
    // initialized MTA never fails with RPC_E_CHANGED_MODE.
    std::thread::spawn(move || pick_shell_item_sta(initial.as_deref(), &title, folders_only))
        .join()
        .map_err(|_| std::io::Error::other("File dialog thread panicked"))?
}

fn pick_shell_item_sta(
    initial: Option<&std::path::Path>,
    title: &str,
    folders_only: bool,
) -> std::io::Result<Option<std::path::PathBuf>> {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;
    use windows::Win32::Foundation::ERROR_CANCELLED;
    use windows::Win32::System::Com::{
        CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
        CoTaskMemFree, CoUninitialize,
    };
    use windows::Win32::UI::Shell::{
        FOS_FILEMUSTEXIST, FOS_FORCEFILESYSTEM, FOS_NOCHANGEDIR, FOS_PICKFOLDERS, FileOpenDialog,
        IFileOpenDialog, IShellItem, SHCreateItemFromParsingName, SIGDN_FILESYSPATH,
    };
    use windows::core::{HSTRING, PWSTR};

    struct Apartment;
    impl Drop for Apartment {
        fn drop(&mut self) {
            // SAFETY: created only after a successful CoInitializeEx on this dedicated thread.
            unsafe { CoUninitialize() };
        }
    }

    struct CoMemGuard(PWSTR);
    impl Drop for CoMemGuard {
        fn drop(&mut self) {
            if !self.0.0.is_null() {
                // SAFETY: pointer was allocated by Shell COM (GetDisplayName) and owned by caller.
                unsafe { CoTaskMemFree(Some(self.0.0.cast())) };
            }
        }
    }

    let io_err = |err: windows::core::Error| std::io::Error::other(err.to_string());
    // SAFETY: STA apartment is initialized and balanced on this dedicated thread. All COM objects
    // and shell strings are released before CoUninitialize runs in Drop.
    unsafe {
        CoInitializeEx(None, COINIT_APARTMENTTHREADED)
            .ok()
            .map_err(io_err)?;
        let _apt = Apartment;
        let dialog: IFileOpenDialog =
            CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER).map_err(io_err)?;
        let opts = dialog.GetOptions().map_err(io_err)?;
        let extra = if folders_only {
            FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM | FOS_NOCHANGEDIR
        } else {
            FOS_FILEMUSTEXIST | FOS_FORCEFILESYSTEM | FOS_NOCHANGEDIR
        };
        dialog.SetOptions(opts | extra).map_err(io_err)?;
        dialog.SetTitle(&HSTRING::from(title)).map_err(io_err)?;
        let start_dir = initial.and_then(|p| if p.is_dir() { Some(p) } else { p.parent() });
        if let Some(dir) = start_dir
            && dir.is_dir()
            && let Ok(folder) = SHCreateItemFromParsingName::<_, _, IShellItem>(
                &HSTRING::from(dir.as_os_str()),
                None,
            )
        {
            let _ = dialog.SetFolder(&folder);
        }
        match dialog.Show(None) {
            Ok(()) => {}
            Err(err) if err.code() == ERROR_CANCELLED.to_hresult() => return Ok(None),
            Err(err) => return Err(io_err(err)),
        }
        let item = dialog.GetResult().map_err(io_err)?;
        let ptr = CoMemGuard(item.GetDisplayName(SIGDN_FILESYSPATH).map_err(io_err)?);
        if ptr.0.0.is_null() {
            return Err(std::io::Error::other(
                "Shell dialog returned an empty path pointer",
            ));
        }
        let path = OsString::from_wide(ptr.0.as_wide());
        Ok(Some(path.into()))
    }
}
