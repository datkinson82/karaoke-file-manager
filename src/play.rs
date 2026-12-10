//! Play a track in the installed mpv, in a window of its own. Read-only: files
//! are only opened by mpv, and ZIPs are played in place (mpv's archive://), not
//! extracted. A bundled mpv can replace `find_mpv` later.
use std::{ffi::OsString, fs, path::{Path, PathBuf}, process::{Command, Stdio}};

/// Where mpv is usually installed on a Mac (Homebrew on Apple silicon and
/// Intel, the mpv.app bundle), then anything else on PATH. An app opened from
/// the Finder doesn't get the shell's PATH, so the usual places come first.
pub fn find_mpv() -> Option<PathBuf> {
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
    let known = [
        PathBuf::from("/opt/homebrew/bin/mpv"),
        PathBuf::from("/usr/local/bin/mpv"),
        PathBuf::from("/Applications/mpv.app/Contents/MacOS/mpv"),
        home.join("Applications/mpv.app/Contents/MacOS/mpv"),
    ];
    let on_path = std::env::var_os("PATH").into_iter().flat_map(|p| std::env::split_paths(&p).collect::<Vec<_>>()).map(|d| d.join("mpv"));
    known.into_iter().chain(on_path).find(|p| p.is_file())
}

fn extension(path: &Path) -> String {
    path.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default()
}

/// The MP3 beside a CDG: same name, any capitals. More than one is ambiguous.
fn mp3_for(cdg: &Path) -> Result<PathBuf, String> {
    let folder = cdg.parent().ok_or("This CDG has no folder.")?;
    let stem = cdg.file_stem().unwrap_or_default().to_string_lossy().to_lowercase();
    let found: Vec<PathBuf> = fs::read_dir(folder).map_err(|e| format!("Can't read the folder: {e}"))?
        .filter_map(Result::ok).map(|e| e.path())
        .filter(|p| extension(p) == "mp3" && p.file_stem().is_some_and(|s| s.to_string_lossy().to_lowercase() == stem))
        .collect();
    match found.len() {
        1 => Ok(found.into_iter().next().unwrap()),
        0 => Err("No MP3 with the same name beside this CDG.".into()),
        _ => Err("More than one MP3 matches this CDG's name; rename one first.".into()),
    }
}

/// What to give mpv to play `path`: the video (or CDG graphics) and, for a
/// CDG, its MP3 as the audio.
pub fn mpv_args(path: &Path) -> Result<Vec<OsString>, String> {
    if !path.is_file() { return Err("This file isn't there any more. Rescan the folder.".into()); }
    let (video, audio) = match extension(path).as_str() {
        "cdg" => (path.as_os_str().to_owned(), Some(mp3_for(path)?.into_os_string())),
        "zip" => {
            let file = fs::File::open(path).map_err(|e| format!("Can't open the ZIP: {e}"))?;
            let archive = zip::ZipArchive::new(file).map_err(|e| format!("Can't read the ZIP: {e}"))?;
            let names: Vec<String> = archive.file_names().map(str::to_owned).collect();
            let of = |ext: &str| names.iter().find(|n| extension(Path::new(n)) == ext).cloned();
            // mpv's archive:// separates the ZIP from the entry with "|".
            if path.to_string_lossy().contains('|') { return Err("mpv can't open a ZIP whose name contains \"|\".".into()); }
            let entry = |name: String| OsString::from(format!("archive://{}|/{}", path.display(), name));
            match (of("cdg"), of("mp3"), of("mp4")) {
                (Some(cdg), Some(mp3), _) => (entry(cdg), Some(entry(mp3))),
                (_, _, Some(mp4)) => (entry(mp4), None),
                _ => return Err("This ZIP has no CDG+MP3 pair or MP4 to play.".into()),
            }
        },
        _ => (path.as_os_str().to_owned(), None),
    };
    let title = path.file_name().unwrap_or_default().to_string_lossy();
    // Ignore the user's mpv.conf watch-later/resume so each play starts at the top,
    // and open a window at half the screen, since CDG graphics are tiny.
    let mut args: Vec<OsString> = ["--force-window=immediate", "--autofit=50%", "--no-resume-playback", "--keep-open=no"].map(OsString::from).to_vec();
    args.push(format!("--title={title}").into());
    if let Some(audio) = audio { let mut a = OsString::from("--audio-file="); a.push(audio); args.push(a); }
    args.push("--".into());
    args.push(video);
    Ok(args)
}

/// Open `path` in a new mpv window. Returns once mpv has started.
pub fn play(path: &Path) -> Result<(), String> {
    let mpv = find_mpv().ok_or("mpv isn't installed. Install it with: brew install mpv")?;
    let args = mpv_args(path)?;
    let mut child = Command::new(mpv).args(args).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null())
        .spawn().map_err(|e| format!("Couldn't start mpv: {e}"))?;
    // Reap it when the window closes.
    std::thread::spawn(move || { let _ = child.wait(); });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    #[test]
    fn cdg_plays_with_its_mp3_and_zip_in_place() {
        let dir = tempfile::tempdir().unwrap();
        let cdg = dir.path().join("D1 - A - B.cdg");
        fs::write(&cdg, b"g").unwrap();
        assert!(mpv_args(&cdg).is_err(), "no MP3 yet");
        fs::write(dir.path().join("D1 - A - B.MP3"), b"a").unwrap();
        let args = mpv_args(&cdg).unwrap();
        assert!(args.iter().any(|a| a.to_string_lossy().starts_with("--audio-file=") && a.to_string_lossy().ends_with("D1 - A - B.MP3")));
        assert_eq!(args.last().unwrap(), cdg.as_os_str());

        let zip = dir.path().join("D2 - A - C.zip");
        let mut writer = zip::ZipWriter::new(fs::File::create(&zip).unwrap());
        for name in ["D2 - A - C.mp3", "D2 - A - C.cdg"] {
            writer.start_file(name, zip::write::SimpleFileOptions::default()).unwrap();
            writer.write_all(b"x").unwrap();
        }
        writer.finish().unwrap();
        let args = mpv_args(&zip).unwrap();
        assert_eq!(args.last().unwrap().to_string_lossy(), format!("archive://{}|/D2 - A - C.cdg", zip.display()));
        assert!(args.iter().any(|a| a.to_string_lossy() == format!("--audio-file=archive://{}|/D2 - A - C.mp3", zip.display())));
    }
}
