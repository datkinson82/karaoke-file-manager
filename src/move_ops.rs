//! Journalled, same-volume, no-overwrite renames: folder moves and filename changes.
//! This engine never copies or unlinks media; cross-drive work is handed to transform_ops.
use crate::{move_plan::{self, FileState, MovePlan}, transform_ops};
use serde::{Deserialize, Serialize};
use std::{collections::{HashMap, HashSet}, ffi::OsString, fs::{self, File, OpenOptions}, io::{self, Write}, path::{Path, PathBuf}, time::{SystemTime, UNIX_EPOCH}};
type Result<T> = std::result::Result<T, String>;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, Hash)]
pub struct Identity { device: u64, inode: u64, size: u64, modified_secs: i64, modified_nanos: i64 }
#[cfg(unix)]
pub fn identity(path: &Path) -> Result<Identity> {
    use std::os::unix::fs::MetadataExt;
    let meta = fs::symlink_metadata(path).map_err(|e| format!("{}: {e}", path.display()))?;
    if !meta.is_file() || meta.file_type().is_symlink() { return Err(format!("Not a regular, non-symlink file: {}", path.display())); }
    Ok(Identity { device: meta.dev(), inode: meta.ino(), size: meta.len(), modified_secs: meta.mtime(), modified_nanos: meta.mtime_nsec() })
}
#[cfg(not(unix))]
pub fn identity(_: &Path) -> Result<Identity> { Err("File changes are currently enabled only on macOS/Linux; Windows support is not enabled.".into()) }

#[cfg(target_os = "macos")]
const USER_LOCKS: u32 = 0x2 | 0x4; // UF_IMMUTABLE (the Finder's Locked, exFAT read-only), UF_APPEND
#[cfg(target_os = "macos")]
const SYSTEM_LOCKS: u32 = 0x20000 | 0x40000; // SF_IMMUTABLE, SF_APPEND: only an administrator can clear these

/// Whether the Finder has locked this file (or it is read-only on Windows/exFAT,
/// which macOS shows as locked). A locked file can't be renamed, moved or trashed.
pub fn is_locked(path: &Path) -> bool {
    #[cfg(target_os = "macos")] {
        use std::os::macos::fs::MetadataExt;
        return fs::symlink_metadata(path).is_ok_and(|m| m.st_flags() & (USER_LOCKS | SYSTEM_LOCKS) != 0);
    }
    #[allow(unreachable_code)] { let _ = path; false }
}

pub fn check_unlocked(path: &Path) -> Result<()> {
    if is_locked(path) {
        return Err(format!("{} is locked. Use Unlock above, or untick Locked in the Finder's Get Info.", path.file_name().unwrap_or_default().to_string_lossy()));
    }
    Ok(())
}

/// Clear the lock the Finder's Get Info "Locked" sets, leaving every other flag
/// and the file's contents and dates alone. Symbolic links are never followed.
pub fn unlock(path: &Path) -> Result<()> {
    #[cfg(target_os = "macos")] {
        use std::{ffi::CString, os::{macos::fs::MetadataExt, unix::ffi::OsStrExt}};
        let meta = fs::symlink_metadata(path).map_err(|e| format!("{}: {e}", path.display()))?;
        if !meta.is_file() { return Err(format!("{} is not a regular file.", path.display())); }
        let flags = meta.st_flags();
        if flags & SYSTEM_LOCKS != 0 { return Err(format!("{} is locked by the system; only an administrator can unlock it.", path.display())); }
        if flags & USER_LOCKS == 0 { return Ok(()); }
        let c = CString::new(path.as_os_str().as_bytes()).map_err(|e| e.to_string())?;
        if unsafe { libc::lchflags(c.as_ptr(), flags & !USER_LOCKS) } != 0 {
            return Err(format!("Could not unlock {}: {}", path.display(), io::Error::last_os_error()));
        }
        return Ok(());
    }
    #[allow(unreachable_code)] Err(format!("Unlocking isn't supported here: {}", path.display()))
}

pub fn same_volume(source: &Path, destination_folder: &Path) -> Result<()> {
    #[cfg(unix)] {
        use std::os::unix::fs::MetadataExt;
        let source = fs::metadata(source).map_err(|e| e.to_string())?;
        let dest = fs::metadata(destination_folder).map_err(|e| e.to_string())?;
        if source.dev() != dest.dev() { return Err("Cross-drive rename is not possible. Choose a folder on the same filesystem.".into()); }
        Ok(())
    }
    #[cfg(not(unix))] { let _ = (source,destination_folder); Err("File changes are not enabled on this platform yet.".into()) }
}

/// OS-enforced no-replace, including a target created after preflight.
pub(crate) fn rename_exclusive(source: &Path, destination: &Path) -> Result<()> {
    #[cfg(any(target_os = "macos", target_os = "linux"))] {
        use std::{ffi::CString, os::unix::ffi::OsStrExt};
        let source_c = CString::new(source.as_os_str().as_bytes()).map_err(|e| e.to_string())?;
        let dest_c = CString::new(destination.as_os_str().as_bytes()).map_err(|e| e.to_string())?;
        #[cfg(target_os = "macos")]
        // SAFETY: both C strings are valid for the duration of the system call.
        let result = unsafe { libc::renamex_np(source_c.as_ptr(), dest_c.as_ptr(), libc::RENAME_EXCL) };
        #[cfg(target_os = "linux")]
        // SAFETY: both C strings are valid; no-replace has no destructive fallback.
        let result = unsafe { libc::renameat2(libc::AT_FDCWD, source_c.as_ptr(), libc::AT_FDCWD, dest_c.as_ptr(), libc::RENAME_NOREPLACE) };
        if result != 0 {
            let error = io::Error::last_os_error();
            // exFAT, FAT and some network drives don't offer the no-replace rename.
            if matches!(error.raw_os_error(), Some(libc::ENOTSUP) | Some(libc::EINVAL)) { return rename_over_reservation(source, destination); }
            return Err(format!("Could not rename {} to {}: {error}", source.display(), destination.display()));
        }
        Ok(())
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))] { let _ = (source,destination); Err("No-overwrite renames are not implemented for this platform.".into()) }
}

/// No-replace rename for drives without an OS no-replace rename (exFAT, FAT):
/// first claim the new name with an exclusive create, which fails if any file
/// already has it (on exFAT, in any capitalization), then rename onto that
/// empty placeholder. Only the app's own placeholder can be replaced. If the
/// rename fails, the placeholder is removed again.
#[cfg(unix)]
fn rename_over_reservation(source: &Path, destination: &Path) -> Result<()> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let fail = |what: &str, e: io::Error| format!("Could not rename {} to {}: {what}: {e}", source.display(), destination.display());
    fs::symlink_metadata(source).map_err(|e| fail("source", e))?;
    let reservation = fs::OpenOptions::new().write(true).create_new(true).custom_flags(libc::O_NOFOLLOW).open(destination)
        .map_err(|e| fail("the new name is taken or can't be created", e))?;
    let reserved = reservation.metadata().map_err(|e| fail("placeholder", e))?;
    drop(reservation);
    let ours = || fs::symlink_metadata(destination).is_ok_and(|m| m.is_file() && m.len() == 0 && m.dev() == reserved.dev() && m.ino() == reserved.ino());
    if !ours() { return Err(fail("placeholder", io::Error::other("changed by something else; nothing was renamed"))); }
    if let Err(e) = fs::rename(source, destination) {
        if ours() { let _ = fs::remove_file(destination); }
        return Err(fail("rename", e));
    }
    Ok(())
}
#[cfg(not(unix))]
fn rename_over_reservation(_: &Path, _: &Path) -> Result<()> { Err("No-overwrite renames are not implemented for this platform.".into()) }

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub enum OpKind { #[default] Move, Rename }
impl OpKind { pub fn label(self) -> &'static str { match self { Self::Move => "Move", Self::Rename => "Rename" } } }

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct JournalFile {
    pub source: PathBuf, pub destination: PathBuf, pub identity: Identity,
    /// Temporary name used for capitalization-only renames on case-insensitive disks.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub via: Option<PathBuf>,
}
impl JournalFile {
    fn case_only(&self) -> bool { self.source != self.destination && self.source.to_string_lossy().to_lowercase() == self.destination.to_string_lossy().to_lowercase() }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Header { pub version: u32, pub created: u64, #[serde(default)] pub kind: OpKind, pub files: Vec<JournalFile> }
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum State { Prepared, Moving, Completed, Undoing, RollingBack, RolledBack, Undone, Recovered, NeedsRecovery, CompletedWithLeftovers }
impl State {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Prepared => "Prepared — recovery needed", Self::Moving => "Interrupted — recovery needed", Self::Completed => "Completed",
            Self::Undoing => "Interrupted undo — recovery needed", Self::RollingBack => "Interrupted rollback — recovery needed",
            Self::RolledBack => "Failed and rolled back", Self::Undone => "Undone", Self::Recovered => "Recovered",
            Self::NeedsRecovery => "Needs recovery",
            Self::CompletedWithLeftovers => "Completed — some originals could not go to the Trash (both copies kept)",
        }
    }
    pub fn pending(&self) -> bool { matches!(self, Self::Prepared | Self::Moving | Self::Undoing | Self::RollingBack | Self::NeedsRecovery) }
}
#[derive(Serialize, Deserialize)]
enum Event { Header(Header), State(State), Intent { index: usize, forward: bool }, Done { index: usize, forward: bool } }
#[derive(Clone, Debug)]
pub struct Record { pub path: PathBuf, pub header: Header, pub state: State, pub warning: Option<String> }
#[derive(Default)]
pub struct History { pub records: Vec<Record>, pub errors: Vec<String> }
pub struct Outcome { pub record: Option<Record>, pub message: String }

struct Journal { file: File, record: Record, writable: bool }
impl Journal {
    fn append(&mut self, event: &Event) -> Result<()> {
        if !self.writable { return Err("Journal writing already failed; preserve the operation for recovery.".into()); }
        let mut bytes = serde_json::to_vec(event).map_err(|e| e.to_string())?;
        bytes.push(b'\n');
        if let Err(error) = self.file.write_all(&bytes).and_then(|_| self.file.sync_all()) {
            self.writable = false;
            return Err(format!("Could not save operation journal: {error}"));
        }
        if let Event::State(state) = event { self.record.state = state.clone(); }
        Ok(())
    }
    fn state(&mut self, state: State) -> Result<()> { self.append(&Event::State(state)) }
}
pub(crate) fn sync_folder(path: &Path) -> Result<()> { File::open(path).and_then(|f| f.sync_all()).map_err(|e| format!("Could not flush folder {}: {e}", path.display())) }

/// A process-scoped OS lock; a crash releases it without deleting any file.
pub(crate) struct Lock { _file: File }
pub(crate) fn lock(folder: &Path) -> Result<Lock> {
    fs::create_dir_all(folder).map_err(|e| format!("Cannot create journal folder: {e}"))?;
    let file = OpenOptions::new().read(true).write(true).create(true).truncate(false).open(folder.join("operations.lock")).map_err(|e| e.to_string())?;
    #[cfg(unix)] {
        use std::os::fd::AsRawFd;
        // SAFETY: file owns this descriptor; flock does not retain pointers.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 { return Err("Another file operation is running. Try again when it finishes.".into()); }
    }
    #[cfg(not(unix))] { return Err("File changes are not enabled on this platform yet.".into()); }
    Ok(Lock { _file: file })
}

/// Split a journal into complete lines; a torn last line marks the record for recovery.
pub(crate) fn journal_lines(bytes: &[u8]) -> (Vec<&[u8]>, bool) {
    let mut lines = Vec::new();
    let mut last = 0;
    for end in bytes.iter().enumerate().filter_map(|(i,b)| (*b == b'\n').then_some(i)) { lines.push(&bytes[last..end]); last = end + 1; }
    (lines, last != bytes.len())
}

fn load_record(path: &Path) -> Result<Record> {
    let bytes = fs::read(path).map_err(|e| e.to_string())?;
    let mut header = None;
    let mut state = State::Prepared;
    let mut warning = None;
    let (lines, torn) = journal_lines(&bytes);
    for line in lines {
        let event: Event = serde_json::from_slice(line).map_err(|e| format!("{} has an invalid journal record: {e}", path.display()))?;
        match event {
            Event::Header(value) if header.is_none() => header = Some(value),
            Event::Header(_) => return Err("Journal has duplicate headers.".into()),
            Event::State(value) => state = value,
            _ => (),
        }
    }
    if torn { state = State::NeedsRecovery; warning = Some("Last journal write was interrupted. Review/recover this operation.".into()); }
    let header: Header = header.ok_or("Journal header is incomplete. No automatic file changes are allowed.")?;
    if header.version != 1 { return Err("Unsupported journal version.".into()); }
    let mut sources = HashSet::new();
    let mut destinations = HashSet::new();
    for file in &header.files {
        let shape_ok = match header.kind {
            OpKind::Move => file.source.file_name() == file.destination.file_name(),
            OpKind::Rename => file.source.parent() == file.destination.parent() && file.source.file_name() != file.destination.file_name(),
        };
        let via_ok = match &file.via { Some(via) => via.parent() == file.source.parent() && destinations.insert(via.clone()), None => !file.case_only() };
        if !file.source.is_absolute() || !file.destination.is_absolute() || file.source == file.destination || !shape_ok || !via_ok
            || !sources.insert(file.source.clone()) || !destinations.insert(file.destination.clone()) {
            return Err("Invalid or overlapping paths in journal; manual review required.".into());
        }
    }
    Ok(Record { path: path.into(), header, state, warning })
}
fn history_unlocked(folder: &Path) -> History {
    let mut result = History::default();
    let entries = match fs::read_dir(folder) { Ok(entries) => entries, Err(e) if e.kind() == io::ErrorKind::NotFound => return result, Err(e) => { result.errors.push(e.to_string()); return result; } };
    for entry in entries {
        match entry {
            Ok(entry) if entry.path().extension().is_some_and(|e| e == "jsonl") => match load_record(&entry.path()) {
                Ok(record) => result.records.push(record), Err(e) => result.errors.push(format!("{}: {e}", entry.path().display())),
            },
            Ok(_) => (), Err(e) => result.errors.push(e.to_string()),
        }
    }
    result.records.sort_by(|a,b| b.path.cmp(&a.path));
    result
}
pub fn history(folder: &Path) -> History {
    if !folder.exists() { return History::default(); }
    match lock(folder) { Ok(_lock) => history_unlocked(folder), Err(error) => History { records: vec![], errors: vec![error] } }
}
/// New operations of any kind wait until earlier interrupted ones are reviewed.
pub(crate) fn ensure_no_pending(folder: &Path) -> Result<()> {
    let moves = history_unlocked(folder);
    let transforms = transform_ops::history_unlocked(folder);
    if !moves.errors.is_empty() || moves.records.iter().any(|r| r.state.pending())
        || !transforms.errors.is_empty() || transforms.records.iter().any(|r| r.state.pending()) {
        return Err("An earlier operation needs review/recovery. Open History before starting another change.".into());
    }
    Ok(())
}
fn create_journal(folder: &Path, kind: OpKind, files: Vec<JournalFile>) -> Result<Journal> {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map_err(|e| e.to_string())?;
    let header = Header { version: 1, created: now.as_secs(), kind, files };
    for suffix in 0..100 {
        let path = folder.join(format!("move-{}-{}-{suffix}.jsonl", now.as_nanos(), std::process::id()));
        match OpenOptions::new().write(true).append(true).create_new(true).open(&path) {
            Ok(file) => {
                let mut journal = Journal { file, record: Record { path, header: header.clone(), state: State::Prepared, warning: None }, writable: true };
                journal.append(&Event::Header(header))?;
                sync_folder(folder)?;
                return Ok(journal);
            },
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => (), Err(e) => return Err(e.to_string()),
        }
    }
    Err("Could not allocate a unique operation journal.".into())
}

/// True only when a directory entry with exactly this spelling exists. Needed on
/// case-insensitive disks, where "song.mp3" and "Song.mp3" resolve to the same file.
fn exists_exact(path: &Path) -> bool {
    let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else { return false };
    fs::read_dir(parent).map(|entries| entries.filter_map(|e| e.ok()).any(|e| e.file_name() == name)).unwrap_or(false)
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Location { Source, Destination, Via }
fn path_at(file: &JournalFile, at: Location) -> &Path {
    match at { Location::Source => &file.source, Location::Destination => &file.destination, Location::Via => file.via.as_deref().unwrap_or(&file.source) }
}
fn location(file: &JournalFile) -> Result<Location> {
    let exact = file.case_only();
    let at = |path: &Path| identity(path).ok().as_ref() == Some(&file.identity) && (!exact || exists_exact(path));
    let via = file.via.as_deref().is_some_and(|p| identity(p).ok().as_ref() == Some(&file.identity));
    match (at(&file.source), at(&file.destination), via) {
        (true,false,false) => Ok(Location::Source), (false,true,false) => Ok(Location::Destination), (false,false,true) => Ok(Location::Via),
        _ => Err(format!("Cannot uniquely identify the original file at any recorded path: {}. It may be changed, missing, or the drive may be offline. No automatic changes made to this file.", file.source.display())),
    }
}
/// Refuse a target whose name is taken (ignoring case). `except` is the file's own current name.
fn target_clear_except(path: &Path, except: Option<&std::ffi::OsStr>) -> Result<()> {
    let name = path.file_name().ok_or("Missing filename")?.to_string_lossy().to_lowercase();
    for entry in fs::read_dir(path.parent().ok_or("Missing folder")?).map_err(|e| e.to_string())? {
        let entry = entry.map_err(|e| e.to_string())?;
        if entry.file_name().to_string_lossy().to_lowercase() == name && Some(entry.file_name().as_os_str()) != except {
            return Err(format!("Target exists (or differs only in case): {}. Nothing will be overwritten.", path.display()));
        }
    }
    Ok(())
}
fn target_clear(path: &Path) -> Result<()> { target_clear_except(path, None) }
/// Preflight a return/forward trip, allowing the file's own name for case-only renames.
fn trip_clear(file: &JournalFile, from: Location, to: Location) -> Result<()> {
    let target = path_at(file, to);
    let except = if file.case_only() && from != Location::Via { path_at(file, from).file_name() } else { None };
    target_clear_except(target, except)?;
    same_volume(path_at(file, from), target.parent().ok_or("Missing folder")?)
}

/// Move one recorded file from wherever it verifiably is to `to`, via its temp name if any.
fn relocate(journal: &mut Journal, index: usize, to: Location, renamer: &mut impl FnMut(&Path,&Path)->Result<()>) -> Result<()> {
    let file = journal.record.header.files[index].clone();
    let current = location(&file)?;
    if current == to { return Ok(()); }
    let mut hops = Vec::new();
    if let Some(via) = &file.via { if current != Location::Via { hops.push(via.clone()); } }
    hops.push(path_at(&file, to).to_path_buf());
    let mut from = path_at(&file, current).to_path_buf();
    same_volume(&from, hops.last().and_then(|p| p.parent()).ok_or("No destination folder")?)?;
    journal.append(&Event::Intent { index, forward: to == Location::Destination })?;
    for hop in hops {
        target_clear(&hop)?;
        renamer(&from, &hop)?;
        // Verify identity after rename. Never remove an unexpected file.
        if identity(&hop)? != file.identity { return Err(format!("Identity changed during rename: {}. Recovery required.", hop.display())); }
        sync_folder(from.parent().ok_or("No source folder")?)?;
        sync_folder(hop.parent().ok_or("No destination folder")?)?;
        from = hop;
    }
    journal.append(&Event::Done { index, forward: to == Location::Destination })
}
#[cfg(test)]
fn move_one(journal: &mut Journal, index: usize, forward: bool, renamer: &mut impl FnMut(&Path,&Path)->Result<()>) -> Result<()> {
    relocate(journal, index, if forward { Location::Destination } else { Location::Source }, renamer)
}

/// Query actual locations; journal state alone is never assumed to prove a move.
pub fn mappings(record: &Record) -> Vec<(PathBuf,PathBuf)> {
    record.header.files.iter().filter_map(|file| location(file).ok().map(|where_is|
        (file.source.clone(), if where_is == Location::Destination { file.destination.clone() } else { file.source.clone() }))).collect()
}
fn restore_originals(journal: &mut Journal, renamer: &mut impl FnMut(&Path,&Path)->Result<()>) -> Result<()> {
    // Preflight the whole batch before moving any member back.
    for file in &journal.record.header.files {
        let at = location(file)?;
        if at != Location::Source { trip_clear(file, at, Location::Source)?; }
    }
    for index in (0..journal.record.header.files.len()).rev() { relocate(journal, index, Location::Source, renamer)?; }
    Ok(())
}

/// Execute a reviewed plan: same-drive files by journalled rename, then any cross-drive
/// files by verified copy (transform_ops). Re-plans first and refuses any difference.
pub fn apply(plan: &MovePlan, folder: &Path) -> Result<Outcome> { apply_with(plan, folder, &mut rename_exclusive, &mut transform_ops::trash_file) }
#[cfg(test)]
pub fn execute(plan: &MovePlan, folder: &Path) -> Result<Outcome> { apply(plan, folder) }
#[cfg(test)]
fn execute_with(plan: &MovePlan, folder: &Path, renamer: &mut impl FnMut(&Path,&Path)->Result<()>) -> Result<Outcome> {
    apply_with(plan, folder, renamer, &mut |_| Err("Trash is disabled in this test.".into()))
}
pub(crate) fn apply_with(plan: &MovePlan, folder: &Path, renamer: &mut impl FnMut(&Path,&Path)->Result<()>, trasher: &mut impl FnMut(&Path)->Result<()>) -> Result<Outcome> {
    let lock = lock(folder)?;
    ensure_no_pending(folder)?;
    if !plan.errors.is_empty() || plan.groups.iter().any(|g| !g.problems.is_empty() || g.files.is_empty() || g.files.iter().any(|f| f.state == FileState::Blocked)) { return Err("Preview has blocked tracks. Fix the selection or destination and preview again.".into()); }
    let fresh = move_plan::replan(&plan.request);
    if !fresh.errors.is_empty() || fresh.groups.len() != plan.groups.len() { return Err("Selection changed; preview again.".into()); }
    let mut files = Vec::new();
    let mut copies = Vec::new();
    for (old,new) in plan.groups.iter().zip(&fresh.groups) {
        if !new.problems.is_empty() || old.files.len() != new.files.len() || old.track != new.track { return Err("Pair changed; preview again.".into()); }
        let mut copy = transform_ops::Group { track: new.track.clone(), new_track: PathBuf::new(), inputs: Vec::new(), outputs: Vec::new(), entries: Vec::new(), renames: Vec::new() };
        for (a,b) in old.files.iter().zip(&new.files) {
            if a.source != b.source || a.destination != b.destination || a.state != b.state || a.identity != b.identity || a.via != b.via { return Err("Files or destination changed since preview. Nothing changed; preview again.".into()); }
            if b.state == FileState::Blocked { return Err("Conflicting destination; preview again.".into()); }
            if matches!(b.state, FileState::Ready | FileState::CrossDrive) {
                let current = identity(&b.source)?;
                if Some(&current) != b.identity.as_ref() { return Err("Source changed since preview.".into()); }
                let except = if b.via.is_some() { b.source.file_name() } else { None };
                target_clear_except(&b.destination, except)?;
            }
            match b.state {
                FileState::Ready => {
                    same_volume(&b.source, b.destination.parent().ok_or("No destination folder")?)?;
                    files.push(JournalFile { source: b.source.clone(), destination: b.destination.clone(), identity: b.identity.clone().unwrap(), via: b.via.clone() });
                },
                FileState::CrossDrive => {
                    if b.source == new.track { copy.new_track = b.destination.clone(); }
                    copy.inputs.push(transform_ops::Input { path: b.source.clone(), identity: b.identity.clone().unwrap() });
                    copy.outputs.push(b.destination.clone());
                },
                _ => (),
            }
        }
        if !copy.inputs.is_empty() {
            if copy.inputs.len() != new.files.len() { return Err("A pair is split across drives; review it manually.".into()); }
            copies.push(copy);
        }
    }
    if files.is_empty() && copies.is_empty() {
        return Err(if plan.kind == OpKind::Move { "All selected files are already in this folder. Nothing moved.".into() } else { "Nothing to rename; all names are unchanged.".into() });
    }
    let mut record = None;
    let mut messages = Vec::new();
    if !files.is_empty() {
        let outcome = run_journal(folder, plan.kind, files, renamer)?;
        let completed = outcome.record.as_ref().is_some_and(|r| r.state == State::Completed);
        messages.push(outcome.message);
        record = outcome.record;
        if !completed { return Ok(Outcome { record, message: messages.join(" ") }); }
    }
    if !copies.is_empty() { messages.push(transform_ops::run_locked(&lock, folder, transform_ops::Method::Copy, copies, renamer, trasher)?); }
    Ok(Outcome { record, message: messages.join(" ") })
}
fn run_journal(folder: &Path, kind: OpKind, files: Vec<JournalFile>, renamer: &mut impl FnMut(&Path,&Path)->Result<()>) -> Result<Outcome> {
    let mut journal = create_journal(folder, kind, files)?;
    journal.state(State::Moving)?;
    let operation = (|| { for index in 0..journal.record.header.files.len() { relocate(&mut journal,index,Location::Destination,renamer)?; } Ok::<_,String>(()) })();
    let label = kind.label();
    let message = match operation {
        Ok(()) => match journal.state(State::Completed) { Ok(()) => format!("{label} completed. Undo is available in History."), Err(error) => { journal.record.state = State::NeedsRecovery; format!("Files changed, but completion could not be journalled: {error}. Review History.") } },
        Err(error) => {
            let rollback = journal.state(State::RollingBack).and_then(|_| restore_originals(&mut journal,renamer)).and_then(|_| journal.state(State::RolledBack));
            match rollback {
                Ok(()) => format!("{label} stopped: {error}. All files restored to their original names and folders."),
                Err(recovery) => { let _ = journal.state(State::NeedsRecovery); journal.record.state = State::NeedsRecovery; format!("{label} stopped: {error}. Automatic rollback could not finish: {recovery}. Files were not overwritten or deleted. Use History to review/recover.") },
            }
        },
    };
    Ok(Outcome { record: Some(journal.record), message })
}

/// Undo/recovery always restores original paths and never overwrites a target.
pub fn recover(path: &Path, folder: &Path) -> Result<Outcome> { recover_with(path,folder,&mut rename_exclusive) }
fn recover_with(path: &Path, folder: &Path, renamer: &mut impl FnMut(&Path,&Path)->Result<()>) -> Result<Outcome> {
    let _lock = lock(folder)?;
    if path.parent().and_then(|p| p.canonicalize().ok()) != folder.canonicalize().ok() { return Err("Journal must be inside the app's operation folder.".into()); }
    let record = load_record(path)?;
    let completed = record.state == State::Completed;
    if !record.state.pending() && !completed { return Err("This operation is already undone or restored.".into()); }
    for file in &record.header.files {
        let at = location(file)?;
        if at != Location::Source { trip_clear(file, at, Location::Source)?; }
    }
    let file = OpenOptions::new().append(true).open(path).map_err(|e| e.to_string())?;
    let mut journal = Journal { file, record, writable: true };
    if journal.record.warning.is_some() {
        repair_torn_tail(path, folder, &journal.file)?;
        journal.record.warning = None;
        journal.state(State::NeedsRecovery)?;
    }
    journal.state(State::Undoing)?;
    let restore = restore_originals(&mut journal,renamer);
    let message = match restore {
        Ok(()) => { journal.state(if completed { State::Undone } else { State::Recovered })?; "All recorded files restored to their original names and folders.".into() },
        Err(error) => {
            // For ordinary Undo, try to put the whole batch back at its previous
            // destination if an intermediate rename failed. Recovery stays explicit.
            let reset = if completed { (|| {
                journal.state(State::RollingBack)?;
                for index in 0..journal.record.header.files.len() { relocate(&mut journal,index,Location::Destination,renamer)?; }
                journal.state(State::Completed)
            })() } else { Err("Recovery remains incomplete.".into()) };
            if reset.is_ok() { format!("Undo stopped: {error}. The change was left intact; all recorded files are back at their new names/locations.") }
            else { let _ = journal.state(State::NeedsRecovery); journal.record.state = State::NeedsRecovery; format!("Restore stopped: {error}. Some files may be at each location. Nothing was overwritten; review this operation in History.") }
        },
    };
    Ok(Outcome { record: Some(journal.record), message })
}

/// Preserve the entire damaged log before cutting only its incomplete last line.
/// This changes app-owned journal metadata, never karaoke media contents.
pub(crate) fn repair_torn_tail(path: &Path, folder: &Path, file: &File) -> Result<()> {
    let bytes = fs::read(path).map_err(|e| e.to_string())?;
    let cut = bytes.iter().rposition(|b| *b == b'\n').map(|i| i+1).ok_or("No complete journal header")?;
    let stamp = SystemTime::now().duration_since(UNIX_EPOCH).map_err(|e| e.to_string())?.as_nanos();
    let backup = path.with_extension(format!("torn-{stamp}.backup"));
    let mut saved = OpenOptions::new().write(true).create_new(true).open(&backup).map_err(|e| e.to_string())?;
    saved.write_all(&bytes).and_then(|_|saved.sync_all()).map_err(|e| e.to_string())?;
    sync_folder(folder)?;
    file.set_len(cut as u64).and_then(|_|file.sync_all()).map_err(|e|e.to_string())
}

/// Resolve journal chains after restart by verified file identity. Only absent
/// indexed paths are redirected; an unrelated file now at an old path is left alone.
pub fn observed_mappings(records: &[Record]) -> Vec<(PathBuf,PathBuf)> {
    let mut paths: HashMap<Identity,HashSet<PathBuf>> = HashMap::new();
    for record in records {
        for file in &record.header.files {
            let set = paths.entry(file.identity.clone()).or_default();
            set.insert(file.source.clone()); set.insert(file.destination.clone());
        }
    }
    // Exact-spelling directory listings, so case-only renames resolve on case-insensitive disks.
    let mut listings: HashMap<PathBuf, HashSet<OsString>> = HashMap::new();
    let mut spelled = |path: &Path| -> bool {
        let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else { return false };
        listings.entry(parent.into()).or_insert_with(|| fs::read_dir(parent).map(|es| es.filter_map(|e| e.ok()).map(|e| e.file_name()).collect()).unwrap_or_default()).contains(name)
    };
    let mut candidates: HashMap<PathBuf,HashSet<PathBuf>> = HashMap::new();
    for (expected, known) in paths {
        let matches: Vec<_> = known.iter().filter(|p| identity(p).ok().as_ref() == Some(&expected) && spelled(p)).collect();
        if matches.len() != 1 { continue; }
        for old in &known {
            if old != matches[0] && !spelled(old) {
                candidates.entry(old.clone()).or_default().insert(matches[0].clone());
            }
        }
    }
    candidates.into_iter().filter_map(|(old,mut targets)| if targets.len() == 1 { Some((old,targets.drain().next().unwrap())) } else { None }).collect()
}

/// Everything the UI needs after an operation or at startup.
pub struct Snapshot { pub moves: History, pub transforms: transform_ops::History, pub mappings: Vec<(PathBuf, PathBuf)> }
pub fn snapshot(folder: &Path) -> Snapshot {
    let empty = || Snapshot { moves: History::default(), transforms: transform_ops::History::default(), mappings: Vec::new() };
    if !folder.exists() { return empty(); }
    let _lock = match lock(folder) { Ok(lock) => lock, Err(error) => { let mut s = empty(); s.moves.errors.push(error); return s; } };
    let moves = history_unlocked(folder);
    let transforms = transform_ops::history_unlocked(folder);
    let renamed: HashMap<_,_> = observed_mappings(&moves.records).into_iter().collect();
    // Conversions/copies map an old track to its new file; later renames/moves of that file chain on.
    let mut mappings: HashMap<PathBuf, PathBuf> = renamed.clone();
    for (old, new) in transform_ops::mappings(&transforms.records) {
        let mut target = new;
        for _ in 0..64 { match renamed.get(&target) { Some(next) => target = next.clone(), None => break } }
        mappings.insert(old, target);
    }
    Snapshot { moves, transforms, mappings: mappings.into_iter().collect() }
}

pub fn default_journal_folder() -> Option<PathBuf> {
    #[cfg(target_os = "macos")]
    { std::env::var_os("HOME").map(|p| PathBuf::from(p).join("Library/Application Support/KaraokeFileManagerRust/move-journals")) }
    #[cfg(target_os = "windows")]
    { std::env::var_os("LOCALAPPDATA").map(|p| PathBuf::from(p).join("KaraokeFileManagerRust/move-journals")) }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    { std::env::var_os("XDG_DATA_HOME").map(PathBuf::from).or_else(|| std::env::var_os("HOME").map(|p| PathBuf::from(p).join(".local/share"))).map(|p| p.join("karaoke-file-manager/move-journals")) }
}

#[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
mod tests {
    use super::*;
    use crate::Track;
    struct Fixture { _dir: tempfile::TempDir, source: PathBuf, dest: PathBuf, journals: PathBuf }
    impl Fixture {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let source=dir.path().join("source"); let dest=dir.path().join("dest"); let journals=dir.path().join("journals");
            fs::create_dir(&source).unwrap();fs::create_dir(&dest).unwrap();
            fs::write(source.join("song.cdg"),b"graphics").unwrap();fs::write(source.join("song.MP3"),b"audio").unwrap();
            Self { _dir: dir, source,dest,journals }
        }
        fn plan(&self) -> MovePlan { move_plan::plan_moves(&[Track::from_path(self.source.join("song.cdg"))],&self.dest) }
        fn source_intact(&self) { assert_eq!(fs::read(self.source.join("song.cdg")).unwrap(),b"graphics");assert_eq!(fs::read(self.source.join("song.MP3")).unwrap(),b"audio"); }
        fn dest_intact(&self) { assert_eq!(fs::read(self.dest.join("song.cdg")).unwrap(),b"graphics");assert_eq!(fs::read(self.dest.join("song.MP3")).unwrap(),b"audio"); }
        fn prepared(&self) -> Journal {
            let _lock=lock(&self.journals).unwrap();
            let files=self.plan().groups.into_iter().flat_map(|g|g.files).map(|f|JournalFile { identity:f.identity.unwrap(),source:f.source,destination:f.destination,via:None }).collect();
            create_journal(&self.journals,OpKind::Move,files).unwrap()
        }
    }
    #[test]
    fn pair_move_and_undo_preserve_contents_and_record_history() {
        let f=Fixture::new(); let outcome=execute(&f.plan(),&f.journals).unwrap();
        assert_eq!(outcome.record.as_ref().unwrap().state,State::Completed);f.dest_intact();
        assert_eq!(fs::read_dir(&f.source).unwrap().count(),0);
        assert_eq!(observed_mappings(&history(&f.journals).records).len(),2);
        let restored=recover(&outcome.record.as_ref().unwrap().path,&f.journals).unwrap();
        assert_eq!(restored.record.as_ref().unwrap().state,State::Undone);f.source_intact();
        assert_eq!(fs::read_dir(&f.dest).unwrap().count(),0);
        assert_eq!(history(&f.journals).records[0].state,State::Undone);
    }
    #[test]
    fn second_pair_member_failure_rolls_entire_batch_back() {
        let f=Fixture::new();let mut calls=0;
        let outcome=execute_with(&f.plan(),&f.journals,&mut |a,b| {calls+=1;if calls==2 {Err("injected failure".into())}else{rename_exclusive(a,b)}}).unwrap();
        assert_eq!(outcome.record.as_ref().unwrap().state,State::RolledBack);f.source_intact();
        assert_eq!(fs::read_dir(&f.dest).unwrap().count(),0);
    }
    #[test]
    fn target_created_at_commit_is_not_overwritten_and_first_member_rolls_back() {
        let f=Fixture::new();let mut calls=0;
        let outcome=execute_with(&f.plan(),&f.journals,&mut |a,b| {calls+=1;if calls==2 {fs::write(b,b"precious").unwrap();} rename_exclusive(a,b)}).unwrap();
        assert_eq!(outcome.record.as_ref().unwrap().state,State::RolledBack);f.source_intact();
        assert_eq!(fs::read(f.dest.join("song.MP3")).unwrap(),b"precious");
    }
    #[test]
    fn failed_rollback_remains_recoverable_and_blocks_new_operations() {
        let f=Fixture::new();let mut calls=0;
        let outcome=execute_with(&f.plan(),&f.journals,&mut |a,b| {calls+=1;if calls==2 || calls==3 {Err("injected move and rollback failures".into())}else{rename_exclusive(a,b)}}).unwrap();
        assert_eq!(outcome.record.as_ref().unwrap().state,State::NeedsRecovery);
        assert!(execute(&f.plan(),&f.journals).is_err());
        let result=recover(&outcome.record.as_ref().unwrap().path,&f.journals).unwrap();
        assert_eq!(result.record.as_ref().unwrap().state,State::Recovered);f.source_intact();
    }
    #[test]
    fn interrupted_move_between_rename_and_done_is_inferred_from_identity() {
        let f=Fixture::new();let mut journal=f.prepared();journal.state(State::Moving).unwrap();
        journal.append(&Event::Intent{index:0,forward:true}).unwrap();
        let file=&journal.record.header.files[0];rename_exclusive(&file.source,&file.destination).unwrap();
        let path=journal.record.path.clone();drop(journal);
        assert_eq!(history(&f.journals).records[0].state,State::Moving);
        recover(&path,&f.journals).unwrap();f.source_intact();
    }
    #[test]
    fn undo_refuses_conflicts_before_touching_any_member() {
        let f=Fixture::new();let outcome=execute(&f.plan(),&f.journals).unwrap();
        fs::write(f.source.join("song.MP3"),b"precious").unwrap();
        assert!(recover(&outcome.record.as_ref().unwrap().path,&f.journals).is_err());f.dest_intact();
        assert_eq!(fs::read(f.source.join("song.MP3")).unwrap(),b"precious");
    }
    #[test]
    fn undo_refuses_modified_files_and_replaced_preview_sources() {
        let f=Fixture::new();let plan=f.plan();
        fs::write(f.source.join("song.MP3"),b"changed").unwrap();
        assert!(execute(&plan,&f.journals).is_err());
        assert_eq!(fs::read_dir(&f.dest).unwrap().count(),0);
        let outcome=execute(&f.plan(),&f.journals).unwrap();
        fs::write(f.dest.join("song.MP3"),b"edited after moving").unwrap();
        assert!(recover(&outcome.record.as_ref().unwrap().path,&f.journals).is_err());
        assert!(f.dest.join("song.cdg").exists());
        assert_eq!(fs::read(f.dest.join("song.MP3")).unwrap(),b"edited after moving");
    }
    #[test]
    fn failed_undo_restores_previous_destination_state() {
        let f=Fixture::new();let outcome=execute(&f.plan(),&f.journals).unwrap();let mut calls=0;
        let undone=recover_with(&outcome.record.as_ref().unwrap().path,&f.journals,&mut |a,b| {calls+=1;if calls==2 {Err("injected undo failure".into())}else{rename_exclusive(a,b)}}).unwrap();
        assert_eq!(undone.record.as_ref().unwrap().state,State::Completed);f.dest_intact();
        assert_eq!(fs::read_dir(&f.source).unwrap().count(),0);
    }
    #[test]
    fn interrupted_undo_recovers_to_originals() {
        let f=Fixture::new();let outcome=execute(&f.plan(),&f.journals).unwrap();
        let mut journal=Journal{file:OpenOptions::new().append(true).open(&outcome.record.as_ref().unwrap().path).unwrap(),record:outcome.record.unwrap(),writable:true};
        journal.state(State::Undoing).unwrap();move_one(&mut journal,0,false,&mut rename_exclusive).unwrap();
        let path=journal.record.path.clone();drop(journal);
        recover(&path,&f.journals).unwrap();f.source_intact();
    }
    #[test]
    fn journal_storage_failure_stops_before_any_rename() {
        let f=Fixture::new();fs::write(&f.journals,b"not a directory").unwrap();
        assert!(execute(&f.plan(),&f.journals).is_err());f.source_intact();
    }
    #[test]
    fn truncated_log_is_backed_up_before_explicit_recovery() {
        let f=Fixture::new();let mut journal=f.prepared();
        journal.file.write_all(b"{partial record").unwrap();journal.file.sync_all().unwrap();
        let path=journal.record.path.clone();drop(journal);
        let before=fs::read(&path).unwrap();
        assert!(history(&f.journals).records[0].warning.is_some());
        assert!(execute(&f.plan(),&f.journals).is_err());f.source_intact();
        let recovered=recover(&path,&f.journals).unwrap();
        assert_eq!(recovered.record.as_ref().unwrap().state,State::Recovered);f.source_intact();
        let backups: Vec<_>=fs::read_dir(&f.journals).unwrap().filter_map(|e|e.ok()).filter(|e|e.path().extension().is_some_and(|ext|ext=="backup")).collect();
        assert_eq!(backups.len(),1);
        assert_eq!(fs::read(backups[0].path()).unwrap(),before);
    }
    #[test]
    fn sequential_moves_reconcile_index_paths_across_restart() {
        let f=Fixture::new();execute(&f.plan(),&f.journals).unwrap();
        let third=f._dir.path().join("third");fs::create_dir(&third).unwrap();let third=third.canonicalize().unwrap();
        let plan=move_plan::plan_moves(&[Track::from_path(f.dest.join("song.cdg"))],&third);
        execute(&plan,&f.journals).unwrap();
        let maps=observed_mappings(&history(&f.journals).records);
        assert!(maps.contains(&(f.source.join("song.cdg"),third.join("song.cdg"))));
        assert!(maps.contains(&(f.dest.join("song.cdg"),third.join("song.cdg"))));
        // A new unrelated file at the original location must not get redirected.
        fs::write(f.source.join("song.cdg"),b"new unrelated track").unwrap();
        assert!(!observed_mappings(&history(&f.journals).records).iter().any(|(a,_)|a==&f.source.join("song.cdg")));
    }
    #[test]
    fn no_op_does_not_create_move_journal_and_exclusive_rename_refuses_existing() {
        let f=Fixture::new();let plan=move_plan::plan_moves(&[Track::from_path(f.source.join("song.cdg"))],&f.source);
        assert!(execute(&plan,&f.journals).is_err());assert!(history(&f.journals).records.is_empty());f.source_intact();
        assert!(rename_exclusive(&f.source.join("song.cdg"),&f.source.join("song.MP3")).is_err());f.source_intact();
    }
    #[test]
    fn cross_filesystem_check_refuses_different_device() {
        use std::os::unix::fs::MetadataExt;
        let f=Fixture::new();let other=Path::new("/dev");
        if fs::metadata(&f.source).unwrap().dev()!=fs::metadata(other).unwrap().dev() { assert!(same_volume(&f.source.join("song.cdg"),other).is_err()); }
        f.source_intact();
    }
}

#[cfg(all(test, unix))]
mod reservation_tests {
    use super::*;
    #[test]
    fn fallback_renames_without_replacing_anything() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b, c) = (dir.path().join("a.zip"), dir.path().join("b.zip"), dir.path().join("c.zip"));
        fs::write(&a, b"song").unwrap(); fs::write(&c, b"other").unwrap();
        rename_over_reservation(&a, &b).unwrap();
        assert!(!a.exists()); assert_eq!(fs::read(&b).unwrap(), b"song");
        // An existing file is never replaced, and both stay as they were.
        assert!(rename_over_reservation(&b, &c).is_err());
        assert_eq!(fs::read(&b).unwrap(), b"song"); assert_eq!(fs::read(&c).unwrap(), b"other");
        // A failed rename removes its placeholder.
        assert!(rename_over_reservation(&dir.path().join("missing.zip"), &dir.path().join("d.zip")).is_err());
        assert!(!dir.path().join("d.zip").exists());
    }
}

#[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
mod rename_tests {
    use super::*;
    use crate::{move_plan::{plan_renames, RenameRequest}, Pattern};
    fn request(path: &Path, name: &str) -> RenameRequest { RenameRequest { path: path.into(), new_name: name.into(), pair: true, expected: None, pattern: Pattern::default() } }
    #[test]
    fn pair_rename_and_undo_preserve_contents() {
        let dir = tempfile::tempdir().unwrap(); let journals = dir.path().join("journals");
        let folder = dir.path().join("songs"); fs::create_dir(&folder).unwrap(); let folder = folder.canonicalize().unwrap();
        let cdg = folder.join("D1 - A - Old.cdg"); fs::write(&cdg, b"graphics").unwrap(); fs::write(folder.join("D1 - A - Old.mp3"), b"audio").unwrap();
        let outcome = apply(&plan_renames(&[request(&cdg, "D1 - A - New.cdg")]), &journals).unwrap();
        assert_eq!(outcome.record.as_ref().unwrap().state, State::Completed);
        assert_eq!(fs::read(folder.join("D1 - A - New.cdg")).unwrap(), b"graphics");
        assert_eq!(fs::read(folder.join("D1 - A - New.mp3")).unwrap(), b"audio");
        let maps = snapshot(&journals).mappings;
        assert!(maps.contains(&(cdg.clone(), folder.join("D1 - A - New.cdg"))));
        recover(&outcome.record.unwrap().path, &journals).unwrap();
        assert_eq!(fs::read(&cdg).unwrap(), b"graphics");
        assert_eq!(fs::read(folder.join("D1 - A - Old.mp3")).unwrap(), b"audio");
    }
    #[test]
    fn capitalization_only_rename_round_trips() {
        let dir = tempfile::tempdir().unwrap(); let journals = dir.path().join("journals");
        let folder = dir.path().canonicalize().unwrap();
        let zip = folder.join("abba - sos.zip"); fs::write(&zip, b"zip").unwrap();
        let outcome = apply(&plan_renames(&[request(&zip, "ABBA - SOS.zip")]), &journals).unwrap();
        assert_eq!(outcome.record.as_ref().unwrap().state, State::Completed, "{}", outcome.message);
        let names: Vec<_> = fs::read_dir(&folder).unwrap().filter_map(|e| e.ok()).map(|e| e.file_name().to_string_lossy().into_owned()).filter(|n| n.ends_with(".zip")).collect();
        assert_eq!(names, ["ABBA - SOS.zip"]);
        assert!(snapshot(&journals).mappings.contains(&(zip.clone(), folder.join("ABBA - SOS.zip"))));
        recover(&outcome.record.unwrap().path, &journals).unwrap();
        let names: Vec<_> = fs::read_dir(&folder).unwrap().filter_map(|e| e.ok()).map(|e| e.file_name().to_string_lossy().into_owned()).filter(|n| n.ends_with(".zip")).collect();
        assert_eq!(names, ["abba - sos.zip"]);
        assert_eq!(fs::read(&zip).unwrap(), b"zip");
    }
    #[test]
    fn interrupted_case_rename_at_temp_name_recovers() {
        let dir = tempfile::tempdir().unwrap(); let journals = dir.path().join("journals");
        let folder = dir.path().canonicalize().unwrap();
        let zip = folder.join("song.zip"); fs::write(&zip, b"zip").unwrap();
        let plan = plan_renames(&[request(&zip, "Song.zip")]);
        let mut calls = 0;
        let outcome = apply_with(&plan, &journals, &mut |a, b| { calls += 1; if calls == 2 { Err("injected".into()) } else { rename_exclusive(a, b) } }, &mut |_| Err("no".into())).unwrap();
        assert_eq!(outcome.record.unwrap().state, State::RolledBack);
        assert_eq!(fs::read(&zip).unwrap(), b"zip");
        assert!(fs::read_dir(&folder).unwrap().filter_map(|e| e.ok()).all(|e| !e.file_name().to_string_lossy().starts_with(".kfm")));
    }
}
