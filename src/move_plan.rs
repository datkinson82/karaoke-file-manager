//! Read-only planning for moves and renames. Execution is separate in move_ops.
use crate::{inspect::related_files, move_ops::{self, Identity, OpKind}, parse_filename, Pattern, Track};
use std::{collections::{HashMap, HashSet}, ffi::OsString, fs, path::{Path, PathBuf}};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileState { Ready, AlreadyThere, CrossDrive, Blocked }
impl FileState {
    pub fn label(self) -> &'static str {
        match self {
            Self::Ready => "Ready", Self::AlreadyThere => "No change — skip",
            Self::CrossDrive => "Copy to other drive, verify, then Trash original", Self::Blocked => "Blocked",
        }
    }
}
#[derive(Clone, Debug)]
pub struct PlannedFile { pub source: PathBuf, pub destination: PathBuf, pub state: FileState, pub note: String, pub identity: Option<Identity>, pub via: Option<PathBuf> }
#[derive(Clone, Debug)]
pub struct MoveGroup { pub track: PathBuf, pub files: Vec<PlannedFile>, pub problems: Vec<String> }

/// A filename change for one file. `pair` also renames a loose MP3/CDG partner to the same stem.
#[derive(Clone, Debug, PartialEq)]
pub struct RenameRequest {
    pub path: PathBuf,
    pub new_name: String,
    pub pair: bool,
    /// Fields the new filename is meant to produce, used to warn when it reads back differently.
    pub expected: Option<(String, String, String)>,
    pub pattern: Pattern,
}

/// What was asked for, so execution can re-plan and compare against the reviewed preview.
#[derive(Clone, Debug)]
pub enum Request { Move { tracks: Vec<PathBuf>, destination: PathBuf }, Rename(Vec<RenameRequest>) }

#[derive(Clone, Debug)]
pub struct MovePlan { pub kind: OpKind, pub destination: PathBuf, pub groups: Vec<MoveGroup>, pub errors: Vec<String>, pub request: Request }

impl MovePlan {
    pub fn blocked_groups(&self) -> usize {
        self.groups.iter().filter(|g| !g.problems.is_empty() || g.files.iter().any(|f| f.state == FileState::Blocked)).count()
    }
    pub fn changing_groups(&self) -> usize {
        self.groups.iter().filter(|g| g.problems.is_empty() && !g.files.iter().any(|f| f.state == FileState::Blocked)
            && g.files.iter().any(|f| matches!(f.state, FileState::Ready | FileState::CrossDrive))).count()
    }
}

pub fn replan(request: &Request) -> MovePlan {
    match request {
        Request::Move { tracks, destination } => plan_moves(&tracks.iter().map(|p| Track::from_path(p.clone())).collect::<Vec<_>>(), destination),
        Request::Rename(requests) => plan_renames(requests),
    }
}

fn lower(path: &Path) -> String { path.to_string_lossy().to_lowercase() }

pub fn plan_moves(tracks: &[Track], destination: &Path) -> MovePlan {
    let request = Request::Move { tracks: tracks.iter().map(|t| t.path.clone()).collect(), destination: destination.into() };
    let mut plan = MovePlan { kind: OpKind::Move, destination: destination.into(), groups: Vec::new(), errors: Vec::new(), request };
    let destination = match destination.canonicalize() {
        Ok(path) if path.is_dir() => path,
        Ok(_) => { plan.errors.push("Destination is not a directory.".into()); return plan; },
        Err(error) => { plan.errors.push(format!("Cannot access destination: {error}")); return plan; },
    };
    plan.destination = destination.clone();
    // Conservatively detect case-variant target names even on case-sensitive disks.
    let mut existing: HashMap<String, Vec<PathBuf>> = HashMap::new();
    match fs::read_dir(&destination) {
        Ok(entries) => for entry in entries {
            match entry {
                Ok(entry) => { existing.entry(entry.file_name().to_string_lossy().to_lowercase()).or_default().push(entry.path()); },
                Err(error) => plan.errors.push(format!("Could not inspect destination entry: {error}")),
            }
        },
        Err(error) => { plan.errors.push(format!("Cannot inspect destination: {error}")); return plan; },
    }
    let mut seen = HashSet::new();
    for track in tracks {
        if !seen.insert(track.path.clone()) { continue; }
        let mut group = MoveGroup { track: track.path.clone(), files: Vec::new(), problems: Vec::new() };
        let mut sources = vec![track.path.clone()];
        let ext = track.path.extension().unwrap_or_default().to_string_lossy().to_lowercase();
        if matches!(ext.as_str(), "cdg" | "mp3") {
            match related_files(&track.path) {
                Ok(partners) if partners.len() == 1 => sources.extend(partners),
                Ok(partners) => group.problems.push(format!("Expected one {} partner; found {}. Pair must be reviewed together.", if ext == "cdg" { "MP3" } else { "CDG" }, partners.len())),
                Err(error) => group.problems.push(format!("Cannot inspect pair: {error}")),
            }
        }
        for source in sources {
            let Some(name) = source.file_name() else { group.problems.push("Source has no filename.".into()); continue; };
            let target = destination.join(name);
            let mut file = PlannedFile { source: source.clone(), destination: target.clone(), state: FileState::Ready, note: String::new(), identity: None, via: None };
            match fs::symlink_metadata(&source) {
                Ok(meta) if meta.file_type().is_symlink() => { file.state = FileState::Blocked; file.note = "Source is a symbolic link; review manually.".into(); },
                Ok(meta) if !meta.is_file() => { file.state = FileState::Blocked; file.note = "Source is not a regular file.".into(); },
                Err(error) => { file.state = FileState::Blocked; file.note = format!("Source unavailable: {error}"); },
                Ok(_) => {
                    match move_ops::check_unlocked(&source).and_then(|()| move_ops::identity(&source)) {
                        Ok(value) => file.identity = Some(value),
                        Err(error) => { file.state = FileState::Blocked; file.note = error; }
                    }
                    let same = source.canonicalize().ok().zip(target.canonicalize().ok()).is_some_and(|(a,b)| a == b);
                    if file.state == FileState::Blocked {
                    } else if same {
                        file.state = FileState::AlreadyThere;
                        file.note = "Same source and destination file. Nothing would be moved.".into();
                    } else if existing.contains_key(&name.to_string_lossy().to_lowercase()) {
                        file.state = FileState::Blocked;
                        file.note = "Destination filename exists (including case variants). No overwriting permitted.".into();
                    } else if move_ops::same_volume(&source, &destination).is_err() {
                        file.state = FileState::CrossDrive;
                        file.note = "Different drive: copied, verified byte-for-byte, then the original goes to the Trash.".into();
                    }
                },
            }
            group.files.push(file);
        }
        plan.groups.push(group);
    }
    finish(&mut plan);
    plan
}

/// Cross-checks shared by moves and renames, then block whole tracks/pairs on any problem.
fn finish(plan: &mut MovePlan) {
    let mut targets: HashMap<String, HashSet<PathBuf>> = HashMap::new();
    let mut owners: HashMap<PathBuf, usize> = HashMap::new();
    let mut sources: HashMap<String, PathBuf> = HashMap::new();
    for group in &plan.groups {
        for file in &group.files {
            targets.entry(lower(&file.destination)).or_default().insert(file.source.clone());
            *owners.entry(file.source.clone()).or_default() += 1;
            if file.state != FileState::AlreadyThere { sources.insert(lower(&file.source), file.source.clone()); }
        }
    }
    let renaming = plan.kind == OpKind::Rename;
    for group in &mut plan.groups {
        for file in &mut group.files {
            if file.state == FileState::AlreadyThere { continue; }
            if targets[&lower(&file.destination)].len() > 1 {
                file.state = FileState::Blocked;
                file.note = "Multiple selected files would get the same filename.".into();
            }
            if owners[&file.source] > 1 {
                file.state = FileState::Blocked;
                file.note = "This file is part of more than one selected track; review the selection.".into();
            }
            if renaming && sources.get(&lower(&file.destination)).is_some_and(|other| other != &file.source) {
                file.state = FileState::Blocked;
                file.note = "The new name is currently used by another selected file. Rename these in two steps.".into();
            }
        }
        if !plan.errors.is_empty() { group.problems.push("Destination inspection was incomplete.".into()); }
        if !group.problems.is_empty() || group.files.iter().any(|f| f.state == FileState::Blocked) {
            for file in &mut group.files {
                if matches!(file.state, FileState::Ready | FileState::CrossDrive) { file.state = FileState::Blocked; file.note = "Track/pair blocked because another file or partner has a problem.".into(); }
            }
        }
    }
}

/// Directory listings keyed by lowercase name, cached per folder for big batches.
type Listing = Result<HashMap<String, Vec<OsString>>, String>;
fn listing<'a>(cache: &'a mut HashMap<PathBuf, Listing>, folder: &Path) -> &'a Listing {
    cache.entry(folder.into()).or_insert_with(|| {
        let mut names: HashMap<String, Vec<OsString>> = HashMap::new();
        for entry in fs::read_dir(folder).map_err(|e| e.to_string())? {
            let name = entry.map_err(|e| e.to_string())?.file_name();
            names.entry(name.to_string_lossy().to_lowercase()).or_default().push(name);
        }
        Ok(names)
    })
}

/// Deterministic temporary name for capitalization-only renames, so a re-plan matches the preview.
pub fn case_temp_path(source: &Path) -> PathBuf {
    let mut hash: u64 = 0xcbf29ce484222325;
    for byte in source.as_os_str().as_encoded_bytes() { hash ^= u64::from(*byte); hash = hash.wrapping_mul(0x100000001b3); }
    source.with_file_name(format!(".kfm-renaming-{hash:016x}.tmp"))
}

fn invalid_name(name: &str) -> Option<&'static str> {
    if name.trim().is_empty() { return Some("New filename is empty."); }
    if name.contains(['/', '\0']) || name == "." || name == ".." { return Some("New filename contains characters that are not allowed."); }
    if name.starts_with('.') { return Some("Hidden filenames (starting with '.') are not allowed."); }
    if name.len() > 255 { return Some("New filename is longer than 255 bytes."); }
    None
}

fn plan_rename_file(source: &Path, destination: PathBuf, cache: &mut HashMap<PathBuf, Listing>) -> PlannedFile {
    let mut file = PlannedFile { source: source.into(), destination: destination.clone(), state: FileState::Ready, note: String::new(), identity: None, via: None };
    let block = |file: &mut PlannedFile, note: String| { file.state = FileState::Blocked; file.note = note; };
    match fs::symlink_metadata(source) {
        Ok(meta) if meta.file_type().is_symlink() => { block(&mut file, "Source is a symbolic link; review manually.".into()); return file; },
        Ok(meta) if !meta.is_file() => { block(&mut file, "Source is not a regular file.".into()); return file; },
        Err(error) => { block(&mut file, format!("Source unavailable: {error}")); return file; },
        Ok(_) => (),
    }
    match move_ops::check_unlocked(source).and_then(|()| move_ops::identity(source)) { Ok(value) => file.identity = Some(value), Err(error) => { block(&mut file, error); return file; } }
    if source == destination { file.state = FileState::AlreadyThere; file.note = "Filename unchanged.".into(); return file; }
    let folder = source.parent().unwrap_or(Path::new(""));
    let names = match listing(cache, folder) { Ok(names) => names, Err(error) => { block(&mut file, format!("Cannot inspect folder: {error}")); return file; } };
    let new_name = destination.file_name().unwrap_or_default();
    let own_name = source.file_name().unwrap_or_default();
    let taken = names.get(&new_name.to_string_lossy().to_lowercase()).is_some_and(|found| found.iter().any(|n| n != own_name));
    if taken { block(&mut file, "A file with this name already exists (including case variants). Nothing will be overwritten.".into()); return file; }
    if lower(source) == lower(&destination) {
        let via = case_temp_path(source);
        if names.contains_key(&via.file_name().unwrap_or_default().to_string_lossy().to_lowercase()) { block(&mut file, "A leftover temporary rename file is in this folder; review it first.".into()); return file; }
        file.via = Some(via);
        file.note = "Capitalization-only change; renamed through a temporary name.".into();
    }
    file
}

pub fn plan_renames(requests: &[RenameRequest]) -> MovePlan {
    let mut plan = MovePlan { kind: OpKind::Rename, destination: PathBuf::new(), groups: Vec::new(), errors: Vec::new(), request: Request::Rename(requests.to_vec()) };
    let mut cache = HashMap::new();
    let mut seen = HashSet::new();
    for request in requests {
        if !seen.insert(request.path.clone()) { continue; }
        let mut group = MoveGroup { track: request.path.clone(), files: Vec::new(), problems: Vec::new() };
        if let Some(problem) = invalid_name(&request.new_name) { group.problems.push(problem.into()); plan.groups.push(group); continue; }
        let new_path = request.path.with_file_name(&request.new_name);
        let mut pairs = vec![(request.path.clone(), new_path.clone())];
        let ext = request.path.extension().unwrap_or_default().to_string_lossy().to_lowercase();
        let mut pair_note = None;
        if request.pair && matches!(ext.as_str(), "cdg" | "mp3") {
            match related_files(&request.path) {
                Ok(partners) if partners.len() == 1 => {
                    let partner = partners.into_iter().next().unwrap();
                    let partner_ext = partner.extension().unwrap_or_default().to_string_lossy().into_owned();
                    let stem = new_path.file_stem().unwrap_or_default().to_string_lossy().into_owned();
                    pairs.push((partner.clone(), partner.with_file_name(format!("{stem}.{partner_ext}"))));
                },
                Ok(partners) if partners.is_empty() => pair_note = Some(format!("No {} partner found; only this file is renamed.", if ext == "cdg" { "MP3" } else { "CDG" })),
                Ok(partners) => group.problems.push(format!("Found {} possible partners; the pair must be reviewed manually.", partners.len())),
                Err(error) => group.problems.push(format!("Cannot inspect pair: {error}")),
            }
        }
        for (source, destination) in pairs { group.files.push(plan_rename_file(&source, destination, &mut cache)); }
        if let Some(first) = group.files.first_mut() {
            let mut notes: Vec<String> = [std::mem::take(&mut first.note)].into_iter().filter(|n| !n.is_empty()).collect();
            if let Some(note) = pair_note { notes.push(note); }
            if let Some(expected) = &request.expected {
                if request.pattern == Pattern::FileMetadata {
                    notes.push("This folder reads embedded tags; only the filename changes, tags are not edited.".into());
                } else {
                    let stem = new_path.file_stem().unwrap_or_default().to_string_lossy();
                    let read = parse_filename(&stem, request.pattern);
                    if &read != expected {
                        notes.push(format!("With this folder's layout the new name reads back as disc \"{}\", artist \"{}\", title \"{}\".", read.0, read.1, read.2));
                    }
                }
            }
            first.note = notes.join(" ");
        }
        plan.groups.push(group);
    }
    finish(&mut plan);
    plan
}

/// Make each loose MP3's filename exactly match its CDG's stem with a lowercase ".mp3".
pub struct CasingSummary { pub checked: usize, pub already: usize, pub no_pair: usize, pub ambiguous: usize, pub errors: Vec<String> }
pub fn plan_casing_repair(tracks: &[Track]) -> (MovePlan, CasingSummary) {
    let mut summary = CasingSummary { checked: 0, already: 0, no_pair: 0, ambiguous: 0, errors: Vec::new() };
    let mut requests = Vec::new();
    for track in tracks.iter().filter(|t| t.path.extension().is_some_and(|e| e.eq_ignore_ascii_case("cdg"))) {
        summary.checked += 1;
        match related_files(&track.path) {
            Ok(partners) if partners.len() == 1 => {
                let desired = format!("{}.mp3", track.path.file_stem().unwrap_or_default().to_string_lossy());
                if partners[0].file_name().is_some_and(|n| n.to_string_lossy() == desired) { summary.already += 1; }
                else { requests.push(RenameRequest { path: partners[0].clone(), new_name: desired, pair: false, expected: None, pattern: Pattern::default() }); }
            },
            Ok(partners) if partners.is_empty() => summary.no_pair += 1,
            Ok(_) => summary.ambiguous += 1,
            Err(error) => summary.errors.push(format!("{}: {error}", track.path.display())),
        }
    }
    (plan_renames(&requests), summary)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(target_os = "macos")]
    #[test]
    fn locked_files_are_blocked_before_anything_moves() {
        use std::{ffi::CString, os::unix::ffi::OsStrExt};
        let lock = |p: &Path, flags: u32| { let c = CString::new(p.as_os_str().as_bytes()).unwrap(); assert_eq!(unsafe { libc::chflags(c.as_ptr(), flags) }, 0); };
        let dir = tempfile::tempdir().unwrap(); let dest = dir.path().join("Dupe Moved"); fs::create_dir(&dest).unwrap();
        let cdg = dir.path().join("D1 - A - B.cdg"); let mp3 = dir.path().join("D1 - A - B.mp3");
        fs::write(&cdg, b"g").unwrap(); fs::write(&mp3, b"a").unwrap();
        lock(&cdg, 0x2); // UF_IMMUTABLE: the Finder's Locked
        let moved = plan_moves(&[Track::from_path(mp3.clone())], &dest);
        let note = &moved.groups[0].files.iter().find(|f| f.source == cdg).unwrap().note;
        assert!(note.contains("is locked"), "{note}");
        assert!(moved.groups[0].files.iter().all(|f| f.state == FileState::Blocked), "the unlocked partner waits too");
        let renamed = plan_renames(&[RenameRequest { path: cdg.clone(), new_name: "D1 - A - C.cdg".into(), pair: true, expected: None, pattern: Pattern::default() }]);
        assert!(renamed.groups[0].files.iter().all(|f| f.state == FileState::Blocked));
        lock(&cdg, 0x2 | 0x8000); // also UF_HIDDEN, which Unlock must keep
        assert!(move_ops::is_locked(&cdg));
        move_ops::unlock(&cdg).unwrap();
        assert!(!move_ops::is_locked(&cdg));
        { use std::os::macos::fs::MetadataExt; assert_eq!(fs::symlink_metadata(&cdg).unwrap().st_flags(), 0x8000); }
        move_ops::unlock(&cdg).unwrap(); // already unlocked: nothing to do
        lock(&cdg, 0);
        assert!(plan_moves(&[Track::from_path(mp3)], &dest).groups[0].files.iter().all(|f| f.state == FileState::Ready));
    }
    #[test]
    fn pairs_are_planned_together_without_changes() {
        let dir = tempfile::tempdir().unwrap(); let dest = dir.path().join("dest"); fs::create_dir(&dest).unwrap();
        let cdg = dir.path().join("song.cdg"); let mp3 = dir.path().join("song.MP3");
        fs::write(&cdg,b"graphics").unwrap(); fs::write(&mp3,b"audio").unwrap();
        let plan = plan_moves(&[Track::from_path(cdg.clone())], &dest);
        assert_eq!(plan.groups[0].files.len(), 2);
        assert!(plan.groups[0].files.iter().all(|f| f.state == FileState::Ready));
        assert_eq!(fs::read(cdg).unwrap(),b"graphics"); assert_eq!(fs::read(mp3).unwrap(),b"audio");
        assert_eq!(fs::read_dir(dest).unwrap().count(),0);
    }
    #[test]
    fn same_folder_is_noop_and_pair_conflict_blocks_both() {
        let dir = tempfile::tempdir().unwrap(); let dest = dir.path().join("dest"); fs::create_dir(&dest).unwrap();
        let cdg = dir.path().join("song.cdg"); fs::write(&cdg,b"g").unwrap(); fs::write(cdg.with_extension("mp3"),b"a").unwrap();
        let tracks = [Track::from_path(cdg)];
        assert!(plan_moves(&tracks,dir.path()).groups[0].files.iter().all(|f| f.state == FileState::AlreadyThere));
        fs::write(dest.join("song.mp3"), b"precious").unwrap();
        assert!(plan_moves(&tracks,&dest).groups[0].files.iter().all(|f| f.state == FileState::Blocked));
        assert_eq!(fs::read(dest.join("song.mp3")).unwrap(),b"precious");
    }
    #[test]
    fn missing_partner_and_missing_source_block() {
        let dir = tempfile::tempdir().unwrap(); let dest = dir.path().join("dest"); fs::create_dir(&dest).unwrap();
        let cdg = dir.path().join("song.cdg"); fs::write(&cdg,b"g").unwrap();
        let plan = plan_moves(&[Track::from_path(cdg),Track::from_path(dir.path().join("missing.zip"))],&dest);
        assert!(!plan.groups[0].problems.is_empty());
        assert!(plan.groups.iter().flat_map(|g| &g.files).all(|f| f.state == FileState::Blocked));
    }
    #[test]
    fn selection_collisions_case_variants_and_invalid_destination() {
        let dir = tempfile::tempdir().unwrap(); let dest = dir.path().join("dest"); fs::create_dir(&dest).unwrap();
        let mut tracks=Vec::new();
        for folder in ["a","b"] { let path = dir.path().join(folder); fs::create_dir(&path).unwrap(); let file=path.join("song.zip"); fs::write(&file,b"z").unwrap(); tracks.push(Track::from_path(file)); }
        assert!(plan_moves(&tracks,&dest).groups.iter().flat_map(|g| &g.files).all(|f| f.state == FileState::Blocked));
        fs::write(dest.join("SONG.ZIP"),b"other").unwrap();
        assert_eq!(plan_moves(&tracks[..1],&dest).groups[0].files[0].state,FileState::Blocked);
        assert!(!plan_moves(&tracks,&dest.join("missing")).errors.is_empty());
    }
    #[cfg(unix)]
    #[test]
    fn symbolic_link_source_is_refused() {
        let dir = tempfile::tempdir().unwrap(); let dest=dir.path().join("dest"); fs::create_dir(&dest).unwrap();
        let source=dir.path().join("song.zip");fs::write(&source,b"z").unwrap();
        let alias=dir.path().join("alias.zip");std::os::unix::fs::symlink(&source,&alias).unwrap();
        assert_eq!(plan_moves(&[Track::from_path(alias)],&dest).groups[0].files[0].state,FileState::Blocked);
        assert_eq!(fs::read(source).unwrap(),b"z");
    }
    fn request(path: &Path, name: &str) -> RenameRequest { RenameRequest { path: path.into(), new_name: name.into(), pair: true, expected: None, pattern: Pattern::default() } }
    #[test]
    fn rename_pairs_follow_cdg_and_refuse_existing_names() {
        let dir = tempfile::tempdir().unwrap();
        let cdg = dir.path().join("D1 - A - Old.cdg"); fs::write(&cdg,b"g").unwrap(); fs::write(dir.path().join("D1 - A - Old.MP3"),b"a").unwrap();
        let plan = plan_renames(&[request(&cdg, "D1 - A - New.cdg")]);
        let names: Vec<_> = plan.groups[0].files.iter().map(|f| f.destination.file_name().unwrap().to_string_lossy().into_owned()).collect();
        assert_eq!(names, ["D1 - A - New.cdg", "D1 - A - New.MP3"]);
        assert!(plan.groups[0].files.iter().all(|f| f.state == FileState::Ready));
        // The audit's wrong-audio bug: an unrelated MP3 already has the new name.
        fs::write(dir.path().join("d1 - a - new.mp3"), b"unrelated").unwrap();
        let plan = plan_renames(&[request(&cdg, "D1 - A - New.cdg")]);
        assert!(plan.groups[0].files.iter().all(|f| f.state == FileState::Blocked));
    }
    #[test]
    fn case_only_rename_uses_temp_and_unchanged_is_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let zip = dir.path().join("abba - sos.zip"); fs::write(&zip,b"z").unwrap();
        let plan = plan_renames(&[request(&zip, "ABBA - SOS.zip")]);
        assert_eq!(plan.groups[0].files[0].state, FileState::Ready);
        assert!(plan.groups[0].files[0].via.is_some());
        assert_eq!(plan_renames(&[request(&zip, "abba - sos.zip")]).groups[0].files[0].state, FileState::AlreadyThere);
        assert!(!plan_renames(&[request(&zip, "a/b.zip")]).groups[0].problems.is_empty());
    }
    #[test]
    fn swapping_names_within_selection_is_blocked() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.zip"); let b = dir.path().join("b.zip"); fs::write(&a,b"a").unwrap(); fs::write(&b,b"b").unwrap();
        let plan = plan_renames(&[request(&a,"b.zip"), request(&b,"c.zip")]);
        assert_eq!(plan.groups[0].files[0].state, FileState::Blocked);
    }
    #[test]
    fn casing_repair_targets_only_mismatched_mp3s() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["Good.cdg","Good.mp3","Fix Me.cdg","fix me.MP3","Lonely.cdg"] { fs::write(dir.path().join(name), name).unwrap(); }
        let tracks: Vec<_> = ["Good.cdg","Fix Me.cdg","Lonely.cdg"].iter().map(|n| Track::from_path(dir.path().join(n))).collect();
        let (plan, summary) = plan_casing_repair(&tracks);
        assert_eq!((summary.checked, summary.already, summary.no_pair), (3, 1, 1));
        assert_eq!(plan.groups.len(), 1);
        assert_eq!(plan.groups[0].files[0].destination.file_name().unwrap(), "Fix Me.mp3");
    }
}
