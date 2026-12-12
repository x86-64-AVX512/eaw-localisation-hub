use std::ffi::OsString;
use std::fs::File;
use std::io::Read;
use std::os::windows::ffi::OsStringExt;
use std::path::{Path, PathBuf};

use serde_json::Value;
use windows::Win32::Globalization::GetUserDefaultUILanguage;
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::UI::Shell::{FOLDERID_LocalAppData, SHGetKnownFolderPath};
use windows::core::Result;

/// Uses the Windows known folder, matching the PowerShell launchers. Environment overrides do not
/// redirect the Review endpoint proof or WebView profile.
pub fn local_data_dir() -> Result<PathBuf> {
    Ok(known_folder(&FOLDERID_LocalAppData)?.join("EaWLocalisationHub"))
}

pub fn documents_dir() -> Result<PathBuf> {
    known_folder(&windows::Win32::UI::Shell::FOLDERID_Documents)
}

pub fn startup_dir() -> Result<PathBuf> {
    known_folder(&windows::Win32::UI::Shell::FOLDERID_Startup)
}

fn known_folder(id: &windows::core::GUID) -> Result<PathBuf> {
    // SAFETY: The known folder ID is valid, and the returned NUL-terminated path is owned by
    // the caller and freed with CoTaskMemFree after copying its UTF-16 units.
    unsafe {
        let folder = SHGetKnownFolderPath(id, Default::default(), None)?;
        let path = OsString::from_wide(folder.as_wide());
        CoTaskMemFree(Some(folder.0.cast()));
        Ok(PathBuf::from(path))
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum UiLanguage {
    English,
    Russian,
}

impl UiLanguage {
    pub fn load(state_dir: Option<&Path>) -> Self {
        let saved = state_dir.and_then(|dir| {
            let file = File::open(dir.join("ui-language.json")).ok()?;
            let mut bytes = Vec::new();
            file.take(4096).read_to_end(&mut bytes).ok()?;
            (bytes.len() < 4096).then_some(bytes)
        });
        // SAFETY: This getter has no parameters or resource ownership requirements.
        let language = unsafe { GetUserDefaultUILanguage() };
        Self::from_settings(saved.as_deref().unwrap_or_default(), language)
    }

    fn from_settings(input: &[u8], windows_language: u16) -> Self {
        let input = input.strip_prefix(b"\xef\xbb\xbf").unwrap_or(input);
        let settings = serde_json::from_slice::<Value>(input).ok();
        match settings.as_ref().and_then(|v| v["preference"].as_str()) {
            Some("ru") => Self::Russian,
            Some("en") => Self::English,
            _ if windows_language & 0x03ff == 0x19 => Self::Russian,
            _ => Self::English,
        }
    }

    pub fn choose<'a>(self, english: &'a str, russian: &'a str) -> &'a str {
        match self {
            Self::English => english,
            Self::Russian => russian,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_language_overrides_windows_and_auto_follows_it() {
        assert_eq!(
            UiLanguage::from_settings(br#"{"preference":"en"}"#, 0x0419),
            UiLanguage::English
        );
        assert_eq!(
            UiLanguage::from_settings(b"\xef\xbb\xbf{\"preference\":\"ru\"}", 0x0409),
            UiLanguage::Russian
        );
        assert_eq!(
            UiLanguage::from_settings(br#"{"preference":"auto"}"#, 0x0419),
            UiLanguage::Russian
        );
        assert_eq!(
            UiLanguage::from_settings(br#"{"nested":{"preference":"ru"}}"#, 0x0409),
            UiLanguage::English
        );
        assert_eq!(
            UiLanguage::from_settings(br#"{"preference":"ru""#, 0x0409),
            UiLanguage::English
        );
    }
}
