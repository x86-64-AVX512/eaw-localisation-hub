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
