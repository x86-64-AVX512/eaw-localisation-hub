//! Codex CLI executable discovery (`codex-executable.mjs`).

use std::env;
use std::fs;
use std::path::{Path, PathBuf};

const NOT_FOUND: &str = "Codex CLI не найден. Выберите установку Codex в инсталлере Hub или установите Codex CLI отдельно, затем перезапустите Desktop Agent.";

fn is_file(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|m| m.is_file())
}

pub fn codex_executable() -> Result<PathBuf, String> {
    let override_val = env::var("EAW_HUB_CODEX_EXECUTABLE")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    let path_var = env::var("PATH").unwrap_or_default();
    let local_appdata = env::var("LOCALAPPDATA").ok();
    discover_codex_executable(
        override_val.as_deref(),
        &path_var,
        local_appdata.as_deref(),
        cfg!(windows),
        env::consts::ARCH,
    )
}

pub fn discover_codex_executable(
    override_val: Option<&str>,
    path_var: &str,
    local_appdata: Option<&str>,
    is_windows: bool,
    arch: &str,
) -> Result<PathBuf, String> {
    if !is_windows {
        return Ok(PathBuf::from(override_val.unwrap_or("codex")));
    }
    if let Some(ov) = override_val {
        let lower = ov.to_ascii_lowercase();
        if !(lower.ends_with(".cmd") || lower.ends_with(".bat")) {
            return Ok(PathBuf::from(ov));
        }
    }

    let (npm_arch, node_arch) = match arch {
        "x86_64" => (Some("x86_64"), "x64"),
        "aarch64" => (Some("aarch64"), "arm64"),
        _ => (None, ""),
    };
    let target = npm_arch.map(|a| format!("{a}-pc-windows-msvc"));

    let mut directories: Vec<PathBuf> = if let Some(ov) = override_val {
        let abs = PathBuf::from(ov);
        abs.parent()
            .map(|p| vec![p.to_path_buf()])
            .unwrap_or_default()
    } else {
        path_var
            .split(';')
            .map(|e| e.trim().trim_matches('"'))
            .filter(|e| !e.is_empty())
            .map(PathBuf::from)
            .collect()
    };

    if override_val.is_none()
        && let Some(local) = local_appdata.filter(|s| !s.trim().is_empty())
    {
        let local_path = PathBuf::from(local);
        let winget_root = local_path.join("Microsoft").join("WinGet");
        directories.push(
            local_path
                .join("Programs")
                .join("OpenAI")
                .join("Codex")
                .join("bin"),
        );
        directories.push(winget_root.join("Links"));
        directories.push(
            winget_root
                .join("Packages")
                .join("OpenAI.Codex_Microsoft.Winget.Source_8wekyb3d8bbwe"),
        );
    }

    for dir in directories {
        if !dir.is_absolute() {
            continue;
        }
        let native = dir.join("codex.exe");
        if override_val.is_none() && is_file(&native) {
            return Ok(native);
        }
        let Some(ref target_triple) = target else {
            continue;
        };
        let shim = override_val
            .map(PathBuf::from)
            .unwrap_or_else(|| dir.join("codex.cmd"));
        if !is_file(&shim) {
            continue;
        }
        let pkg = dir.join("node_modules").join("@openai").join("codex");
        let win_pkg = format!("codex-win32-{node_arch}");
        let vendors = [
            pkg.join("node_modules")
                .join("@openai")
                .join(&win_pkg)
                .join("vendor")
                .join(target_triple),
            dir.join("node_modules")
                .join("@openai")
                .join(&win_pkg)
                .join("vendor")
                .join(target_triple),
            pkg.join("vendor").join(target_triple),
        ];
        for vendor in vendors {
            for candidate in [
                vendor.join("bin").join("codex.exe"),
                vendor.join("codex").join("codex.exe"),
            ] {
                if is_file(&candidate) {
                    return Ok(candidate);
                }
            }
        }
    }

    Err(NOT_FOUND.into())
}
