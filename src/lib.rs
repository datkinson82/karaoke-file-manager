//! Media indexing, inspection, and separately journalled same-volume moves.
use serde::{Deserialize, Serialize};
use std::{collections::{HashMap, HashSet}, fs, io::{self, Write}, path::{Path, PathBuf}};

/// How a folder's filenames are laid out. Fields are separated by " - " (space
/// dash space) so names like "Blink-182" are never split.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Pattern {
    #[default]
    DiscidArtistTitle,
    DiscidTitleArtist,
    ArtistTitle,
    TitleArtist,
    ArtistTitleDiscid,
    TitleArtistDiscid,
    ArtistTitleBracket,
    TitleArtistBracket,
    ArtistTitleParen,
    /// "Artist - Title - (DISCID)": read as `ArtistTitleParen`, written with the dash.
    ArtistTitleDashParen,
    FileMetadata,
}

impl Pattern {
    pub const ALL: [Pattern; 11] = [Pattern::DiscidArtistTitle, Pattern::DiscidTitleArtist, Pattern::ArtistTitle, Pattern::TitleArtist,
        Pattern::ArtistTitleDiscid, Pattern::TitleArtistDiscid, Pattern::ArtistTitleBracket,
        Pattern::TitleArtistBracket, Pattern::ArtistTitleParen, Pattern::ArtistTitleDashParen, Pattern::FileMetadata];

    pub fn label(self) -> &'static str {
        match self {
            Pattern::FileMetadata => "File metadata",
            Pattern::ArtistTitle => "Artist - Title",
            Pattern::TitleArtist => "Title - Artist",
            Pattern::DiscidArtistTitle => "DISCID - Artist - Title",
            Pattern::DiscidTitleArtist => "DISCID - Title - Artist",
            Pattern::ArtistTitleDiscid => "Artist - Title - DISCID",
            Pattern::TitleArtistDiscid => "Title - Artist - DISCID",
            Pattern::ArtistTitleBracket => "Artist - Title [DISCID]",
            Pattern::TitleArtistBracket => "Title - Artist [DISCID]",
            Pattern::ArtistTitleParen => "Artist - Title (DISCID)",
            Pattern::ArtistTitleDashParen => "Artist - Title - (DISCID)",
        }
    }

    fn artist_first(self) -> bool {
        matches!(self, Pattern::ArtistTitle | Pattern::DiscidArtistTitle | Pattern::ArtistTitleDiscid
            | Pattern::ArtistTitleBracket | Pattern::ArtistTitleParen | Pattern::ArtistTitleDashParen)
    }
}

/// Split a filename (without extension) into (disc ID, artist, title).
/// Partial matches are best effort: two fields become artist and title in the
/// pattern's order with no disc ID; a single field becomes the title.
pub fn parse_filename(base: &str, pattern: Pattern) -> (String, String, String) {
    let base = base.trim();
    let order = |first: &str, second: &str| {
        let (first, second) = (first.trim().to_owned(), second.trim().to_owned());
        if pattern.artist_first() { (first, second) } else { (second, first) }
    };
    match pattern {
        Pattern::FileMetadata => parse_filename(base, Pattern::default()),
        Pattern::ArtistTitle | Pattern::TitleArtist => match base.split_once(" - ") {
            Some((first, second)) => { let (a, t) = order(first, second); (String::new(), a, t) }
            None => (String::new(), String::new(), base.into()),
        },
        Pattern::DiscidArtistTitle | Pattern::DiscidTitleArtist => {
            // The disc ID comes first; the last field may itself contain " - ".
            let parts: Vec<&str> = base.splitn(3, " - ").collect();
            match parts[..] {
                [disc, first, second] => { let (a, t) = order(first, second); (disc.trim().into(), a, t) }
                [first, second] => { let (a, t) = order(first, second); (String::new(), a, t) }
                _ => (String::new(), String::new(), base.into()),
            }
        }
        Pattern::ArtistTitleDiscid | Pattern::TitleArtistDiscid => {
            // Peel the disc ID off the right, so a title containing " - " cannot swallow it.
            let count = base.split(" - ").count();
            if count >= 3 {
                let (head, disc) = base.rsplit_once(" - ").unwrap();
                let (first, second) = head.split_once(" - ").unwrap();
                let (a, t) = order(first, second);
                (disc.trim().into(), a, t)
            } else if let Some((first, second)) = base.split_once(" - ") {
                let (a, t) = order(first, second);
                (String::new(), a, t)
            } else {
                (String::new(), String::new(), base.into())
            }
        }
        Pattern::ArtistTitleBracket | Pattern::TitleArtistBracket | Pattern::ArtistTitleParen | Pattern::ArtistTitleDashParen => {
            let round = matches!(pattern, Pattern::ArtistTitleParen | Pattern::ArtistTitleDashParen);
            let (open, close) = if round { ('(', ')') } else { ('[', ']') };
            let mut rest = base;
            let mut disc = String::new();
            if let Some(inner) = base.strip_suffix(close) {
                if let Some(start) = inner.rfind(open) {
                    let id = &inner[start + 1..];
                    if !id.trim().is_empty() && !id.contains([open, close]) {
                        disc = id.trim().into();
                        // Tolerate "Artist - Title - [ID]".
                        rest = inner[..start].trim_end().trim_end_matches('-').trim();
                    }
                }
            }
            match rest.split_once(" - ") {
                Some((first, second)) => { let (a, t) = order(first, second); (disc, a, t) }
                None => (disc, String::new(), rest.trim().into()),
            }
        }
    }
}


#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Root {
    pub path: PathBuf,
    #[serde(default)]
    pub pattern: Pattern,
}

pub fn pattern_for(roots: &[Root], path: &Path) -> Pattern {
    roots.iter().filter(|r| path.starts_with(&r.path))
        .max_by_key(|r| r.path.components().count()).map_or(Pattern::default(), |r| r.pattern)
}

/// Snapshot v2 includes folder layouts. The UI also accepts the original track-array format.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Library {
    #[serde(default)]
    pub roots: Vec<Root>,
    pub tracks: Vec<Track>,
}

pub fn decode_library(bytes: &[u8]) -> Result<Library, serde_json::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Saved { Current(Library), Legacy(Vec<Track>) }
    Ok(match serde_json::from_slice(bytes)? {
        Saved::Current(library) => library,
        Saved::Legacy(tracks) => Library { roots: Vec::new(), tracks },
    })
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Track {
    pub path: PathBuf,
    pub disc_id: String,
    pub artist: String,
    pub title: String,
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata_note: Option<String>,
}

impl Track {
    pub fn from_path(path: PathBuf) -> Self {
        Self::from_pattern(path, Pattern::default())
    }

    pub fn from_pattern(path: PathBuf, pattern: Pattern) -> Self {
        let stem = path.file_stem().unwrap_or_default().to_string_lossy();
        let (disc_id, artist, title) = parse_filename(&stem, pattern);
        let kind = kind_for(&path);
        Self { path, disc_id, artist, title, kind, metadata_note: (pattern == Pattern::FileMetadata).then(|| "File tags not read yet; scan this folder to read metadata.".into()) }
    }
}

/// Display type for a track path: CDG stands for its MP3+G pair.
pub fn kind_for(path: &Path) -> String {
    match extension(path).as_str() { "cdg" => "mp3g", "zip" => "zip", "mp4" => "mp4", _ => "file" }.into()
}

fn extension(path: &Path) -> String {
    path.extension().unwrap_or_default().to_string_lossy().to_lowercase()
}

pub struct ScanResult { pub tracks: Vec<Track>, pub warnings: Vec<String>, pub cancelled: bool }

#[derive(Clone, Debug, Default)]
pub struct WorkProgress {
    pub phase: String,
    pub current_folder: PathBuf,
    pub folders: usize,
    pub files: usize,
    pub songs: usize,
    pub checked: usize,
    pub total: usize,
}

use std::sync::atomic::{AtomicBool, Ordering};

/// Walk names only. Cancellation is checked between entries and directories.
/// A filesystem call already blocked on a drive must return before cancellation completes.
fn walk_roots(
    roots: &[Root], cancel: &AtomicBool, progress: &mut WorkProgress,
    publish: &mut impl FnMut(&WorkProgress), visit: &mut impl FnMut(PathBuf),
) -> Vec<String> {
    let mut warnings = Vec::new();
    let mut pending: Vec<_> = roots.iter().filter(|root| !roots.iter().any(|other|
        other.path != root.path && root.path.starts_with(&other.path)))
        .map(|r| r.path.clone()).collect();
    let mut seen = HashSet::new();
    while let Some(directory) = pending.pop() {
        if cancel.load(Ordering::Relaxed) { break; }
        if !seen.insert(directory.clone()) { continue; }
        progress.current_folder = directory.clone();
        progress.folders += 1;
        publish(progress);
        let entries = match fs::read_dir(&directory) {
            Ok(entries) => entries,
            Err(error) => { warnings.push(format!("{}: {error}", directory.display())); continue; }
        };
        for entry in entries {
            if cancel.load(Ordering::Relaxed) { break; }
            let entry = match entry { Ok(e) => e, Err(e) => { warnings.push(e.to_string()); continue; } };
            let kind = match entry.file_type() { Ok(k) => k, Err(e) => { warnings.push(e.to_string()); continue; } };
            if kind.is_symlink() { continue; }
            let path = entry.path();
            if kind.is_dir() { pending.push(path); }
            else if kind.is_file() {
                progress.files += 1;
                if !entry.file_name().to_string_lossy().starts_with("._") {
                    let ext = extension(&path);
                    if matches!(ext.as_str(), "zip" | "mp4" | "cdg" | "mp3") {
                        if ext != "mp3" { progress.songs += 1; }
                        if progress.phase == "Scanning files and reading tags" { publish(progress); }
                        match path.canonicalize() {
                            Ok(path) => visit(path),
                            Err(error) => warnings.push(format!("{}: {error}", path.display())),
                        }
                    }
                }
                if progress.files % 128 == 0 { publish(progress); }
            }
        }
    }
    publish(progress);
    warnings
}

pub fn scan(root: &Path) -> ScanResult {
    scan_roots(&[Root { path: root.into(), pattern: Pattern::default() }])
}

/// Tracks whose file is gone from a folder that is still there: moved or
/// deleted outside the app. A track is only reported when its folder (the
/// deepest added folder holding it) can be read before and after the check, so
/// an unplugged drive or unreachable share never empties the list. Tracks
/// outside every added folder are left alone.
pub fn missing_tracks(paths: &[PathBuf], roots: &[Root], cancel: &AtomicBool) -> Vec<PathBuf> {
    let root_of = |path: &Path| roots.iter().filter(|r| path.starts_with(&r.path)).max_by_key(|r| r.path.components().count()).map(|r| r.path.clone());
    let reachable = |root: &Path| fs::read_dir(root).is_ok();
    let mut up: HashMap<PathBuf, bool> = HashMap::new();
    let mut missing: Vec<(PathBuf, PathBuf)> = Vec::new();
    for path in paths {
        if cancel.load(Ordering::Relaxed) { return Vec::new(); }
        let Some(root) = root_of(path) else { continue };
        if !*up.entry(root.clone()).or_insert_with(|| reachable(&root)) { continue; }
        // Only "not found" counts; a permission or I/O error keeps the entry.
        if matches!(fs::symlink_metadata(path), Err(e) if e.kind() == std::io::ErrorKind::NotFound) { missing.push((path.clone(), root)); }
    }
    // A drive unplugged during the check makes everything after it "not found".
    let still: HashMap<PathBuf, bool> = up.into_keys().map(|root| { let ok = reachable(&root); (root, ok) }).collect();
    missing.into_iter().filter(|(_, root)| still.get(root) == Some(&true)).map(|(path, _)| path).collect()
}

pub fn scan_roots(roots: &[Root]) -> ScanResult {
    scan_roots_controlled(roots, &AtomicBool::new(false), |_| {})
}

/// Results are staged until completion. The UI discards them on cancellation.
pub fn scan_roots_controlled(roots: &[Root], cancel: &AtomicBool, mut publish: impl FnMut(&WorkProgress)) -> ScanResult {
    let mut result = ScanResult { tracks: Vec::new(), warnings: Vec::new(), cancelled: false };
    let mut seen = HashSet::new();
    let mut tag_warnings = Vec::new();
    let mut tag_reader = metadata::MetadataReader::default();
    let mut progress = WorkProgress { phase: if roots.iter().any(|r| r.pattern == Pattern::FileMetadata) { "Scanning files and reading tags".into() } else { "Scanning folders".into() }, ..Default::default() };
    result.warnings = walk_roots(roots, cancel, &mut progress, &mut publish, &mut |path| {
        if extension(&path) != "mp3" && seen.insert(path.clone()) {
            let pattern = pattern_for(roots, &path);
            let mut track = Track::from_pattern(path, pattern);
            if pattern == Pattern::FileMetadata && !cancel.load(Ordering::Relaxed) {
                if let Some(warning) = tag_reader.read_into(&mut track, cancel) { tag_warnings.push(warning); }
            }
            result.tracks.push(track);
        }
    });
    result.warnings.extend(tag_warnings);
    result.cancelled = cancel.load(Ordering::Relaxed);
    result
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HealthKind { Unavailable, MissingMp3, MissingCdg, AmbiguousPair, CannotInspect }
impl HealthKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Unavailable => "Indexed file unavailable", Self::MissingMp3 => "CDG missing MP3",
            Self::MissingCdg => "MP3 without CDG", Self::AmbiguousPair => "Multiple possible partners",
            Self::CannotInspect => "Could not inspect",
        }
    }
}
#[derive(Clone, Debug)]
pub struct HealthIssue { pub path: PathBuf, pub kind: HealthKind, pub detail: String }
#[derive(Default)]
pub struct HealthReport {
    pub checked: usize, pub audio_files: usize, pub issues: Vec<HealthIssue>,
    pub warnings: Vec<String>, pub cancelled: bool,
}

/// Read-only existence/pair checks, not a ZIP integrity or playback test.
pub fn check_health(roots: &[Root], tracks: &[Track], cancel: &AtomicBool, mut publish: impl FnMut(&WorkProgress)) -> HealthReport {
    let mut report = HealthReport::default();
    let mut audio = HashSet::new();
    let mut cdgs = HashSet::new();
    let mut progress = WorkProgress { phase: "Finding MP3/CDG partners".into(), ..Default::default() };
    report.warnings = walk_roots(roots, cancel, &mut progress, &mut publish, &mut |path| {
        match extension(&path).as_str() { "mp3" => { audio.insert(path); }, "cdg" => { cdgs.insert(path); }, _ => () }
    });
    report.audio_files = audio.len();
    progress.phase = "Checking indexed files".into();
    progress.total = tracks.len();
    let mut seen = HashSet::new();
    for track in tracks {
        if cancel.load(Ordering::Relaxed) { break; }
        progress.checked += 1;
        report.checked += 1;
        progress.current_folder = track.path.parent().unwrap_or(Path::new("")).into();
        if seen.insert(track.path.clone()) {
            match fs::metadata(&track.path) {
                Ok(meta) if meta.is_file() => { if extension(&track.path) == "cdg" { cdgs.insert(track.path.clone()); } },
                Ok(_) => report.issues.push(HealthIssue { path: track.path.clone(), kind: HealthKind::Unavailable, detail: "Path is not a regular file.".into() }),
                Err(error) => report.issues.push(HealthIssue { path: track.path.clone(), kind: if error.kind() == io::ErrorKind::NotFound { HealthKind::Unavailable } else { HealthKind::CannotInspect }, detail: error.to_string() }),
            }
        }
        if progress.checked % 128 == 0 { publish(&progress); }
    }
    // Build each directory's partner lookup once, instead of listing it per song.
    let mut pairs: Vec<_> = cdgs.into_iter().map(|p| (p, "mp3", HealthKind::MissingMp3))
        .chain(audio.into_iter().map(|p| (p, "cdg", HealthKind::MissingCdg))).collect();
    pairs.sort_by(|a,b| a.0.cmp(&b.0));
    progress.phase = "Checking loose file pairs".into();
    progress.total = pairs.len();
    progress.checked = 0;
    let mut previous_folder = PathBuf::new();
    let mut names: std::collections::HashMap<String, usize> = Default::default();
    let mut folder_error = None;
    for (path, partner_ext, missing_kind) in pairs {
        if cancel.load(Ordering::Relaxed) { break; }
        let folder = path.parent().unwrap_or(Path::new(""));
        if folder != previous_folder {
            previous_folder = folder.into();
            names.clear();
            folder_error = None;
            match fs::read_dir(folder) {
                Ok(entries) => for entry in entries {
                    if cancel.load(Ordering::Relaxed) { break; }
                    match entry.and_then(|e| e.metadata().map(|m| (e.path(), m))) {
                        Ok((p, meta)) if meta.is_file() => { *names.entry(p.file_name().unwrap_or_default().to_string_lossy().to_lowercase()).or_insert(0) += 1; },
                        Ok(_) => (), Err(error) => folder_error = Some(error.to_string()),
                    }
                },
                Err(error) => folder_error = Some(error.to_string()),
            }
        }
        let expected = path.with_extension(partner_ext).file_name().unwrap_or_default().to_string_lossy().to_lowercase();
        let count = names.get(&expected).copied().unwrap_or(0);
        if let Some(error) = &folder_error {
            report.issues.push(HealthIssue { path: path.clone(), kind: HealthKind::CannotInspect, detail: error.clone() });
        } else if count == 0 {
            report.issues.push(HealthIssue { path: path.clone(), kind: missing_kind, detail: if missing_kind == HealthKind::MissingCdg { "No same-name CDG beside this MP3. This may be ordinary audio rather than karaoke.".into() } else { "No same-name MP3 beside this CDG (extension/filename case is ignored).".into() } });
        } else if count > 1 {
            report.issues.push(HealthIssue { path: path.clone(), kind: HealthKind::AmbiguousPair, detail: "More than one partner matches when ignoring case. Review manually.".into() });
        }
        progress.checked += 1;
        progress.current_folder = folder.into();
        if progress.checked % 128 == 0 { publish(&progress); }
    }
    report.cancelled = cancel.load(Ordering::Relaxed);
    publish(&progress);
    report
}

pub fn songbook(tracks: &[Track]) -> Vec<(String, String)> {
    let mut seen = HashSet::new();
    let mut songs: Vec<_> = tracks.iter().map(|t| (t.artist.trim().to_owned(), t.title.trim().to_owned()))
        .filter(|(a,t)| !a.is_empty() && !t.is_empty())
        .filter(|(a,t)| seen.insert((a.to_lowercase(), t.to_lowercase()))).collect();
    songs.sort_by_cached_key(|(a,t)| (a.to_lowercase(), t.to_lowercase()));
    songs
}

pub fn songbook_csv(tracks: &[Track]) -> String {
    let field = |text: &str| if text.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", text.replace('"', "\"\""))
    } else { text.to_owned() };
    let mut csv = String::from("Artist,Title\r\n");
    for (artist, title) in songbook(tracks) {
        csv.push_str(&format!("{},{}\r\n", field(&artist), field(&title)));
    }
    csv
}

/// Exclusive creation also refuses existing symlinks. Never overwrite any file.
pub fn export_csv(path: &Path, tracks: &[Track]) -> io::Result<()> {
    if extension(path) != "csv" { return Err(io::Error::new(io::ErrorKind::InvalidInput, "Choose a filename ending in .csv.")); }
    let mut file = fs::OpenOptions::new().write(true).create_new(true).open(path)?;
    file.write_all(songbook_csv(tracks).as_bytes())?;
    file.sync_all()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn missing_tracks_only_counts_reachable_folders() {
        let dir = tempfile::tempdir().unwrap();
        let songs = dir.path().join("songs");
        fs::create_dir(&songs).unwrap();
        let kept = songs.join("D1 - A - B.mp4");
        fs::write(&kept, b"x").unwrap();
        let moved = songs.join("D2 - A - C.mp4");
        let unplugged = dir.path().join("drive/D3 - A - D.mp4");
        let outside = dir.path().join("elsewhere/D4 - A - E.mp4");
        let roots = vec![Root { path: songs.clone(), pattern: Pattern::default() }, Root { path: dir.path().join("drive"), pattern: Pattern::default() }];
        let paths = vec![kept, moved.clone(), unplugged, outside];
        assert_eq!(missing_tracks(&paths, &roots, &std::sync::atomic::AtomicBool::new(false)), vec![moved]);
        assert!(missing_tracks(&paths, &roots, &std::sync::atomic::AtomicBool::new(true)).is_empty());
    }
    #[test]
    fn parses_like_python() {
        let t = Track::from_path("/songs/D1 - Artist - Title - Live.CDG".into());
        assert_eq!((t.disc_id.as_str(),t.artist.as_str(),t.title.as_str(),t.kind.as_str()), ("D1","Artist","Title - Live","mp3g"));
    }
    #[test]
    fn singws_csv_contract() {
        let tracks = ["D1 - queen - Bohemian Rhapsody.zip", "D2 - QUEEN - BOHEMIAN RHAPSODY.mp4", "D3 - ABBA - SOS.cdg", "D4 - Crosby, Stills & Nash - Teach Your \"Children\".zip", "unknown.zip"]
            .iter().map(|p| Track::from_path(p.into())).collect::<Vec<_>>();
        assert_eq!(songbook_csv(&tracks), "Artist,Title\r\nABBA,SOS\r\n\"Crosby, Stills & Nash\",\"Teach Your \"\"Children\"\"\"\r\nqueen,Bohemian Rhapsody\r\n");
    }
    #[test]
    fn scan_preserves_media_and_finds_nested_files() {
        let d = tempfile::tempdir().unwrap();
        fs::create_dir(d.path().join("nested")).unwrap();
        for name in ["track.zip", "nested/song.cdg", "nested/song.mp3", "._hidden.zip"] { fs::write(d.path().join(name), b"original").unwrap(); }
        assert_eq!(scan(d.path()).tracks.len(), 2);
        for name in ["track.zip", "nested/song.cdg", "nested/song.mp3", "._hidden.zip"] { assert_eq!(fs::read(d.path().join(name)).unwrap(), b"original"); }
    }
    #[test]
    fn export_never_overwrites_or_writes_media_extensions() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("existing.csv");
        fs::write(&p, b"precious").unwrap();
        assert!(export_csv(&p, &[]).is_err());
        assert_eq!(fs::read(p).unwrap(), b"precious");
        assert!(export_csv(&d.path().join("song.zip"), &[]).is_err());
        assert!(!d.path().join("song.zip").exists());
    }
    #[cfg(unix)]
    #[test]
    fn symlinks_are_skipped_and_export_refuses_symlink() {
        let d = tempfile::tempdir().unwrap();
        let media = d.path().join("song.mp4");
        fs::write(&media, b"original").unwrap();
        std::os::unix::fs::symlink(d.path(), d.path().join("loop")).unwrap();
        std::os::unix::fs::symlink(&media, d.path().join("alias.mp4")).unwrap();
        let csv = d.path().join("alias.csv");
        std::os::unix::fs::symlink(&media, &csv).unwrap();
        assert_eq!(scan(d.path()).tracks.len(), 1);
        assert!(export_csv(&csv, &[]).is_err());
        assert_eq!(fs::read(media).unwrap(), b"original");
    }
}

#[cfg(test)]
mod folder_tests {
    use super::*;
    #[test]
    fn every_layout_reads_expected_fields() {
        for (pattern, name) in [
            (Pattern::DiscidArtistTitle, "D1 - Artist - Title - Live"),
            (Pattern::DiscidTitleArtist, "D1 - Title - Live Artist"),
            (Pattern::ArtistTitleDiscid, "Artist - Title - Live - D1"),
            (Pattern::TitleArtistDiscid, "Title - Artist - D1"),
            (Pattern::ArtistTitleBracket, "Artist - Title [D1]"),
            (Pattern::TitleArtistBracket, "Title - Artist [D1]"),
            (Pattern::ArtistTitleParen, "Artist - Title (D1)"),
            (Pattern::ArtistTitleDashParen, "Artist - Title - (D1)"),
            (Pattern::ArtistTitle, "Artist - Title"),
            (Pattern::TitleArtist, "Title - Artist"),
        ] {
            let (disc, artist, title) = parse_filename(name, pattern);
            let expected_disc = if matches!(pattern, Pattern::ArtistTitle | Pattern::TitleArtist) { "" } else { "D1" };
            assert_eq!(disc, expected_disc, "{}", pattern.label());
            if pattern == Pattern::DiscidTitleArtist { assert_eq!((artist.as_str(), title.as_str()), ("Live Artist", "Title")); }
            else { assert_eq!(artist, "Artist", "{}", pattern.label()); assert!(title.starts_with("Title")); }
        }
        assert_eq!(parse_filename("Blink-182 - Song - Live", Pattern::ArtistTitle), ("".into(), "Blink-182".into(), "Song - Live".into()));
        assert_eq!(parse_filename("Artist - Title", Pattern::DiscidArtistTitle), ("".into(), "Artist".into(), "Title".into()));
    }
    #[test]
    fn overlapping_roots_index_once_and_deepest_layout_wins() {
        let dir = tempfile::tempdir().unwrap();
        let child = dir.path().join("child");
        fs::create_dir(&child).unwrap();
        let parent_song = dir.path().join("D1 - Artist - Title.zip");
        let child_song = child.join("Other Artist - Other Title.mp4");
        fs::write(&parent_song, b"parent original").unwrap();
        fs::write(&child_song, b"child original").unwrap();
        let roots = vec![Root { path: dir.path().canonicalize().unwrap(), pattern: Pattern::DiscidArtistTitle }, Root { path: child.canonicalize().unwrap(), pattern: Pattern::ArtistTitle }];
        let found = scan_roots(&roots);
        assert_eq!(found.tracks.len(), 2);
        assert_eq!(found.tracks.iter().find(|t| t.kind == "mp4").unwrap().artist, "Other Artist");
        assert_eq!(fs::read(child_song).unwrap(), b"child original");
        assert_eq!(fs::read(parent_song).unwrap(), b"parent original");
    }
    #[test]
    fn snapshots_roundtrip_layouts_and_accept_old_arrays() {
        let library = Library { roots: vec![Root { path: "/songs".into(), pattern: Pattern::TitleArtistBracket }], tracks: vec![Track::from_path("/songs/Title - Artist [D1].zip".into())] };
        let decoded = decode_library(&serde_json::to_vec(&library).unwrap()).unwrap();
        assert_eq!(decoded.roots[0].pattern, Pattern::TitleArtistBracket);
        let old = decode_library(&serde_json::to_vec(&library.tracks).unwrap()).unwrap();
        assert!(old.roots.is_empty());
        assert_eq!(old.tracks.len(), 1);
        assert!(decode_library(b"incomplete json").is_err());
    }
    #[test]
    fn inaccessible_root_produces_warning_without_mutation() {
        let result = scan_roots(&[Root { path: "/definitely-missing-kfm-test-folder".into(), pattern: Pattern::default() }]);
        assert!(result.tracks.is_empty());
        assert!(!result.warnings.is_empty());
    }
}

#[cfg(test)]
mod worker_tests {
    use super::*;
    #[test]
    fn scan_reports_progress_and_cancels_mid_directory_without_writing() {
        let dir = tempfile::tempdir().unwrap();
        for n in 0..300 { fs::write(dir.path().join(format!("D{n} - Artist - Song.zip")), b"original").unwrap(); }
        let roots = [Root { path: dir.path().canonicalize().unwrap(), pattern: Pattern::default() }];
        let cancel = AtomicBool::new(false);
        let mut saw_progress = false;
        let result = scan_roots_controlled(&roots, &cancel, |progress| {
            if progress.files >= 128 { saw_progress = true; cancel.store(true, Ordering::Relaxed); }
        });
        assert!(saw_progress);
        assert!(result.cancelled);
        assert!(!result.tracks.is_empty());
        assert!(result.tracks.len() < 300);
        for entry in fs::read_dir(dir.path()).unwrap() { assert_eq!(fs::read(entry.unwrap().path()).unwrap(), b"original"); }
        let completed = scan_roots(&roots);
        assert!(!completed.cancelled);
        assert_eq!(completed.tracks.len(), 300);
    }
    #[test]
    fn health_identifies_missing_partners_and_unavailable_indexed_files() {
        let dir = tempfile::tempdir().unwrap();
        let fixtures = ["good.cdg", "good.MP3", "lonely.cdg", "audio.mp3", "movie.mp4"];
        for name in fixtures { fs::write(dir.path().join(name), name.as_bytes()).unwrap(); }
        let roots = [Root { path: dir.path().canonicalize().unwrap(), pattern: Pattern::default() }];
        let mut tracks = scan_roots(&roots).tracks;
        tracks.push(Track::from_path(dir.path().join("gone.zip")));
        let report = check_health(&roots, &tracks, &AtomicBool::new(false), |_| {});
        assert!(!report.cancelled);
        assert_eq!(report.checked, 4);
        assert_eq!(report.audio_files, 2);
        assert_eq!(report.issues.len(), 3);
        for (name, kind) in [("lonely.cdg", HealthKind::MissingMp3), ("audio.mp3", HealthKind::MissingCdg), ("gone.zip", HealthKind::Unavailable)] {
            assert!(report.issues.iter().any(|i| i.path.file_name().unwrap() == name && i.kind == kind));
        }
        for name in fixtures { assert_eq!(fs::read(dir.path().join(name)).unwrap(), name.as_bytes()); }
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), fixtures.len());
    }
    #[test]
    fn health_checks_snapshot_cdg_outside_roots() {
        let dir = tempfile::tempdir().unwrap();
        let cdg = dir.path().join("song.cdg");
        fs::write(&cdg, b"graphics").unwrap();
        let report = check_health(&[], &[Track::from_path(cdg)], &AtomicBool::new(false), |_| {});
        assert_eq!(report.checked, 1);
        assert_eq!(report.issues[0].kind, HealthKind::MissingMp3);
    }
    #[test]
    fn canceled_health_does_not_report_completion() {
        let cancel = AtomicBool::new(true);
        let report = check_health(&[], &[Track::from_path("/not-there.zip".into())], &cancel, |_| {});
        assert!(report.cancelled);
        assert_eq!(report.checked, 0);
        assert!(report.issues.is_empty());
    }
    #[cfg(unix)]
    #[test]
    fn case_sensitive_volume_ambiguous_partner_is_reported() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("song.cdg"), b"cdg").unwrap();
        fs::write(dir.path().join("song.mp3"), b"one").unwrap();
        fs::write(dir.path().join("song.MP3"), b"two").unwrap();
        // On case-insensitive volumes these are the same file, so no ambiguity exists.
        let separate = fs::read_dir(dir.path()).unwrap().count() == 3;
        let roots = [Root { path: dir.path().canonicalize().unwrap(), pattern: Pattern::default() }];
        let report = check_health(&roots, &scan_roots(&roots).tracks, &AtomicBool::new(false), |_| {});
        assert_eq!(report.issues.iter().filter(|i| i.kind == HealthKind::AmbiguousPair).count(), usize::from(separate));
    }
}

pub mod inspect;

pub mod move_plan;

pub mod move_ops;

pub mod metadata;

pub mod edits;

pub mod transform_ops;

pub mod duplicates;
pub mod play;
