//! Read-only file details and platform file-reveal actions.
use std::{fs, path::{Path, PathBuf}, process::Command};

type Result<T> = std::result::Result<T, String>;

#[derive(Debug)]
pub struct FileDetails {
    pub path: PathBuf,
    pub size: Option<u64>,
    pub status: String,
    pub related: Vec<PathBuf>,
    pub pair_note: String,
}

pub fn related_files(path: &Path) -> Result<Vec<PathBuf>> {
    let ext = path.extension().unwrap_or_default().to_string_lossy().to_lowercase();
    let partner = match ext.as_str() { "cdg" => "mp3", "mp3" => "cdg", _ => return Ok(Vec::new()) };
    let stem = path.file_stem().unwrap_or_default().to_string_lossy().to_lowercase();
    let mut related = Vec::new();
    for entry in fs::read_dir(path.parent().ok_or("No containing folder")?).map_err(|e| e.to_string())? {
        let entry = entry.map_err(|e| e.to_string())?;
        let candidate = entry.path();
        if candidate.extension().unwrap_or_default().to_string_lossy().eq_ignore_ascii_case(partner)
            && candidate.file_stem().unwrap_or_default().to_string_lossy().to_lowercase() == stem
            && entry.metadata().map_err(|e| e.to_string())?.is_file() {
            related.push(candidate);
        }
    }
    related.sort();
    Ok(related)
}

pub fn details(path: &Path) -> FileDetails {
    let (size, status) = match fs::metadata(path) {
        Ok(meta) if meta.is_file() => (Some(meta.len()), "File is available".into()),
        Ok(_) => (None, "Path is not a regular file".into()),
        Err(e) => (None, format!("Unavailable: {e}")),
    };
    let (related, pair_note) = match related_files(path) {
        Ok(paths) => {
            let ext = path.extension().unwrap_or_default().to_string_lossy().to_lowercase();
            let note = if !matches!(ext.as_str(), "cdg" | "mp3") { "Not a loose MP3/CDG file" }
                else { match paths.len() { 0 => "No same-name partner found", 1 => "One matching partner", _ => "Multiple possible partners; review manually" } };
            (paths, note.into())
        },
        Err(error) => (Vec::new(), format!("Could not inspect partners: {error}")),
    };
    FileDetails { path: path.into(), size, status, related, pair_note }
}

pub fn reveal(path: &Path) -> Result<()> {
    // For unavailable files, select the nearest existing containing folder.
    let mut target = path.to_owned();
    while !target.exists() { if !target.pop() { return Err("No existing containing folder found.".into()); } }
    #[cfg(target_os = "macos")]
    let status = Command::new("/usr/bin/open").arg("-R").arg("--").arg(&target).status();
    #[cfg(target_os = "windows")]
    let status = Command::new("explorer.exe").arg(format!("/select,{}", target.display())).status();
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    let status = Command::new("xdg-open").arg(target.parent().unwrap_or(&target)).status();
    let status = status.map_err(|e| e.to_string())?;
    if status.success() { Ok(()) } else { Err(format!("Could not reveal the path ({status}).")) }
}


#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn details_find_case_insensitive_partners_without_changing_files() {
        let dir = tempfile::tempdir().unwrap();
        let cdg = dir.path().join("song.CDG");
        let mp3 = dir.path().join("song.MP3");
        fs::write(&cdg, b"graphics").unwrap();
        fs::write(&mp3, b"audio").unwrap();
        let info = details(&cdg);
        assert_eq!(info.size, Some(8));
        assert_eq!(info.related, vec![mp3.clone()]);
        assert_eq!(fs::read(cdg).unwrap(), b"graphics");
        assert_eq!(fs::read(mp3).unwrap(), b"audio");
    }
    #[test]
    fn unavailable_details_are_reported_without_creating_files() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("$(no shell) missing.zip");
        let info = details(&source);
        assert_eq!(info.size, None);
        assert!(info.status.contains("Unavailable"));
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
    }
}
