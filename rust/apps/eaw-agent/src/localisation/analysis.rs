//! Byte-level BOM and strict UTF-8 diagnostics (`localisation-file-analysis.mjs`).

use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::tracked_fs::read_tracked_bytes_bounded;

const MAX_FILE_BYTES: u64 = 16 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ByteDiagnostic {
    pub code: String,
    pub message: String,
    pub severity: String,
    pub line_number: usize,
    pub start_column: usize,
    pub end_column: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FileDiagnosticsReport {
    pub relative_path: String,
    pub diagnostics: Vec<ByteDiagnostic>,
}

pub fn localisation_byte_diagnostics(bytes: &[u8]) -> Vec<ByteDiagnostic> {
    let mut diagnostics = Vec::new();
    let push = |out: &mut Vec<ByteDiagnostic>, code: &str, message: &str| {
        out.push(ByteDiagnostic {
            code: code.to_owned(),
            message: message.to_owned(),
            severity: "error".into(),
            line_number: 1,
            start_column: 1,
            end_column: 2,
        });
    };

    if bytes.get(0..3) != Some(&[0xEF, 0xBB, 0xBF]) {
        push(
            &mut diagnostics,
            "disk-missing-utf8-bom",
            "Файл на диске: отсутствует UTF-8 BOM. Загрузчик HOI4 может не прочитать этот файл.",
        );
    }
    if std::str::from_utf8(bytes).is_err() {
        push(
            &mut diagnostics,
            "disk-invalid-utf8",
            "Файл на диске: некорректные байты UTF-8. Проверьте кодировку файла.",
        );
    }
    diagnostics
}

/// Inspects raw bytes of a tracked localisation file without rewriting it.
pub fn inspect_localisation_file(
    repository: &Path,
    requested_path: &Path,
) -> Result<FileDiagnosticsReport, String> {
    let absolute = if requested_path.is_absolute() {
        requested_path.to_path_buf()
    } else {
        repository.join(requested_path)
    };
    let (relative_path, bytes) = read_tracked_bytes_bounded(repository, &absolute, MAX_FILE_BYTES)
        .map_err(|e| e.to_string())?;
    Ok(FileDiagnosticsReport {
        relative_path,
        diagnostics: localisation_byte_diagnostics(&bytes),
    })
}
