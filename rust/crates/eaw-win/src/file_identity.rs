//! Handle-verified file identity and canonical path queries on Windows.
//!
//! Used by `eaw-agent` to close TOCTOU junction/symlink races when reading,
//! inspecting, or atomically replacing tracked repository files.

use std::ffi::OsString;
use std::fs::File;
use std::io;
use std::os::windows::ffi::OsStringExt;
use std::os::windows::io::AsRawHandle;
use std::path::PathBuf;

use windows::Win32::Foundation::HANDLE;
use windows::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_DIRECTORY, FILE_NAME_NORMALIZED,
    GetFileInformationByHandle, GetFinalPathNameByHandleW,
};

/// Kernel-level identity and metadata snapshot for an open file handle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileIdentity {
    pub volume_serial: u32,
    pub file_index: u64,
    pub size: u64,
    pub last_write_time: u64,
    pub creation_time: u64,
    pub is_directory: bool,
}

impl FileIdentity {
    pub fn same_file(&self, other: &Self) -> bool {
        self.volume_serial == other.volume_serial && self.file_index == other.file_index
    }

    pub fn unchanged_from(&self, other: &Self) -> bool {
        self.same_file(other)
            && self.size == other.size
            && self.last_write_time == other.last_write_time
            && self.creation_time == other.creation_time
    }
}

fn win32_io_error(err: windows::core::Error) -> io::Error {
    const FACILITY_WIN32_MASK: u32 = 0xFFFF_0000;
    const FACILITY_WIN32_PREFIX: u32 = 0x8007_0000;
    let hr = err.code().0 as u32;
    if (hr & FACILITY_WIN32_MASK) == FACILITY_WIN32_PREFIX {
        io::Error::from_raw_os_error((hr & 0xFFFF) as i32)
    } else {
        io::Error::other(err)
    }
}

/// Reads `BY_HANDLE_FILE_INFORMATION` from an already-open `File`.
pub fn file_identity(file: &File) -> io::Result<FileIdentity> {
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    let raw = HANDLE(file.as_raw_handle());
    // SAFETY: `file` holds a live OS handle and `info` is a valid stack struct.
    unsafe { GetFileInformationByHandle(raw, &mut info) }.map_err(win32_io_error)?;
    let file_index = ((info.nFileIndexHigh as u64) << 32) | (info.nFileIndexLow as u64);
    let size = ((info.nFileSizeHigh as u64) << 32) | (info.nFileSizeLow as u64);
    let last_write_time = ((info.ftLastWriteTime.dwHighDateTime as u64) << 32)
        | (info.ftLastWriteTime.dwLowDateTime as u64);
    let creation_time = ((info.ftCreationTime.dwHighDateTime as u64) << 32)
        | (info.ftCreationTime.dwLowDateTime as u64);
    Ok(FileIdentity {
        volume_serial: info.dwVolumeSerialNumber,
        file_index,
        size,
        last_write_time,
        creation_time,
        is_directory: (info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY.0) != 0,
    })
}

/// Resolves the kernel-canonical path of an already-open `File` handle via
/// `GetFinalPathNameByHandleW` (closing path-vs-handle TOCTOU races).
pub fn final_path_by_handle(file: &File) -> io::Result<PathBuf> {
    const MAX_WIDE_LEN: usize = 65_536;
    let raw = HANDLE(file.as_raw_handle());
    let mut buf = vec![0u16; 512];
    loop {
        // SAFETY: `raw` is a live handle and `buf` is a writable UTF-16 buffer.
        let len = unsafe { GetFinalPathNameByHandleW(raw, &mut buf, FILE_NAME_NORMALIZED) };
        if len == 0 {
            return Err(io::Error::last_os_error());
        }
        let len = len as usize;
        if len < buf.len() {
            buf.truncate(len);
            return Ok(PathBuf::from(OsString::from_wide(&buf)));
        }
        if len >= MAX_WIDE_LEN {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Canonical handle path exceeds maximum supported length",
            ));
        }
        // Returned length includes NUL terminator when buffer is too small.
        buf.resize(len + 1, 0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn reports_stable_identity_and_canonical_handle_path() {
        let path = std::env::temp_dir().join(format!("eaw-win-file-id-{}.tmp", std::process::id()));
        {
            let mut f = File::create(&path).unwrap();
            f.write_all(b"hello").unwrap();
        }
        let opened = File::open(&path).unwrap();
        let id1 = file_identity(&opened).unwrap();
        let id2 = file_identity(&File::open(&path).unwrap()).unwrap();
        assert!(!id1.is_directory);
        assert_eq!(id1.size, 5);
        assert!(id1.unchanged_from(&id2));

        let final_path = final_path_by_handle(&opened).unwrap();
        let canon = std::fs::canonicalize(&path).unwrap();
        assert_eq!(
            final_path.to_string_lossy().to_lowercase(),
            canon.to_string_lossy().to_lowercase()
        );
        drop(opened);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn converts_facility_win32_hresult_to_standard_io_error_kind() {
        let access_denied =
            windows::core::Error::from_hresult(windows::core::HRESULT(0x8007_0005u32 as i32));
        let io_err = win32_io_error(access_denied);
        assert_eq!(io_err.raw_os_error(), Some(5));
        assert_eq!(io_err.kind(), io::ErrorKind::PermissionDenied);
    }
}
