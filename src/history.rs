//! Small tool-convenience histories stored under `$XDG_STATE_HOME/omapic`:
//! shell command history and recently visited folders (never anything about images).

use std::path::{Path, PathBuf};

const KEPT: usize = 200;
const RECENT_FOLDERS_KEPT: usize = 24;

fn state_dir() -> Option<PathBuf> {
    let state = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| Some(PathBuf::from(std::env::var_os("HOME")?).join(".local/state")))?;
    Some(state.join("omapic"))
}

pub fn default_path() -> Option<PathBuf> {
    Some(state_dir()?.join("shell-history"))
}

pub fn recent_folders_path() -> Option<PathBuf> {
    Some(state_dir()?.join("recent-folders"))
}

/// Most recent first.
pub fn load(path: &Path) -> Vec<String> {
    let text = std::fs::read_to_string(path).unwrap_or_default();
    text.lines().rev().map(str::to_string).filter(|l| !l.trim().is_empty()).collect()
}

/// Load recently visited folders that still exist on disk, most recent first.
pub fn load_recent_folders(path: &Path) -> Vec<PathBuf> {
    load(path)
        .into_iter()
        .map(PathBuf::from)
        .filter(|p| p.is_dir())
        .take(RECENT_FOLDERS_KEPT)
        .collect()
}

/// Record `dir` as the most recently visited folder.
pub fn remember_folder(path: &Path, dir: &Path) -> std::io::Result<()> {
    let abs = std::path::absolute(dir).unwrap_or_else(|_| dir.to_path_buf());
    let entry = abs.display().to_string();
    let mut entries = load(path);
    entries.retain(|e| *e != entry);
    entries.insert(0, entry);
    entries.truncate(RECENT_FOLDERS_KEPT);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let text: String = entries.iter().rev().map(|e| format!("{e}\n")).collect();
    std::fs::write(path, text)
}

/// Put `command` at the top; an older copy of it goes.
pub fn remember(path: &Path, command: &str) -> std::io::Result<()> {
    let command = command.trim().replace('\n', " ");
    let mut entries = load(path);
    entries.retain(|e| *e != command);
    entries.insert(0, command);
    entries.truncate(KEPT);
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let text: String = entries.iter().rev().map(|e| format!("{e}\n")).collect();
    std::fs::write(path, text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn newest_first_without_duplicates() {
        let path = std::env::temp_dir().join(format!("omapic-history-{}/h", std::process::id()));
        let _ = std::fs::remove_file(&path);
        assert!(load(&path).is_empty());
        for command in ["a {}", "b {}", "a {}", "  c {+} "] {
            remember(&path, command).unwrap();
        }
        assert_eq!(load(&path), ["c {+}", "a {}", "b {}"]);
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn remembers_recent_folders_and_skips_missing() {
        let base = std::env::temp_dir().join(format!("omapic-recent-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let a = base.join("a");
        let b = base.join("b");
        let gone = base.join("gone");
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        std::fs::create_dir_all(&gone).unwrap();
        let file = base.join("recent-folders");

        remember_folder(&file, &a).unwrap();
        remember_folder(&file, &gone).unwrap();
        remember_folder(&file, &b).unwrap();
        remember_folder(&file, &a).unwrap();
        std::fs::remove_dir(&gone).unwrap();

        assert_eq!(load_recent_folders(&file), vec![a, b]);
        std::fs::remove_dir_all(&base).unwrap();
    }
}
