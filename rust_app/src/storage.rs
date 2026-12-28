//! Безпечний запис файлів: старий вміст зникає лише тоді, коли новий уже повністю на диску.

use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(suffix);
    PathBuf::from(name)
}

pub fn backup_path(path: &Path) -> PathBuf {
    with_suffix(path, ".bak")
}

/// Записує у тимчасовий файл і одним кроком замінює ним попередній.
pub fn write_atomic(path: &Path, content: &str) -> io::Result<()> {
    let tmp = with_suffix(path, ".tmp");
    let mut file = File::create(&tmp)?;
    file.write_all(content.as_bytes())?;
    file.sync_data()?;
    drop(file);
    fs::rename(&tmp, path).inspect_err(|_| {
        let _ = fs::remove_file(&tmp);
    })
}

/// Те саме, але попередню версію лишає поруч як `.bak`. Пошкоджений файл копію не замінює.
pub fn write_json_with_backup(path: &Path, content: &str) -> io::Result<()> {
    if let Ok(previous) = fs::read_to_string(path) {
        if previous != content && is_json(&previous) {
            write_atomic(&backup_path(path), &previous)?;
        }
    }
    write_atomic(path, content)
}

fn is_json(text: &str) -> bool {
    serde_json::from_str::<serde::de::IgnoredAny>(text).is_ok()
}
