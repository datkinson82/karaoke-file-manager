//! Cross-drive copies and ZIP/unzip conversions. New files are written under a temporary
//! name, verified byte-for-byte, then committed with a no-overwrite rename. Originals go to
//! the system Trash only after that, and only when a verified copy of their content exists.
//! Nothing here unlinks a file.
use crate::{inspect::related_files, move_ops::{self, identity, sync_folder, Identity, Lock, State}};
use serde::{Deserialize, Serialize};
use std::{collections::HashSet, fs::{self, File, OpenOptions}, io::{self, Read, Write}, path::{Path, PathBuf}, time::{SystemTime, UNIX_EPOCH}};
type Result<T> = std::result::Result<T, String>;

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum Method { Copy, Zip, Unzip, Rezip }
impl Method {
    pub fn label(self) -> &'static str { match self { Self::Copy => "Cross-drive move", Self::Zip => "Zip", Self::Unzip => "Unzip", Self::Rezip => "ZIP rename" } }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Input { pub path: PathBuf, pub identity: Identity }
/// One track's conversion. Copy pairs inputs[i] with outputs[i]; Zip packs all inputs into
/// outputs[0]; Unzip extracts `entries[i]` of inputs[0] into outputs[i]; Rezip copies
/// inputs[0] (a ZIP) to outputs[0] (its new name), renaming the entries in `renames`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Group {
    pub track: PathBuf, pub new_track: PathBuf, pub inputs: Vec<Input>, pub outputs: Vec<PathBuf>, #[serde(default)] pub entries: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")] pub renames: Vec<(String, String)>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Header { pub version: u32, pub created: u64, pub method: Method, pub groups: Vec<Group> }
#[derive(Serialize, Deserialize)]
enum Event { Header(Header), State(State), Output { group: usize, index: usize }, Trashed { group: usize, index: usize }, Leftover { group: usize, index: usize, error: String } }
#[derive(Clone, Debug)]
pub struct Record { pub path: PathBuf, pub header: Header, pub state: State, pub warning: Option<String>, pub leftovers: Vec<String> }
#[derive(Default)]
pub struct History { pub records: Vec<Record>, pub errors: Vec<String> }

const EXTENSION: &str = "xjsonl";

pub fn trash_file(path: &Path) -> Result<()> {
    #[cfg(target_os = "macos")]
    let result = {
        use trash::macos::{DeleteMethod, TrashContextExtMacos};
        let mut context = trash::TrashContext::default();
        // NSFileManager needs no extra permissions and does not script Finder.
        context.set_delete_method(DeleteMethod::NsFileManager);
        context.delete(path)
    };
    #[cfg(not(target_os = "macos"))]
    let result = trash::delete(path);
    result.map_err(|e| format!("Could not move {} to the Trash: {e}", path.display()))?;
    if fs::symlink_metadata(path).is_ok() { return Err(format!("{} is still present after moving to the Trash.", path.display())); }
    Ok(())
}

// ---------- planning (read-only) ----------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GroupState { Ready, Skip, Blocked }
impl GroupState { pub fn label(self) -> &'static str { match self { Self::Ready => "Ready", Self::Skip => "Skip", Self::Blocked => "Blocked" } } }
#[derive(Clone, Debug)]
pub struct PlanGroup { pub state: GroupState, pub track: PathBuf, pub group: Option<Group>, pub notes: Vec<String> }
#[derive(Clone, Debug)]
pub struct TransformPlan { pub method: Method, pub tracks: Vec<PathBuf>, pub groups: Vec<PlanGroup>, pub errors: Vec<String>, /// Rezip: each track's new filename.
    pub names: Vec<String> }
impl TransformPlan {
    pub fn ready(&self) -> usize { self.groups.iter().filter(|g| g.state == GroupState::Ready).count() }
    pub fn blocked(&self) -> usize { self.groups.iter().filter(|g| g.state == GroupState::Blocked).count() }
}

fn name_taken(path: &Path) -> Result<bool> {
    let name = path.file_name().ok_or("Missing filename")?.to_string_lossy().to_lowercase();
    for entry in fs::read_dir(path.parent().ok_or("Missing folder")?).map_err(|e| e.to_string())? {
        if entry.map_err(|e| e.to_string())?.file_name().to_string_lossy().to_lowercase() == name { return Ok(true); }
    }
    Ok(false)
}
fn input(path: &Path) -> Result<Input> { crate::move_ops::check_unlocked(path)?; Ok(Input { path: path.into(), identity: identity(path)? }) }

fn plan_one_zip(track: &Path) -> std::result::Result<Group, (GroupState, String)> {
    let ext = track.extension().unwrap_or_default().to_string_lossy().to_lowercase();
    if ext == "zip" { return Err((GroupState::Skip, "Already a ZIP.".into())); }
    if ext != "cdg" { return Err((GroupState::Skip, "Only MP3+G (CDG + MP3) pairs can be zipped.".into())); }
    let blocked = |e: String| (GroupState::Blocked, e);
    let partners = related_files(track).map_err(blocked)?;
    if partners.len() != 1 { return Err(blocked(format!("Expected one MP3 partner; found {}.", partners.len()))); }
    let output = track.with_extension("zip");
    if name_taken(&output).map_err(blocked)? { return Err(blocked(format!("{} already exists (including case variants).", output.display()))); }
    let inputs = vec![input(&partners[0]).map_err(blocked)?, input(track).map_err(blocked)?];
    Ok(Group { track: track.into(), new_track: output.clone(), inputs, outputs: vec![output], entries: Vec::new(), renames: Vec::new() })
}

fn ignorable_entry(name: &str) -> bool { name.starts_with("__MACOSX/") || name.rsplit('/').next() == Some(".DS_Store") }

fn plan_one_unzip(track: &Path, notes: &mut Vec<String>) -> std::result::Result<Group, (GroupState, String)> {
    if !track.extension().is_some_and(|e| e.eq_ignore_ascii_case("zip")) { return Err((GroupState::Skip, "Not a ZIP.".into())); }
    let blocked = |e: String| (GroupState::Blocked, e);
    let source = input(track).map_err(blocked)?;
    let mut archive = zip::ZipArchive::new(File::open(track).map_err(|e| blocked(e.to_string()))?).map_err(|e| blocked(format!("Cannot read ZIP: {e}")))?;
    let (mut mp3s, mut cdgs, mut others, mut ignored) = (Vec::new(), Vec::new(), Vec::new(), 0);
    for index in 0..archive.len() {
        let entry = archive.by_index_raw(index).map_err(|e| blocked(format!("Cannot read ZIP entry: {e}")))?;
        if entry.is_dir() { continue; }
        let name = entry.name().to_owned();
        if ignorable_entry(&name) { ignored += 1; continue; }
        if entry.encrypted() { return Err(blocked("ZIP is password protected.".into())); }
        match Path::new(&name).extension().unwrap_or_default().to_string_lossy().to_lowercase().as_str() {
            "mp3" => mp3s.push(name), "cdg" => cdgs.push(name), _ => others.push(name),
        }
    }
    if !others.is_empty() { return Err(blocked(format!("ZIP also contains other files ({}); extract it manually so nothing is lost.", others.join(", ")))); }
    if mp3s.len() != 1 || cdgs.len() != 1 { return Err(blocked(format!("Expected exactly one MP3 and one CDG inside; found {} MP3 and {} CDG.", mp3s.len(), cdgs.len()))); }
    let outputs = vec![track.with_extension("mp3"), track.with_extension("cdg")];
    for output in &outputs {
        if name_taken(output).map_err(blocked)? { return Err(blocked(format!("{} already exists (including case variants).", output.display()))); }
    }
    let stem = track.file_stem().unwrap_or_default().to_string_lossy().to_lowercase();
    if [&mp3s[0], &cdgs[0]].iter().any(|n| Path::new(n.as_str()).file_stem().unwrap_or_default().to_string_lossy().to_lowercase() != stem) {
        notes.push("Files inside are named differently; they are extracted with the ZIP's name.".into());
    }
    if ignored > 0 { notes.push(format!("{ignored} Mac metadata entries are not extracted; they stay in the ZIP, which goes to the Trash.")); }
    Ok(Group { track: track.into(), new_track: outputs[1].clone(), inputs: vec![source], outputs, entries: vec![mp3s.remove(0), cdgs.remove(0)], renames: Vec::new() })
}

pub fn plan(method: Method, tracks: &[PathBuf]) -> TransformPlan {
    let mut plan = TransformPlan { method, tracks: tracks.to_vec(), groups: Vec::new(), errors: Vec::new(), names: Vec::new() };
    let mut seen = HashSet::new();
    for track in tracks {
        if !seen.insert(track.clone()) { continue; }
        let mut notes = Vec::new();
        let result = match method {
            Method::Zip => plan_one_zip(track), Method::Unzip => plan_one_unzip(track, &mut notes),
            Method::Copy => Err((GroupState::Blocked, "Cross-drive copies are planned by Move.".into())),
            Method::Rezip => Err((GroupState::Blocked, "ZIP renames are planned with their new names.".into())),
        };
        plan.groups.push(match result {
            Ok(group) => PlanGroup { state: GroupState::Ready, track: track.clone(), group: Some(group), notes },
            Err((state, note)) => { notes.insert(0, note); PlanGroup { state, track: track.clone(), group: None, notes } },
        });
    }
    block_collisions(&mut plan);
    plan
}

/// Two selected tracks must not produce the same output name.
fn block_collisions(plan: &mut TransformPlan) {
    let mut outputs = HashSet::new();
    let mut collisions = HashSet::new();
    for group in plan.groups.iter().filter_map(|g| g.group.as_ref()) {
        for output in &group.outputs { if !outputs.insert(output.to_string_lossy().to_lowercase()) { collisions.insert(output.to_string_lossy().to_lowercase()); } }
    }
    for group in &mut plan.groups {
        if group.group.as_ref().is_some_and(|g| g.outputs.iter().any(|o| collisions.contains(&o.to_string_lossy().to_lowercase()))) {
            group.state = GroupState::Blocked; group.notes.insert(0, "Another selected track would create the same file.".into());
        }
    }
}

// ---------- ZIP rename (renames the MP3/CDG inside too) ----------

fn lower_ext(name: &str) -> String { Path::new(name).extension().unwrap_or_default().to_string_lossy().to_lowercase() }
fn stem_of(name: &str) -> String { Path::new(name).file_stem().unwrap_or_default().to_string_lossy().into_owned() }
fn same_name_ignoring_case(a: &Path, b: &Path) -> bool { a.parent() == b.parent() && a.file_name().map(|n| n.to_string_lossy().to_lowercase()) == b.file_name().map(|n| n.to_string_lossy().to_lowercase()) }

/// Entries to rename when `zip` is renamed to `new_stem`, as in the Python app: the
/// MP3+CDG pair named like the ZIP, otherwise the ZIP's only MP3+CDG pair. Only entries
/// whose name changes are returned; folders inside the ZIP are kept.
pub fn zip_entry_renames(zip: &Path, new_stem: &str) -> Result<Vec<(String, String)>> {
    let mut archive = zip::ZipArchive::new(open(zip)?).map_err(|e| format!("Cannot read ZIP: {e}"))?;
    let old_stem = zip.file_stem().unwrap_or_default().to_string_lossy().to_lowercase();
    let mut names = Vec::new();
    // stem (lowercase) -> (mp3 entry, cdg entry)
    let mut pairs: std::collections::BTreeMap<String, (Option<String>, Option<String>)> = Default::default();
    for index in 0..archive.len() {
        let entry = archive.by_index_raw(index).map_err(|e| format!("Cannot read ZIP entry: {e}"))?;
        let name = entry.name().to_owned();
        names.push(name.clone());
        if entry.is_dir() || ignorable_entry(&name) { continue; }
        let slot = pairs.entry(stem_of(&name).to_lowercase()).or_default();
        match lower_ext(&name).as_str() { "mp3" => slot.0 = Some(name), "cdg" => slot.1 = Some(name), _ => () }
    }
    let complete: Vec<_> = pairs.iter().filter_map(|(stem, p)| match p { (Some(m), Some(c)) => Some((stem.clone(), m.clone(), c.clone())), _ => None }).collect();
    let chosen = complete.iter().find(|(stem, ..)| *stem == old_stem).or(if complete.len() == 1 { complete.first() } else { None });
    let Some((_, mp3, cdg)) = chosen else { return Ok(Vec::new()) };
    let renamed = |entry: &String| {
        let folder = entry.rfind('/').map_or("", |i| &entry[..=i]);
        let ext = Path::new(entry).extension().map(|e| format!(".{}", e.to_string_lossy())).unwrap_or_default();
        format!("{folder}{new_stem}{ext}")
    };
    let renames: Vec<(String, String)> = [mp3, cdg].into_iter().map(|e| (e.clone(), renamed(e))).filter(|(a, b)| a != b).collect();
    for (old, new) in &renames {
        if names.iter().any(|n| n != old && n.to_lowercase() == new.to_lowercase()) { return Err(format!("The ZIP already has a file named {new} inside.")); }
    }
    Ok(renames)
}

fn plan_one_rezip(track: &Path, new_name: &str) -> std::result::Result<Group, (GroupState, String)> {
    let blocked = |e: String| (GroupState::Blocked, e);
    if !track.extension().is_some_and(|e| e.eq_ignore_ascii_case("zip")) { return Err(blocked("Not a ZIP.".into())); }
    let output = track.with_file_name(new_name);
    if output == track { return Err((GroupState::Skip, "Name unchanged.".into())); }
    if !same_name_ignoring_case(track, &output) && name_taken(&output).map_err(blocked)? {
        return Err(blocked(format!("{} already exists (including case variants).", output.display())));
    }
    let renames = zip_entry_renames(track, &stem_of(new_name)).map_err(blocked)?;
    if renames.is_empty() { return Err((GroupState::Skip, "No files inside need renaming.".into())); }
    let source = input(track).map_err(blocked)?;
    Ok(Group { track: track.into(), new_track: output.clone(), inputs: vec![source], outputs: vec![output], entries: Vec::new(), renames })
}

/// Plan renaming ZIPs (`(zip, new filename)`) together with the MP3/CDG inside them.
pub fn plan_rezip(items: &[(PathBuf, String)]) -> TransformPlan {
    let mut plan = TransformPlan { method: Method::Rezip, tracks: Vec::new(), groups: Vec::new(), errors: Vec::new(), names: Vec::new() };
    let mut seen = HashSet::new();
    for (track, name) in items {
        if !seen.insert(track.clone()) { continue; }
        plan.tracks.push(track.clone()); plan.names.push(name.clone());
        let mut notes = Vec::new();
        plan.groups.push(match plan_one_rezip(track, name) {
            Ok(group) => {
                notes.push(group.renames.iter().map(|(a, b)| format!("{a} → {b}")).collect::<Vec<_>>().join("; "));
                PlanGroup { state: GroupState::Ready, track: track.clone(), group: Some(group), notes }
            },
            Err((state, note)) => PlanGroup { state, track: track.clone(), group: None, notes: vec![note] },
        });
    }
    block_collisions(&mut plan);
    plan
}
fn replan(plan: &TransformPlan) -> TransformPlan {
    if plan.method == Method::Rezip { plan_rezip(&plan.tracks.iter().cloned().zip(plan.names.iter().cloned()).collect::<Vec<_>>()) } else { self::plan(plan.method, &plan.tracks) }
}
/// Check a rebuilt ZIP on its own (when its original is already in the Trash): it opens,
/// every entry reads back with a correct CRC, and the renamed entries are there.
fn verify_rezip_alone(group: &Group, candidate: &Path) -> Result<()> {
    let mut archive = zip::ZipArchive::new(open(candidate)?).map_err(|e| format!("Cannot reopen new ZIP: {e}"))?;
    for (_, new) in &group.renames { archive.by_name(new).map_err(|_| format!("Verification failed: {new} missing from {}.", candidate.display()))?; }
    for index in 0..archive.len() {
        let mut entry = archive.by_index(index).map_err(|e| e.to_string())?;
        io::copy(&mut entry, &mut io::sink()).map_err(|e| format!("Verification failed reading {}: {e}", candidate.display()))?;
    }
    Ok(())
}

// ---------- verification ----------

fn read_full(reader: &mut impl Read, buffer: &mut [u8]) -> io::Result<usize> {
    let mut filled = 0;
    while filled < buffer.len() {
        match reader.read(&mut buffer[filled..]) { Ok(0) => break, Ok(n) => filled += n, Err(e) if e.kind() == io::ErrorKind::Interrupted => (), Err(e) => return Err(e) }
    }
    Ok(filled)
}
fn same_content(mut a: impl Read, mut b: impl Read) -> Result<bool> {
    let (mut x, mut y) = (vec![0u8; 1 << 20], vec![0u8; 1 << 20]);
    loop {
        let n = read_full(&mut a, &mut x).map_err(|e| e.to_string())?;
        let m = read_full(&mut b, &mut y).map_err(|e| e.to_string())?;
        if n != m || x[..n] != y[..m] { return Ok(false); }
        if n == 0 { return Ok(true); }
    }
}
fn open(path: &Path) -> Result<File> { File::open(path).map_err(|e| format!("{}: {e}", path.display())) }
fn entry_name(path: &Path) -> String { path.file_name().unwrap_or_default().to_string_lossy().into_owned() }
fn expect(ok: bool, what: &Path) -> Result<()> { if ok { Ok(()) } else { Err(format!("Verification failed: {} does not match the original.", what.display())) } }

/// Check that the file at `candidate` is a complete copy for output `index` of `group`.
fn verify_output(method: Method, group: &Group, index: usize, candidate: &Path) -> Result<()> {
    match method {
        Method::Copy => expect(same_content(open(&group.inputs[index].path)?, open(candidate)?)?, candidate),
        Method::Zip => {
            let mut archive = zip::ZipArchive::new(open(candidate)?).map_err(|e| format!("Cannot reopen new ZIP: {e}"))?;
            let files = (0..archive.len()).filter(|&i| archive.by_index_raw(i).is_ok_and(|e| !e.is_dir())).count();
            if files != group.inputs.len() { return Err("Verification failed: new ZIP has unexpected entries.".into()); }
            for input in &group.inputs { verify_zip_entry(&mut archive, &entry_name(&input.path), &input.path)?; }
            Ok(())
        },
        Method::Unzip => {
            let mut archive = zip::ZipArchive::new(open(&group.inputs[0].path)?).map_err(|e| format!("Cannot read ZIP: {e}"))?;
            verify_zip_entry(&mut archive, &group.entries[index], candidate)
        },
        Method::Rezip => {
            let mut source = zip::ZipArchive::new(open(&group.inputs[0].path)?).map_err(|e| format!("Cannot read ZIP: {e}"))?;
            let mut copy = zip::ZipArchive::new(open(candidate)?).map_err(|e| format!("Cannot reopen new ZIP: {e}"))?;
            if source.len() != copy.len() { return Err("Verification failed: new ZIP has a different number of entries.".into()); }
            for index in 0..source.len() {
                let original = source.by_index(index).map_err(|e| e.to_string())?;
                let name = group.renames.iter().find(|(old, _)| old == original.name()).map_or_else(|| original.name().to_owned(), |(_, new)| new.clone());
                let is_dir = original.is_dir();
                let copied = copy.by_name(&name).map_err(|_| format!("Verification failed: {name} missing from new ZIP."))?;
                if is_dir { continue; }
                // Reading both to the end decompresses and checks each CRC.
                if !same_content(original, copied)? { return Err(format!("Verification failed: {name} differs from the original.")); }
            }
            Ok(())
        },
    }
}
fn verify_zip_entry(archive: &mut zip::ZipArchive<File>, name: &str, file: &Path) -> Result<()> {
    // Reading an entry to the end also checks its CRC.
    let entry = archive.by_name(name).map_err(|e| format!("ZIP entry {name}: {e}"))?;
    expect(same_content(entry, open(file)?)?, file)
}
/// Whether input `index` (still present) has a verified copy among the group's outputs.
fn input_is_copied(method: Method, group: &Group, index: usize) -> Result<()> {
    match method {
        Method::Copy => verify_output(method, group, index, &group.outputs[index]),
        Method::Zip => {
            let mut archive = zip::ZipArchive::new(open(&group.outputs[0])?).map_err(|e| format!("Cannot reopen ZIP: {e}"))?;
            verify_zip_entry(&mut archive, &entry_name(&group.inputs[index].path), &group.inputs[index].path)
        },
        Method::Unzip => (0..group.outputs.len()).try_for_each(|o| verify_output(method, group, o, &group.outputs[o])),
        Method::Rezip => verify_output(method, group, 0, &group.outputs[0]),
    }
}

fn write_output(method: Method, group: &Group, index: usize, temp: &Path) -> Result<()> {
    let mut out = OpenOptions::new().write(true).create_new(true).open(temp).map_err(|e| format!("{}: {e}", temp.display()))?;
    let err = |e: io::Error| e.to_string();
    match method {
        Method::Copy => {
            let source = &group.inputs[index].path;
            io::copy(&mut open(source)?, &mut out).map_err(err)?;
            if let Ok(modified) = fs::metadata(source).and_then(|m| m.modified()) { let _ = out.set_modified(modified); }
        },
        Method::Zip => {
            let mut writer = zip::ZipWriter::new(out);
            for input in &group.inputs {
                let size = fs::metadata(&input.path).map_err(err)?.len();
                let options = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated).large_file(size >= u32::MAX as u64);
                writer.start_file(entry_name(&input.path), options).map_err(|e| e.to_string())?;
                io::copy(&mut open(&input.path)?, &mut writer).map_err(err)?;
            }
            out = writer.finish().map_err(|e| e.to_string())?;
        },
        Method::Unzip => {
            let mut archive = zip::ZipArchive::new(open(&group.inputs[0].path)?).map_err(|e| e.to_string())?;
            let mut entry = archive.by_name(&group.entries[index]).map_err(|e| e.to_string())?;
            io::copy(&mut entry, &mut out).map_err(err)?;
        },
        Method::Rezip => {
            // Entries are copied as stored (no recompression), keeping dates and attributes.
            let source = &group.inputs[0].path;
            let mut archive = zip::ZipArchive::new(open(source)?).map_err(|e| e.to_string())?;
            let comment = archive.comment().to_vec();
            let mut writer = zip::ZipWriter::new(out);
            for index in 0..archive.len() {
                let entry = archive.by_index_raw(index).map_err(|e| e.to_string())?;
                let name = group.renames.iter().find(|(old, _)| old == entry.name()).map_or_else(|| entry.name().to_owned(), |(_, new)| new.clone());
                writer.raw_copy_file_rename(entry, name).map_err(|e| e.to_string())?;
            }
            if !comment.is_empty() { writer.set_raw_comment(comment.into_boxed_slice()).map_err(|e| e.to_string())?; }
            out = writer.finish().map_err(|e| e.to_string())?;
            if let Ok(modified) = fs::metadata(source).and_then(|m| m.modified()) { let _ = out.set_modified(modified); }
        },
    }
    out.sync_all().map_err(err)
}

// ---------- journal ----------

struct Journal { file: File, record: Record }
impl Journal {
    fn append(&mut self, event: &Event) -> Result<()> {
        let mut bytes = serde_json::to_vec(event).map_err(|e| e.to_string())?;
        bytes.push(b'\n');
        self.file.write_all(&bytes).and_then(|_| self.file.sync_all()).map_err(|e| format!("Could not save operation journal: {e}"))?;
        if let Event::State(state) = event { self.record.state = state.clone(); }
        Ok(())
    }
    fn state(&mut self, state: State) -> Result<()> { self.append(&Event::State(state)) }
}
fn temp_path(journal: &Path, group: usize, index: usize, output: &Path) -> PathBuf {
    output.with_file_name(format!(".kfm-{}-{group}-{index}.partial", journal.file_stem().unwrap_or_default().to_string_lossy()))
}
fn create(folder: &Path, header: Header) -> Result<Journal> {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map_err(|e| e.to_string())?;
    for suffix in 0..100 {
        let path = folder.join(format!("xform-{}-{}-{suffix}.{EXTENSION}", now.as_nanos(), std::process::id()));
        match OpenOptions::new().write(true).append(true).create_new(true).open(&path) {
            Ok(file) => {
                let mut journal = Journal { file, record: Record { path, header: header.clone(), state: State::Prepared, warning: None, leftovers: Vec::new() } };
                journal.append(&Event::Header(header))?;
                sync_folder(folder)?;
                return Ok(journal);
            },
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => (), Err(e) => return Err(e.to_string()),
        }
    }
    Err("Could not allocate a unique operation journal.".into())
}
fn load_record(path: &Path) -> Result<Record> {
    let bytes = fs::read(path).map_err(|e| e.to_string())?;
    let (lines, torn) = move_ops::journal_lines(&bytes);
    let (mut header, mut state, mut leftovers) = (None, State::Prepared, Vec::new());
    for line in lines {
        match serde_json::from_slice(line).map_err(|e| format!("{} has an invalid journal record: {e}", path.display()))? {
            Event::Header(value) if header.is_none() => header = Some(value),
            Event::Header(_) => return Err("Journal has duplicate headers.".into()),
            Event::State(value) => state = value,
            Event::Leftover { error, .. } => leftovers.push(error),
            _ => (),
        }
    }
    let header: Header = header.ok_or("Journal header is incomplete. No automatic file changes are allowed.")?;
    if header.version != 1 { return Err("Unsupported journal version.".into()); }
    for group in &header.groups {
        let shape = match header.method { Method::Copy => group.inputs.len() == group.outputs.len(), Method::Zip => group.outputs.len() == 1, Method::Unzip => group.inputs.len() == 1 && group.entries.len() == group.outputs.len(), Method::Rezip => group.inputs.len() == 1 && group.outputs.len() == 1 };
        if !shape || group.inputs.is_empty() || group.inputs.iter().any(|i| !i.path.is_absolute()) || group.outputs.iter().any(|o| !o.is_absolute()) {
            return Err("Invalid paths in journal; manual review required.".into());
        }
    }
    let warning = torn.then(|| "Last journal write was interrupted. Review/recover this operation.".to_owned());
    if torn { state = State::NeedsRecovery; }
    Ok(Record { path: path.into(), header, state, warning, leftovers })
}
pub(crate) fn history_unlocked(folder: &Path) -> History {
    let mut result = History::default();
    let entries = match fs::read_dir(folder) { Ok(entries) => entries, Err(e) if e.kind() == io::ErrorKind::NotFound => return result, Err(e) => { result.errors.push(e.to_string()); return result; } };
    for entry in entries.filter_map(|e| e.ok()).filter(|e| e.path().extension().is_some_and(|x| x == EXTENSION)) {
        match load_record(&entry.path()) { Ok(record) => result.records.push(record), Err(e) => result.errors.push(format!("{}: {e}", entry.path().display())) }
    }
    result.records.sort_by(|a,b| b.path.cmp(&a.path));
    result
}
pub fn is_transform_journal(path: &Path) -> bool { path.extension().is_some_and(|x| x == EXTENSION) }

// ---------- execution ----------

pub fn apply(plan: &TransformPlan, folder: &Path) -> Result<String> { apply_with(plan, folder, &mut move_ops::rename_exclusive, &mut trash_file) }
fn apply_with(plan: &TransformPlan, folder: &Path, renamer: &mut impl FnMut(&Path,&Path)->Result<()>, trasher: &mut impl FnMut(&Path)->Result<()>) -> Result<String> {
    let lock = move_ops::lock(folder)?;
    move_ops::ensure_no_pending(folder)?;
    if !plan.errors.is_empty() || plan.blocked() > 0 { return Err("Preview has blocked tracks. Fix the selection and preview again.".into()); }
    let fresh = replan(plan);
    if fresh.groups.len() != plan.groups.len() || fresh.groups.iter().zip(&plan.groups).any(|(a,b)| a.state != b.state || a.group != b.group) {
        return Err("Files changed since preview. Nothing changed; preview again.".into());
    }
    let groups: Vec<_> = fresh.groups.into_iter().filter_map(|g| g.group).collect();
    if groups.is_empty() { return Err("Nothing to convert in this selection.".into()); }
    run_locked(&lock, folder, plan.method, groups, renamer, trasher)
}

fn produce(journal: &mut Journal, g: usize, o: usize, renamer: &mut impl FnMut(&Path,&Path)->Result<()>, trasher: &mut impl FnMut(&Path)->Result<()>) -> Result<()> {
    let method = journal.record.header.method;
    let group = journal.record.header.groups[g].clone();
    if o == 0 {
        for input in &group.inputs { if identity(&input.path)? != input.identity { return Err(format!("File changed since preview: {}", input.path.display())); } }
    }
    let output = &group.outputs[o];
    // A capitalization-only ZIP rename replaces its own original, which holds the name.
    let replaces = group.inputs.iter().position(|i| same_name_ignoring_case(&i.path, output));
    if replaces.is_none() && name_taken(output)? { return Err(format!("{} already exists. Nothing will be overwritten.", output.display())); }
    let temp = temp_path(&journal.record.path, g, o, output);
    write_output(method, &group, o, &temp)?;
    verify_output(method, &group, o, &temp)?;
    let written = identity(&temp)?;
    if let Some(i) = replaces {
        // The verified copy exists, so the original may go to the Trash to free its name.
        let original = &group.inputs[i];
        if identity(&original.path)? != original.identity { return Err(format!("File changed since preview: {}", original.path.display())); }
        trasher(&original.path)?;
        journal.append(&Event::Trashed { group: g, index: i })?;
    }
    renamer(&temp, output)?;
    if identity(output)? != written { return Err(format!("Identity changed while committing {}.", output.display())); }
    sync_folder(output.parent().ok_or("No destination folder")?)?;
    journal.append(&Event::Output { group: g, index: o })
}

/// Undo partial work while every original is still in place. Only temporary files and
/// outputs that verify as copies of the intact originals are moved to the Trash.
fn rollback(record: &Record, trasher: &mut impl FnMut(&Path)->Result<()>) -> Result<()> {
    let method = record.header.method;
    let mut errors = Vec::new();
    for (g, group) in record.header.groups.iter().enumerate() {
        let originals = group.inputs.iter().all(|i| identity(&i.path).ok().as_ref() == Some(&i.identity));
        for (o, output) in group.outputs.iter().enumerate() {
            let temp = temp_path(&record.path, g, o, output);
            if fs::symlink_metadata(&temp).is_ok() {
                // If the original already went to the Trash, the temporary copy is the only one in place: keep it.
                if originals { if let Err(e) = trasher(&temp) { errors.push(e); } }
                else { errors.push(format!("Kept {} (verified copy) because its original is in the Trash; use Recover in History to finish.", temp.display())); }
            }
            if fs::symlink_metadata(output).is_ok() && originals && verify_output(method, group, o, output).is_ok() {
                if let Err(e) = trasher(output) { errors.push(e); }
            }
        }
    }
    if errors.is_empty() { Ok(()) } else { Err(errors.join("; ")) }
}

/// An original no longer at its path. After a capitalization-only ZIP rename, the old
/// spelling finds the new file on a case-insensitive disk, so identity decides.
fn input_gone(group: &Group, input: &Input) -> bool {
    match identity(&input.path) {
        Ok(id) => id != input.identity && group.outputs.iter().any(|o| same_name_ignoring_case(&input.path, o)),
        Err(_) => fs::symlink_metadata(&input.path).is_err(),
    }
}

/// Undo a finished ZIP rename: rebuild the ZIP under its old name with the old entry
/// names, the same verified way, then mark the original operation undone.
fn undo_rezip(lock: &Lock, folder: &Path, record: Record, trasher: &mut impl FnMut(&Path)->Result<()>) -> Result<String> {
    move_ops::ensure_no_pending(folder)?;
    let mut groups = Vec::new();
    for group in &record.header.groups {
        let current = &group.new_track;
        let back = &group.track;
        if !same_name_ignoring_case(current, back) && name_taken(back)? { return Err(format!("Can't undo: {} exists again.", back.display())); }
        let renames: Vec<(String, String)> = group.renames.iter().map(|(old, new)| (new.clone(), old.clone())).collect();
        let mut archive = zip::ZipArchive::new(open(current)?).map_err(|e| format!("Can't undo: cannot read {}: {e}", current.display()))?;
        for (name, _) in &renames { archive.by_name(name).map_err(|_| format!("Can't undo: {} no longer contains {name}.", current.display()))?; }
        groups.push(Group { track: current.clone(), new_track: back.clone(), inputs: vec![input(current)?], outputs: vec![back.clone()], entries: Vec::new(), renames });
    }
    let message = run_locked(lock, folder, Method::Rezip, groups, &mut move_ops::rename_exclusive, trasher)?;
    if message.contains(" stopped: ") { return Ok(message.replacen("ZIP rename", "Undo", 1)); }
    let file = OpenOptions::new().append(true).open(&record.path).map_err(|e| e.to_string())?;
    let mut journal = Journal { file, record };
    journal.state(State::Undone)?;
    Ok("Undo completed: the ZIP and the files inside have their old names again. The renamed copy is in the Trash.".into())
}

fn trash_inputs(journal: &mut Journal, trasher: &mut impl FnMut(&Path)->Result<()>, check_copied: bool) -> Result<usize> {
    let method = journal.record.header.method;
    let mut left = 0;
    for g in 0..journal.record.header.groups.len() {
        let group = journal.record.header.groups[g].clone();
        for (i, input) in group.inputs.iter().enumerate() {
            if fs::symlink_metadata(&input.path).is_err() || input_gone(&group, input) { continue; }
            let result = match identity(&input.path) {
                Ok(id) if id == input.identity => if check_copied { input_is_copied(method, &group, i) } else { Ok(()) }.and_then(|_| trasher(&input.path)),
                Ok(_) => Err(format!("{} changed after it was copied; left in place.", input.path.display())),
                Err(e) => Err(e),
            };
            match result {
                Ok(()) => journal.append(&Event::Trashed { group: g, index: i })?,
                Err(error) => { left += 1; journal.record.leftovers.push(error.clone()); journal.append(&Event::Leftover { group: g, index: i, error })?; },
            }
        }
    }
    Ok(left)
}

pub(crate) fn run_locked(_lock: &Lock, folder: &Path, method: Method, groups: Vec<Group>, renamer: &mut impl FnMut(&Path,&Path)->Result<()>, trasher: &mut impl FnMut(&Path)->Result<()>) -> Result<String> {
    let created = SystemTime::now().duration_since(UNIX_EPOCH).map_err(|e| e.to_string())?.as_secs();
    let count = groups.len();
    let mut journal = create(folder, Header { version: 1, created, method, groups })?;
    journal.state(State::Moving)?;
    let label = method.label();
    let work = (|| {
        for g in 0..journal.record.header.groups.len() {
            for o in 0..journal.record.header.groups[g].outputs.len() { produce(&mut journal, g, o, renamer, trasher)?; }
        }
        Ok::<_, String>(())
    })();
    if let Err(error) = work {
        let cleanup = journal.state(State::RollingBack).and_then(|_| rollback(&journal.record, trasher));
        return Ok(match cleanup.and_then(|_| journal.state(State::RolledBack)) {
            Ok(()) => format!("{label} stopped: {error}. Originals were not touched; partial new files went to the Trash."),
            Err(problem) => { let _ = journal.state(State::NeedsRecovery); format!("{label} stopped: {error}. Originals were not touched, but cleanup could not finish: {problem}. Review History.") },
        });
    }
    let left = trash_inputs(&mut journal, trasher, false)?;
    if left == 0 {
        journal.state(State::Completed)?;
        if method == Method::Rezip { return Ok(format!("Rename completed for {count} ZIP{}, including the MP3 and CDG inside. The old ZIP{} in the Trash; Undo is available in History.", if count == 1 { "" } else { "s" }, if count == 1 { " is" } else { "s are" })); }
        Ok(format!("{label} completed for {count} tracks. Verified new files are in place; originals are in the Trash."))
    } else {
        journal.state(State::CompletedWithLeftovers)?;
        Ok(format!("{label} completed for {count} tracks, but {left} originals could not go to the Trash and were left in place (both copies kept): {}", journal.record.leftovers.join("; ")))
    }
}

/// Recover an interrupted operation: roll back if every original is still present,
/// otherwise finish by trashing remaining originals that have verified copies.
pub fn recover(path: &Path, folder: &Path) -> Result<String> { recover_with(path, folder, &mut trash_file) }
fn recover_with(path: &Path, folder: &Path, trasher: &mut impl FnMut(&Path)->Result<()>) -> Result<String> {
    let _lock = move_ops::lock(folder)?;
    if path.parent().and_then(|p| p.canonicalize().ok()) != folder.canonicalize().ok() { return Err("Journal must be inside the app's operation folder.".into()); }
    let record = load_record(path)?;
    if record.header.method == Method::Rezip && record.state == State::Completed { return undo_rezip(&_lock, folder, record, trasher); }
    if !record.state.pending() { return Err("This operation does not need recovery.".into()); }
    let file = OpenOptions::new().append(true).open(path).map_err(|e| e.to_string())?;
    if record.warning.is_some() { move_ops::repair_torn_tail(path, folder, &file)?; }
    let mut journal = Journal { file, record };
    journal.state(State::NeedsRecovery)?;
    let any_missing = journal.record.header.groups.iter().any(|g| g.inputs.iter().any(|i| input_gone(g, i)));
    if !any_missing {
        rollback(&journal.record, trasher)?;
        journal.state(State::Recovered)?;
        return Ok("Recovered: the unfinished operation was rolled back. Originals were not touched; partial new files went to the Trash.".into());
    }
    // A ZIP rename stopped between trashing the original and committing its verified copy.
    for (g, group) in journal.record.header.groups.iter().enumerate() {
        if journal.record.header.method != Method::Rezip || fs::symlink_metadata(&group.outputs[0]).is_ok() { continue; }
        let temp = temp_path(path, g, 0, &group.outputs[0]);
        if fs::symlink_metadata(&temp).is_ok() && group.inputs.iter().all(|i| input_gone(group, i)) {
            verify_rezip_alone(group, &temp)?;
            move_ops::rename_exclusive(&temp, &group.outputs[0])?;
            sync_folder(group.outputs[0].parent().ok_or("No folder")?)?;
        }
    }
    for group in &journal.record.header.groups {
        if let Some(missing) = group.outputs.iter().find(|o| fs::symlink_metadata(o).is_err()) {
            return Err(format!("Cannot finish: {} is missing while an original is already in the Trash. Restore it from the Trash manually.", missing.display()));
        }
    }
    let left = trash_inputs(&mut journal, trasher, true)?;
    for (g, group) in journal.record.header.groups.clone().iter().enumerate() {
        for (o, output) in group.outputs.iter().enumerate() {
            let temp = temp_path(path, g, o, output);
            if fs::symlink_metadata(&temp).is_ok() { let _ = trasher(&temp); }
        }
    }
    journal.state(if left == 0 { State::Completed } else { State::CompletedWithLeftovers })?;
    Ok(if left == 0 { "Recovered: the operation was finished; originals with verified copies are in the Trash.".into() } else { format!("Recovered, but {left} originals were left in place.") })
}

fn spelled(path: &Path) -> bool {
    let (Some(folder), Some(name)) = (path.parent(), path.file_name()) else { return false };
    fs::read_dir(folder).map(|entries| entries.filter_map(|e| e.ok()).any(|e| e.file_name() == name)).unwrap_or(true)
}

/// Index redirects for finished conversions/copies: old track path → new file.
pub fn mappings(records: &[Record]) -> Vec<(PathBuf, PathBuf)> {
    let mut result = Vec::new();
    for record in records.iter().filter(|r| matches!(r.state, State::Completed | State::CompletedWithLeftovers | State::Recovered)) {
        for group in &record.header.groups {
            // Exact spelling: after a capitalization-only rename the old spelling still opens the new file.
            let old_gone = fs::symlink_metadata(&group.track).is_err() || !spelled(&group.track);
            if fs::symlink_metadata(&group.new_track).is_ok() && (old_gone || record.state == State::CompletedWithLeftovers) {
                result.push((group.track.clone(), group.new_track.clone()));
            }
        }
    }
    result
}

#[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
mod tests {
    use super::*;
    use crate::{move_plan::plan_moves, Track};
    struct Fixture { _dir: tempfile::TempDir, songs: PathBuf, journals: PathBuf, trash: PathBuf }
    impl Fixture {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let songs = dir.path().join("songs"); let trash = dir.path().join("trash");
            fs::create_dir(&songs).unwrap(); fs::create_dir(&trash).unwrap();
            let songs = songs.canonicalize().unwrap();
            Self { journals: dir.path().join("journals"), _dir: dir, songs, trash }
        }
        fn trasher(&self) -> impl FnMut(&Path) -> Result<()> + '_ {
            let mut n = 0;
            move |path: &Path| { n += 1; fs::rename(path, self.trash.join(format!("{n}-{}", path.file_name().unwrap().to_string_lossy()))).map_err(|e| e.to_string()) }
        }
        fn trashed(&self) -> usize { fs::read_dir(&self.trash).unwrap().count() }
        fn pair(&self, stem: &str) -> PathBuf {
            fs::write(self.songs.join(format!("{stem}.mp3")), format!("audio {stem}")).unwrap();
            let cdg = self.songs.join(format!("{stem}.cdg")); fs::write(&cdg, format!("graphics {stem}")).unwrap(); cdg
        }
    }
    fn unzip_bytes(path: &Path) -> Vec<(String, Vec<u8>)> {
        let mut archive = zip::ZipArchive::new(File::open(path).unwrap()).unwrap();
        let mut out: Vec<_> = (0..archive.len()).map(|i| { let mut e = archive.by_index(i).unwrap(); let mut b = Vec::new(); e.read_to_end(&mut b).unwrap(); (e.name().to_owned(), b) }).collect();
        out.sort(); out
    }
    fn make_zip(path: &Path, entries: &[(&str, &[u8])]) {
        let mut zip = zip::ZipWriter::new(File::create(path).unwrap());
        for (name, data) in entries { zip.start_file(*name, zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated)).unwrap(); zip.write_all(data).unwrap(); }
        zip.finish().unwrap();
    }
    fn exact_names(folder: &Path) -> Vec<String> {
        let mut v: Vec<_> = fs::read_dir(folder).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect(); v.sort(); v
    }
    #[test]
    fn zip_rename_renames_the_files_inside_and_undoes() {
        let f = Fixture::new();
        let old = f.songs.join("D1 - A - Old.zip");
        make_zip(&old, &[("D1 - A - Old.mp3", b"audio"), ("D1 - A - Old.cdg", b"graphics"), ("notes.txt", b"kept")]);
        let plan = plan_rezip(&[(old.clone(), "D1 - A - New.zip".into())]);
        assert_eq!(plan.ready(), 1, "{:?}", plan.groups[0].notes);
        let message = apply_with(&plan, &f.journals, &mut move_ops::rename_exclusive, &mut f.trasher()).unwrap();
        assert!(message.contains("completed"), "{message}");
        let new = f.songs.join("D1 - A - New.zip");
        assert_eq!(unzip_bytes(&new), vec![("D1 - A - New.cdg".into(), b"graphics".to_vec()), ("D1 - A - New.mp3".into(), b"audio".to_vec()), ("notes.txt".into(), b"kept".to_vec())]);
        assert!(!old.exists()); assert_eq!(f.trashed(), 1);
        let history = history_unlocked(&f.journals);
        assert!(mappings(&history.records).contains(&(old.clone(), new.clone())));
        // Undo rebuilds the old ZIP with the old names inside.
        let message = recover_with(&history.records[0].path, &f.journals, &mut f.trasher()).unwrap();
        assert!(message.starts_with("Undo completed"), "{message}");
        assert_eq!(unzip_bytes(&old), vec![("D1 - A - Old.cdg".into(), b"graphics".to_vec()), ("D1 - A - Old.mp3".into(), b"audio".to_vec()), ("notes.txt".into(), b"kept".to_vec())]);
        assert!(!new.exists());
        let history = history_unlocked(&f.journals);
        assert!(history.records.iter().any(|r| r.state == State::Undone));
        assert!(!mappings(&history.records).contains(&(old.clone(), new.clone())));
        assert!(exact_names(&f.songs).iter().all(|n| !n.starts_with(".kfm")));
    }
    #[test]
    fn capitalization_only_zip_rename_replaces_its_original() {
        let f = Fixture::new();
        let old = f.songs.join("KV1 - ACDC - Rock 'n' Roll Dream.zip");
        make_zip(&old, &[("KV1 - ACDC - Rock 'n' Roll Dream.mp3", b"audio"), ("KV1 - ACDC - Rock 'n' Roll Dream.cdg", b"graphics")]);
        let plan = plan_rezip(&[(old.clone(), "KV1 - ACDC - Rock 'N' Roll Dream.zip".into())]);
        assert_eq!(plan.ready(), 1, "{:?}", plan.groups[0].notes);
        let message = apply_with(&plan, &f.journals, &mut move_ops::rename_exclusive, &mut f.trasher()).unwrap();
        assert!(message.contains("completed"), "{message}");
        assert_eq!(exact_names(&f.songs), vec!["KV1 - ACDC - Rock 'N' Roll Dream.zip".to_owned()]);
        let new = f.songs.join("KV1 - ACDC - Rock 'N' Roll Dream.zip");
        assert_eq!(unzip_bytes(&new)[1].0, "KV1 - ACDC - Rock 'N' Roll Dream.mp3");
        assert!(mappings(&history_unlocked(&f.journals).records).contains(&(old, new)));
    }
    #[test]
    fn zip_entry_rules_follow_the_python_app() {
        let f = Fixture::new();
        let z = f.songs.join("X.zip");
        make_zip(&z, &[("abc.mp3", b"a"), ("abc.cdg", b"b")]);
        assert_eq!(zip_entry_renames(&z, "Y").unwrap(), vec![("abc.mp3".into(), "Y.mp3".into()), ("abc.cdg".into(), "Y.cdg".into())], "the only pair is used");
        make_zip(&z, &[("a.mp3", b"a"), ("a.cdg", b"b"), ("b.mp3", b"a"), ("b.cdg", b"b")]);
        assert!(zip_entry_renames(&z, "Y").unwrap().is_empty(), "two pairs, neither named like the ZIP");
        make_zip(&z, &[("x.mp3", b"a"), ("X.cdg", b"b"), ("b.mp3", b"a"), ("b.cdg", b"b")]);
        assert_eq!(zip_entry_renames(&z, "Y").unwrap().len(), 2, "the pair named like the ZIP");
        make_zip(&z, &[("X.mp3", b"a"), ("X.cdg", b"b"), ("y.MP3", b"c")]);
        assert!(zip_entry_renames(&z, "Y").is_err(), "a file inside already has the new name");
        assert_eq!(plan_rezip(&[(z.clone(), "Y.zip".into())]).groups[0].state, GroupState::Blocked);
    }
    #[test]
    fn zip_then_unzip_round_trips_contents() {
        let f = Fixture::new(); let cdg = f.pair("D1 - Artist - Song");
        let plan = plan(Method::Zip, &[cdg.clone()]);
        assert_eq!(plan.ready(), 1);
        let message = apply_with(&plan, &f.journals, &mut move_ops::rename_exclusive, &mut f.trasher()).unwrap();
        assert!(message.contains("completed"), "{message}");
        let zip = cdg.with_extension("zip");
        assert_eq!(unzip_bytes(&zip), vec![("D1 - Artist - Song.cdg".into(), b"graphics D1 - Artist - Song".to_vec()), ("D1 - Artist - Song.mp3".into(), b"audio D1 - Artist - Song".to_vec())]);
        assert!(!cdg.exists()); assert_eq!(f.trashed(), 2);
        assert!(mappings(&history_unlocked(&f.journals).records).contains(&(cdg.clone(), zip.clone())));
        let plan = super::plan(Method::Unzip, &[zip.clone()]);
        assert_eq!(plan.ready(), 1, "{:?}", plan.groups[0].notes);
        apply_with(&plan, &f.journals, &mut move_ops::rename_exclusive, &mut f.trasher()).unwrap();
        assert_eq!(fs::read(&cdg).unwrap(), b"graphics D1 - Artist - Song");
        assert_eq!(fs::read(cdg.with_extension("mp3")).unwrap(), b"audio D1 - Artist - Song");
        assert!(!zip.exists());
        assert!(fs::read_dir(&f.songs).unwrap().all(|e| !e.unwrap().file_name().to_string_lossy().starts_with(".kfm")));
    }
    #[test]
    fn unzip_refuses_archives_with_extra_files_or_two_songs() {
        let f = Fixture::new();
        for (name, entries) in [("extra.zip", vec!["a.mp3","a.cdg","notes.txt"]), ("two.zip", vec!["a.mp3","a.cdg","b.mp3","b.cdg"])] {
            let path = f.songs.join(name);
            let mut zip = zip::ZipWriter::new(File::create(&path).unwrap());
            for entry in entries { zip.start_file(entry, zip::write::SimpleFileOptions::default()).unwrap(); zip.write_all(b"x").unwrap(); }
            zip.finish().unwrap();
            assert_eq!(plan(Method::Unzip, &[path]).groups[0].state, GroupState::Blocked);
        }
    }
    #[test]
    fn failed_cleanup_never_trashes_the_only_copy() {
        // The audit's P1: deleting the CDG failed after the MP3 was gone, then the ZIP was deleted too.
        let f = Fixture::new(); let cdg = f.pair("Song");
        let plan = plan(Method::Zip, &[cdg.clone()]);
        let mut real = f.trasher();
        let mut trasher = |p: &Path| if p.extension().is_some_and(|e| e == "cdg") { Err("injected trash failure".into()) } else { real(p) };
        let message = apply_with(&plan, &f.journals, &mut move_ops::rename_exclusive, &mut trasher).unwrap();
        assert!(message.contains("left in place"), "{message}");
        assert!(cdg.exists()); assert!(cdg.with_extension("zip").exists());
        assert_eq!(history_unlocked(&f.journals).records[0].state, State::CompletedWithLeftovers);
    }
    #[test]
    fn commit_failure_rolls_back_and_keeps_originals() {
        let f = Fixture::new(); let cdg = f.pair("Song");
        let plan = plan(Method::Zip, &[cdg.clone()]);
        let message = apply_with(&plan, &f.journals, &mut |_, _| Err("injected rename failure".into()), &mut f.trasher()).unwrap();
        assert!(message.contains("stopped"), "{message}");
        assert_eq!(fs::read(&cdg).unwrap(), b"graphics Song");
        assert!(!cdg.with_extension("zip").exists());
        assert_eq!(history_unlocked(&f.journals).records[0].state, State::RolledBack);
    }
    #[test]
    fn interrupted_after_commit_recovers_by_rolling_back() {
        let f = Fixture::new(); let cdg = f.pair("Song");
        let groups: Vec<_> = plan(Method::Zip, &[cdg.clone()]).groups.into_iter().filter_map(|g| g.group).collect();
        let lock = move_ops::lock(&f.journals).unwrap();
        let mut journal = create(&f.journals, Header { version: 1, created: 0, method: Method::Zip, groups }).unwrap();
        journal.state(State::Moving).unwrap();
        produce(&mut journal, 0, 0, &mut move_ops::rename_exclusive, &mut f.trasher()).unwrap();
        let path = journal.record.path.clone(); drop(journal); drop(lock);
        assert!(history_unlocked(&f.journals).records[0].state.pending());
        recover_with(&path, &f.journals, &mut f.trasher()).unwrap();
        assert!(cdg.exists() && cdg.with_extension("mp3").exists() && !cdg.with_extension("zip").exists());
    }
    #[test]
    fn interrupted_while_trashing_recovers_by_finishing() {
        let f = Fixture::new(); let cdg = f.pair("Song");
        let groups: Vec<_> = plan(Method::Zip, &[cdg.clone()]).groups.into_iter().filter_map(|g| g.group).collect();
        let lock = move_ops::lock(&f.journals).unwrap();
        let mut journal = create(&f.journals, Header { version: 1, created: 0, method: Method::Zip, groups }).unwrap();
        journal.state(State::Moving).unwrap();
        produce(&mut journal, 0, 0, &mut move_ops::rename_exclusive, &mut f.trasher()).unwrap();
        let mut trasher = f.trasher();
        trasher(&cdg.with_extension("mp3")).unwrap();
        let path = journal.record.path.clone(); drop(journal); drop(lock);
        recover_with(&path, &f.journals, &mut trasher).unwrap();
        assert!(!cdg.exists() && cdg.with_extension("zip").exists());
        assert_eq!(history_unlocked(&f.journals).records[0].state, State::Completed);
    }
    #[test]
    fn cross_drive_copy_path_verifies_then_trashes() {
        // Exercise the copy method directly; real cross-device tests need two volumes.
        let f = Fixture::new(); let cdg = f.pair("Song");
        let dest = f._dir.path().join("dest"); fs::create_dir(&dest).unwrap(); let dest = dest.canonicalize().unwrap();
        let plan = plan_moves(&[Track::from_path(cdg.clone())], &dest);
        let group = Group { track: cdg.clone(), new_track: dest.join("Song.cdg"),
            inputs: plan.groups[0].files.iter().map(|p| Input { path: p.source.clone(), identity: p.identity.clone().unwrap() }).collect(),
            outputs: plan.groups[0].files.iter().map(|p| p.destination.clone()).collect(), entries: vec![], renames: vec![] };
        let lock = move_ops::lock(&f.journals).unwrap();
        let message = run_locked(&lock, &f.journals, Method::Copy, vec![group], &mut move_ops::rename_exclusive, &mut f.trasher()).unwrap();
        assert!(message.contains("completed"), "{message}");
        assert_eq!(fs::read(dest.join("Song.cdg")).unwrap(), b"graphics Song");
        assert_eq!(fs::read(dest.join("Song.mp3")).unwrap(), b"audio Song");
        assert!(!cdg.exists()); assert_eq!(f.trashed(), 2);
    }
}
