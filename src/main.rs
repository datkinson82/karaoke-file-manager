use eframe::egui;
use egui_extras::{Column, TableBuilder};
use karaoke_file_manager::{
    check_health, decode_library, export_csv, kind_for, missing_tracks, pattern_for, scan_roots_controlled, songbook,
    duplicates::{self, DuplicateGroup}, edits::{self, BulkRule, Scope}, inspect::{self, FileDetails},
    move_ops::{self, OpKind, Snapshot, State}, move_plan::{self, FileState, MovePlan, RenameRequest},
    transform_ops::{self, GroupState, Method, TransformPlan},
    HealthKind, HealthReport, Library, Pattern, Root, ScanResult, Track, WorkProgress,
};
mod theme;
use std::{collections::{HashMap, HashSet}, fs, io::Write, path::PathBuf, sync::{mpsc, Arc, Mutex, atomic::{AtomicBool, Ordering}}};

enum PathAction { Details(PathBuf), Reveal(PathBuf), Copy(PathBuf) }
enum InspectResult { Details(FileDetails), Message(String), Error(String) }

fn path_menu(ui: &mut egui::Ui, path: &std::path::Path) -> Option<PathAction> {
    let mut action = None;
    for (label, kind) in [("Details…", 0), ("Reveal in Finder / Explorer", 1), ("Copy path", 2)] {
        if ui.button(label).clicked() {
            action = Some(match kind { 0 => PathAction::Details(path.into()), 1 => PathAction::Reveal(path.into()), 2 => PathAction::Copy(path.into()), _ => unreachable!() });
            ui.close();
        }
    }
    action
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum TrackAction { Play, Rename, ChangeArtist, ChangeTitle, AddThe, RemoveThe, FindReplace, Bulk, Prefix, Zip, Unzip, Move, RemoveFromLibrary }

/// Shared right-click actions for the main list and the duplicates window.
fn track_menu(ui: &mut egui::Ui, selected: usize, busy: bool) -> Option<TrackAction> {
    let mut chosen = None;
    let some = selected > 0 && !busy;
    let mut item = |ui: &mut egui::Ui, label: &str, enabled: bool, action: TrackAction| {
        if ui.add_enabled(enabled, egui::Button::new(label)).clicked() { chosen = Some(action); ui.close(); }
    };
    item(ui, "Play", selected == 1, TrackAction::Play);
    ui.separator();
    item(ui, "Rename…", selected == 1 && !busy, TrackAction::Rename);
    item(ui, "Bulk rename…", some, TrackAction::Bulk);
    item(ui, "Find/Replace…", some, TrackAction::FindReplace);
    item(ui, "Change artist…", some, TrackAction::ChangeArtist);
    item(ui, "Change title…", some, TrackAction::ChangeTitle);
    item(ui, "Add 'The' to artist", some, TrackAction::AddThe);
    item(ui, "Remove 'The' from artist", some, TrackAction::RemoveThe);
    item(ui, "Add filename prefix…", some, TrackAction::Prefix);
    ui.separator();
    item(ui, "Zip", some, TrackAction::Zip);
    item(ui, "Unzip", some, TrackAction::Unzip);
    item(ui, "Move…", some, TrackAction::Move);
    ui.separator();
    item(ui, "Remove from library (files kept)", selected > 0, TrackAction::RemoveFromLibrary);
    chosen
}

/// Click selection shared by both lists: plain, Command/Control toggle, Shift range.
fn select_in(selection: &mut HashSet<PathBuf>, anchor: &mut Option<PathBuf>, order: &[PathBuf], path: PathBuf, range: bool, toggle: bool, right: bool) {
    if right && selection.contains(&path) { return; }
    if range {
        let from = anchor.as_ref().and_then(|p| order.iter().position(|o| o == p));
        let to = order.iter().position(|o| *o == path);
        if let (Some(a), Some(b)) = (from, to) {
            if !toggle { selection.clear(); }
            selection.extend(order[a.min(b)..=a.max(b)].iter().cloned());
            return;
        }
    }
    if toggle && !right { if !selection.remove(&path) { selection.insert(path.clone()); } }
    else { selection.clear(); selection.insert(path.clone()); }
    *anchor = Some(path);
}

/// A previewed change waiting for confirmation. A rename batch that includes ZIPs whose
/// MP3/CDG inside must be renamed too is `Both`: plain renames, then ZIP rebuilds.
enum Review { Files(MovePlan), Transform(TransformPlan), Both(MovePlan, TransformPlan) }
impl Review {
    fn renaming(&self) -> bool {
        match self { Review::Files(p) => p.kind == OpKind::Rename, Review::Transform(p) => p.method == Method::Rezip, Review::Both(..) => true }
    }
    fn title(&self) -> &'static str {
        if self.renaming() { return "Review rename"; }
        match self {
            Review::Files(_) => "Review move",
            Review::Transform(p) if p.method == Method::Zip => "Review zip", _ => "Review unzip",
        }
    }
    fn confirm_label(&self) -> &'static str {
        if self.renaming() { return "Confirm rename"; }
        match self {
            Review::Files(_) => "Confirm move",
            Review::Transform(p) if p.method == Method::Zip => "Confirm zip", _ => "Confirm unzip",
        }
    }
    fn explanation(&self) -> &'static str {
        match self {
            Review::Files(p) if p.kind == OpKind::Move => "Same-drive files are moved by rename and can be undone in History. Files going to another drive are copied, verified byte-for-byte, then the originals go to the Trash. MP3/CDG pairs move together.",
            Review::Files(_) => "MP3/CDG partners are renamed together and can be undone in History. Filenames follow each folder's naming layout.",
            Review::Transform(p) if p.method == Method::Zip => "Each MP3+G pair is packed into a new ZIP beside it. The ZIP is reopened and checked against both files before the CDG and MP3 go to the Trash.",
            Review::Transform(p) if p.method == Method::Unzip => "Each ZIP's single MP3+G pair is extracted beside it with the ZIP's name. Both files are checked against the archive before the ZIP goes to the Trash.",
            _ => "MP3/CDG partners are renamed together. ZIPs are rebuilt under the new name with the MP3 and CDG inside renamed to match (contents copied exactly, not recompressed), checked against the original, then the original ZIP goes to the Trash. All of it can be undone in History.",
        }
    }
    /// (tracks changing, tracks blocked, tracks total)
    fn counts(&self) -> (usize, usize, usize) {
        let files = |p: &MovePlan| (p.changing_groups(), p.blocked_groups(), p.groups.len());
        let zips = |p: &TransformPlan| (p.ready(), p.blocked(), p.groups.len());
        match self {
            Review::Files(p) => files(p), Review::Transform(p) => zips(p),
            Review::Both(a, b) => { let (x, y) = (files(a), zips(b)); (x.0 + y.0, x.1 + y.1, x.2 + y.2) },
        }
    }
    /// The tracks this preview blocked (each MoveGroup's or PlanGroup's track).
    fn blocked_tracks(&self) -> Vec<PathBuf> {
        let files = |p: &MovePlan| p.groups.iter().filter(|g| !g.problems.is_empty() || g.files.iter().any(|f| f.state == FileState::Blocked)).map(|g| g.track.clone()).collect::<Vec<_>>();
        let zips = |p: &TransformPlan| p.groups.iter().filter(|g| g.state == GroupState::Blocked).map(|g| g.track.clone()).collect::<Vec<_>>();
        match self { Review::Files(p) => files(p), Review::Transform(p) => zips(p), Review::Both(a, b) => { let mut v = files(a); v.extend(zips(b)); v } }
    }
    fn errors(&self) -> Vec<String> {
        match self { Review::Files(p) => p.errors.clone(), Review::Transform(p) => p.errors.clone(), Review::Both(a, b) => a.errors.iter().chain(&b.errors).cloned().collect() }
    }
    /// Status, source, destination, notes, plus full paths for hover text.
    fn rows(&self) -> Vec<[String; 6]> {
        let name = |p: &std::path::Path| p.file_name().unwrap_or_default().to_string_lossy().into_owned();
        let full = |p: &std::path::Path| p.display().to_string();
        let file_rows = |plan: &MovePlan| -> Vec<[String; 6]> { plan.groups.iter().flat_map(|g| g.files.iter().map(move |f| {
                let notes = std::iter::once(f.note.as_str()).chain(g.problems.iter().map(String::as_str)).filter(|s| !s.is_empty()).collect::<Vec<_>>().join("; ");
                let (source, destination) = if plan.kind == OpKind::Rename { (name(&f.source), name(&f.destination)) } else { (full(&f.source), full(&f.destination)) };
                [f.state.label().to_owned(), source, destination, notes, full(&f.source), full(&f.destination)]
            })).chain(plan.groups.iter().filter(|g| g.files.is_empty()).map(|g| ["Blocked".into(), name(&g.track), String::new(), g.problems.join("; "), full(&g.track), String::new()])).collect() };
        let zip_rows = |plan: &TransformPlan| -> Vec<[String; 6]> { plan.groups.iter().map(|g| {
                let (sources, outputs) = match &g.group {
                    Some(group) => (group.inputs.iter().map(|i| name(&i.path)).collect::<Vec<_>>().join(" + "), group.outputs.iter().map(|o| name(o)).collect::<Vec<_>>().join(" + ")),
                    None => (name(&g.track), String::new()),
                };
                [g.state.label().to_owned(), sources, outputs, g.notes.join(" "), full(&g.track), g.group.as_ref().map(|x| full(&x.new_track)).unwrap_or_default()]
            }).collect() };
        match self {
            Review::Files(plan) => file_rows(plan),
            Review::Transform(plan) => zip_rows(plan),
            Review::Both(a, b) => { let mut rows = file_rows(a); rows.extend(zip_rows(b)); rows },
        }
    }
}
struct ReviewReady { review: Review, summary: Option<String> }
/// Files in a preview that are locked: the files it would rename, move, zip or unzip, and their MP3/CDG partners.
fn locked_files(review: &Review) -> Vec<PathBuf> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    let mut files = |p: &MovePlan| candidates.extend(p.groups.iter().flat_map(|g| g.files.iter().map(|f| f.source.clone()).chain(std::iter::once(g.track.clone()))));
    match review { Review::Files(p) | Review::Both(p, _) => files(p), Review::Transform(_) => () }
    if let Review::Transform(t) | Review::Both(_, t) = review {
        for group in &t.groups {
            candidates.push(group.track.clone());
            candidates.extend(inspect::related_files(&group.track).unwrap_or_default());
        }
    }
    let mut seen = HashSet::new();
    candidates.into_iter().filter(|p| seen.insert(p.clone()) && move_ops::is_locked(p)).collect()
}
/// A track's folder and lowercase name without extension, so an MP3/CDG pair
/// counts as one track (casing repair plans the MP3 of a selected CDG).
fn track_key(path: &std::path::Path) -> (Option<PathBuf>, String) {
    (path.parent().map(PathBuf::from), path.file_stem().unwrap_or_default().to_string_lossy().to_lowercase())
}
#[derive(Clone)]
enum PlanJob { Move { tracks: Vec<Track>, destination: PathBuf }, Rename { requests: Vec<RenameRequest>, unchanged: usize, label: String }, Casing(Vec<Track>), Transform(Method, Vec<PathBuf>) }
impl PlanJob {
    /// The same job without `blocked` tracks, and how many tracks are left.
    fn without(self, blocked: &[PathBuf]) -> (PlanJob, usize) {
        let keys: HashSet<_> = blocked.iter().map(|p| track_key(p)).collect();
        let keep = |p: &std::path::Path| !keys.contains(&track_key(p));
        match self {
            PlanJob::Move { mut tracks, destination } => { tracks.retain(|t| keep(&t.path)); let n = tracks.len(); (PlanJob::Move { tracks, destination }, n) },
            PlanJob::Rename { mut requests, unchanged, label } => { requests.retain(|r| keep(&r.path)); let n = requests.len(); (PlanJob::Rename { requests, unchanged, label }, n) },
            PlanJob::Casing(mut tracks) => { tracks.retain(|t| keep(&t.path)); let n = tracks.len(); (PlanJob::Casing(tracks), n) },
            PlanJob::Transform(method, mut paths) => { paths.retain(|p| keep(p)); let n = paths.len(); (PlanJob::Transform(method, paths), n) },
        }
    }
}

/// Input dialogs for the rename tools and confirmations.
enum Edit {
    Rename { path: PathBuf, disc: String, artist: String, title: String, confirming: bool },
    SetField { title_field: bool, value: String, tracks: Vec<Track> },
    FindReplace { tracks: Vec<Track>, find: String, replace: String, scope: Scope },
    Bulk { tracks: Vec<Track>, rule: BulkRule, disc: bool, artist: bool, title: bool },
    Prefix { tracks: Vec<Track>, prefix: String },
    ClearLibrary,
}
impl Edit {
    fn title(&self) -> String {
        match self {
            Edit::Rename { .. } => "Rename track".into(),
            Edit::SetField { title_field, tracks, .. } => format!("Change {} ({} selected)", if *title_field { "title" } else { "artist" }, tracks.len()),
            Edit::FindReplace { tracks, .. } => format!("Find/Replace ({} selected)", tracks.len()),
            Edit::Bulk { tracks, .. } => format!("Bulk rename ({} selected)", tracks.len()),
            Edit::Prefix { tracks, .. } => format!("Add filename prefix ({} selected)", tracks.len()),
            Edit::ClearLibrary => "Clear library".into(),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Default)]
enum View { #[default] Library, Duplicates }

struct EngineMessage { snapshot: Snapshot, message: Option<String> }

#[derive(Clone, Copy, PartialEq, Eq)]
enum Work { Scan, Health, Duplicates }
enum WorkResult { Scan(ScanResult), Health(HealthReport), Duplicates(Option<Vec<DuplicateGroup>>) }

#[derive(Default)]
struct Manager {
    tracks: Vec<Track>,
    path_index: HashMap<PathBuf, usize>,
    selection: HashSet<PathBuf>,
    selection_anchor: Option<PathBuf>,
    scroll_to: Option<usize>,
    plan_receiver: Option<mpsc::Receiver<(ReviewReady, Vec<PathBuf>)>>,
    last_plan_job: Option<PlanJob>,
    /// Locked files in the current preview, which Unlock clears.
    review_locked: Vec<PathBuf>,
    review: Option<Review>,
    review_summary: Option<String>,
    review_open: bool,
    review_confirmed: bool,
    /// A single rename confirmed in its dialog: apply when its checks come back clean.
    apply_when_ready: bool,
    /// A file change that stopped, shown in a popup so it can't be missed.
    alert: Option<String>,
    edit: Option<Edit>,
    journal_folder: Option<PathBuf>,
    history: move_ops::History,
    transforms: transform_ops::History,
    history_open: bool,
    history_requested: bool,
    engine_receiver: Option<mpsc::Receiver<EngineMessage>>,
    operation_running: bool,
    restore_confirmation: Option<PathBuf>,
    inspect_receiver: Option<mpsc::Receiver<InspectResult>>,
    detail_track: Option<Track>,
    detail_data: Option<FileDetails>,
    details_open: bool,
    roots: Vec<Root>,
    incomplete_only: bool,
    query: String,
    visible: Vec<usize>,
    sort_column: usize,
    reverse: bool,
    receiver: Option<mpsc::Receiver<WorkResult>>,
    work: Option<Work>,
    cancel: Arc<AtomicBool>,
    progress: Arc<Mutex<WorkProgress>>,
    health: Option<HealthReport>,
    health_open: bool,
    health_query: String,
    health_kind: Option<HealthKind>,
    dup_groups: Option<Vec<DuplicateGroup>>,
    view: View,
    dup_needs_fix: bool,
    /// Groups that differ only by capitals don't count as needs-fixing.
    dup_ignore_case: bool,
    dup_similar_artist: bool,
    dup_similar_title: bool,
    /// For each visible row in the duplicates view: its group and whether it starts the group.
    row_group: Vec<(usize, bool)>,
    notice: String,
    warnings: Vec<String>,
    /// Check for files moved or deleted outside the app when next idle.
    prune_due: bool,
    prune_receiver: Option<mpsc::Receiver<Vec<PathBuf>>>,
    last_prune: Option<std::time::Instant>,
    was_focused: bool,
}
impl Manager {
    fn busy(&self) -> bool { self.engine_receiver.is_some() || self.receiver.is_some() || self.plan_receiver.is_some() || self.operation_running }
    fn pending(&self) -> bool {
        self.history.records.iter().any(|r| r.state.pending()) || !self.history.errors.is_empty()
            || self.transforms.records.iter().any(|r| r.state.pending()) || !self.transforms.errors.is_empty()
    }
    fn track(&self, path: &PathBuf) -> Option<&Track> { self.path_index.get(path).and_then(|&i| self.tracks.get(i)) }
    fn selected_tracks(&self) -> Vec<Track> { self.visible.iter().map(|&i| &self.tracks[i]).filter(|t| self.selection.contains(&t.path)).cloned().collect() }

    // ---------- file operations ----------

    fn load_move_history(&mut self, ctx: &egui::Context) {
        if self.engine_receiver.is_some() { return; }
        let Some(folder) = self.journal_folder.clone() else { return; };
        let (send,receive) = mpsc::channel(); self.engine_receiver = Some(receive);
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let _ = send.send(EngineMessage { snapshot: move_ops::snapshot(&folder), message: None });
            ctx.request_repaint();
        });
    }
    fn apply_engine_message(&mut self, message: EngineMessage) {
        let paths: HashMap<_,_> = message.snapshot.mappings.into_iter().collect();
        let mut updated = Vec::new(); let mut unchanged = Vec::new();
        for mut track in self.tracks.drain(..) {
            if let Some(path) = paths.get(&track.path) {
                let renamed = track.path.file_name() != path.file_name();
                track.path = path.clone();
                track.kind = kind_for(path);
                let pattern = pattern_for(&self.roots, path);
                // A renamed file's fields come from its new name; moved files keep theirs until a rescan.
                if renamed && pattern != Pattern::FileMetadata {
                    let fresh = Track::from_pattern(path.clone(), pattern);
                    (track.disc_id, track.artist, track.title) = (fresh.disc_id, fresh.artist, fresh.title);
                }
                updated.push(track);
            } else { unchanged.push(track); }
        }
        let changed = !updated.is_empty();
        updated.extend(unchanged); self.tracks = updated;
        if changed {
            // A migrated track wins over an old stale index entry for its target.
            let mut seen = HashSet::new(); self.tracks.retain(|t| seen.insert(t.path.clone()));
            let follow = |set: &mut HashSet<PathBuf>| { *set = set.drain().map(|p| paths.get(&p).cloned().unwrap_or(p)).collect(); };
            follow(&mut self.selection);
            self.selection_anchor = None; self.health = None;
            if let Some(groups) = &mut self.dup_groups {
                for path in groups.iter_mut().flat_map(|g| g.paths.iter_mut()) { if let Some(new) = paths.get(path) { *path = new.clone(); } }
                // Two entries can now name the same file (e.g. a stale entry for the new name): keep one,
                // and keep what's left of a group on screen until the next Find duplicates.
                for group in groups.iter_mut() { let mut seen = HashSet::new(); group.paths.retain(|p| seen.insert(p.clone())); }
                groups.retain(|g| !g.paths.is_empty());
            }
            self.details_open = false; self.detail_data = None;
            self.refresh();
            self.prune_due = true;
        }
        self.history = message.snapshot.moves;
        self.transforms = message.snapshot.transforms;
        if let Some(text) = message.message {
            if text.contains(" stopped: ") { self.alert = Some(text.clone()); }
            self.notice = text; self.review = None; self.review_open = false;
        }
        if self.pending() { self.history_open = true; }
    }
    fn run_file_operation(&mut self, ctx: &egui::Context, restore: Option<PathBuf>) {
        if self.busy() { return; }
        let Some(folder) = self.journal_folder.clone() else { self.notice = "No operation journal folder is available; file changes are disabled.".into(); return; };
        let review = if restore.is_none() {
            if !self.review_confirmed { return; }
            match self.review.take() { Some(review) => Some(review), None => return }
        } else { None };
        let (send,receive) = mpsc::channel(); self.engine_receiver = Some(receive);
        self.operation_running = true; self.restore_confirmation = None; self.review_confirmed = false; self.review_open = false;
        self.notice = "Applying journalled file operation. Please keep the app open…".into();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let result = match (restore, review) {
                (Some(path), _) if transform_ops::is_transform_journal(&path) => transform_ops::recover(&path, &folder),
                (Some(path), _) => move_ops::recover(&path, &folder).map(|o| o.message),
                (None, Some(Review::Files(plan))) => move_ops::apply(&plan, &folder).map(|o| o.message),
                (None, Some(Review::Transform(plan))) => transform_ops::apply(&plan, &folder),
                (None, Some(Review::Both(files, zips))) => move_ops::apply(&files, &folder).map(|o| o.message).and_then(|first| {
                    if first.contains(" stopped: ") { return Ok(format!("{first} The ZIP renames were not started.")); }
                    transform_ops::apply(&zips, &folder).map(|second| format!("{first} {second}"))
                }),
                (None, None) => Err("Nothing to apply.".into()),
            };
            let message = match result { Ok(message) => message, Err(error) => format!("Operation stopped: {error}") };
            let _ = send.send(EngineMessage { snapshot: move_ops::snapshot(&folder), message: Some(message) });
            ctx.request_repaint();
        });
    }
    fn start_plan(&mut self, job: PlanJob, ctx: &egui::Context) {
        if self.busy() { self.notice = "Please wait for the current task to finish.".into(); return; }
        self.last_plan_job = Some(job.clone());
        let (send, receive) = mpsc::channel();
        self.plan_receiver = Some(receive);
        self.notice = "Preparing preview… nothing has changed yet.".into();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let ready = match job {
                PlanJob::Move { tracks, destination } => ReviewReady { review: Review::Files(move_plan::plan_moves(&tracks, &destination)), summary: None },
                PlanJob::Rename { requests, unchanged, label } => {
                    let summary = format!("{label}: {} tracks get new filenames; {unchanged} already match.", requests.len());
                    // ZIPs whose MP3/CDG inside would keep the old name are rebuilt instead of just renamed.
                    let (zips, plain): (Vec<_>, Vec<_>) = requests.into_iter().partition(|r| {
                        r.path.extension().is_some_and(|e| e.eq_ignore_ascii_case("zip"))
                            && transform_ops::zip_entry_renames(&r.path, &std::path::Path::new(&r.new_name).file_stem().unwrap_or_default().to_string_lossy()).is_ok_and(|v| !v.is_empty())
                    });
                    let zips: Vec<(PathBuf, String)> = zips.into_iter().map(|r| (r.path, r.new_name)).collect();
                    let review = match (plain.is_empty(), zips.is_empty()) {
                        (_, true) => Review::Files(move_plan::plan_renames(&plain)),
                        (true, false) => Review::Transform(transform_ops::plan_rezip(&zips)),
                        (false, false) => Review::Both(move_plan::plan_renames(&plain), transform_ops::plan_rezip(&zips)),
                    };
                    ReviewReady { review, summary: Some(summary) }
                },
                PlanJob::Casing(tracks) => {
                    let (plan, s) = move_plan::plan_casing_repair(&tracks);
                    let mut summary = format!("Repair MP3 pair casing: checked {} CDGs • {} already correct • {} without an MP3 • {} with several possible MP3s • {} to repair.", s.checked, s.already, s.no_pair, s.ambiguous, plan.groups.len());
                    if !s.errors.is_empty() { summary.push_str(&format!(" {} folders could not be read.", s.errors.len())); }
                    ReviewReady { review: Review::Files(plan), summary: Some(summary) }
                },
                PlanJob::Transform(method, paths) => ReviewReady { review: Review::Transform(transform_ops::plan(method, &paths)), summary: None },
            };
            let locked = locked_files(&ready.review);
            let _ = send.send((ready, locked));
            ctx.request_repaint();
        });
    }
    /// Unlock the preview's locked files, then preview the same change again.
    fn unlock_and_replan(&mut self, ctx: &egui::Context) {
        let Some(job) = self.last_plan_job.clone() else { return };
        let errors: Vec<String> = self.review_locked.iter().filter_map(|p| move_ops::unlock(p).err()).collect();
        let count = self.review_locked.len() - errors.len();
        self.review = None; self.review_open = false;
        self.start_plan(job, ctx);
        self.notice = format!("Unlocked {count} file{}. Preparing the preview again…", if count == 1 { "" } else { "s" });
        if !errors.is_empty() { self.alert = Some(errors.join("\n")); }
    }
    /// Preview the same change again, leaving out the tracks this preview blocked.
    fn skip_blocked(&mut self, ctx: &egui::Context) {
        let (Some(job), Some(review)) = (self.last_plan_job.clone(), &self.review) else { return };
        let blocked = review.blocked_tracks();
        let (job, left) = job.without(&blocked);
        self.review = None; self.review_open = false;
        if left == 0 { self.notice = "Every track was blocked; nothing left to preview.".into(); return; }
        self.start_plan(job, ctx);
        let n = blocked.len();
        self.notice = format!("Left out {n} blocked track{}. Preparing the preview again…", if n == 1 { "" } else { "s" });
    }
    fn plan_fields(&mut self, tracks: Vec<Track>, label: &str, edit: impl Fn(&Track) -> (String, String, String), ctx: &egui::Context) {
        let (requests, unchanged) = edits::field_requests(&tracks, &self.roots, edit);
        if requests.is_empty() { self.notice = format!("{label}: nothing to change ({unchanged} tracks already match)."); return; }
        self.start_plan(PlanJob::Rename { requests, unchanged, label: label.into() }, ctx);
    }
    fn run_action(&mut self, action: TrackAction, tracks: Vec<Track>, ctx: &egui::Context) {
        if tracks.is_empty() { return; }
        let common = |field: fn(&Track) -> &str| { let values: HashSet<_> = tracks.iter().map(|t| field(t).trim()).collect(); if values.len() == 1 { values.into_iter().next().unwrap().to_owned() } else { String::new() } };
        match action {
            TrackAction::Play => {
                let path = &tracks[0].path;
                self.notice = match karaoke_file_manager::play::play(path) {
                    Ok(()) => format!("Playing {} in mpv.", path.file_name().unwrap_or_default().to_string_lossy()),
                    Err(e) => format!("Can't play: {e}"),
                };
            },
            TrackAction::Rename => { let t = &tracks[0]; self.edit = Some(Edit::Rename { path: t.path.clone(), disc: t.disc_id.clone(), artist: t.artist.clone(), title: t.title.clone(), confirming: false }); },
            TrackAction::ChangeArtist => { let value = common(|t| &t.artist); self.edit = Some(Edit::SetField { title_field: false, value, tracks }); },
            TrackAction::ChangeTitle => { let value = common(|t| &t.title); self.edit = Some(Edit::SetField { title_field: true, value, tracks }); },
            TrackAction::AddThe => self.plan_fields(tracks, "Add 'The' to artist", |t| (t.disc_id.clone(), edits::add_the(&t.artist), t.title.clone()), ctx),
            TrackAction::RemoveThe => self.plan_fields(tracks, "Remove 'The' from artist", |t| (t.disc_id.clone(), edits::remove_the(&t.artist), t.title.clone()), ctx),
            TrackAction::FindReplace => self.edit = Some(Edit::FindReplace { tracks, find: String::new(), replace: String::new(), scope: Scope::default() }),
            TrackAction::Bulk => self.edit = Some(Edit::Bulk { tracks, rule: BulkRule { case_insensitive: true, normalize_spaces: true, ..Default::default() }, disc: false, artist: true, title: true }),
            TrackAction::Prefix => self.edit = Some(Edit::Prefix { tracks, prefix: String::new() }),
            TrackAction::Zip => self.start_plan(PlanJob::Transform(Method::Zip, tracks.into_iter().map(|t| t.path).collect()), ctx),
            TrackAction::Unzip => self.start_plan(PlanJob::Transform(Method::Unzip, tracks.into_iter().map(|t| t.path).collect()), ctx),
            TrackAction::Move => {
                let Some(destination) = rfd::FileDialog::new().set_title("Choose destination — you will review before anything moves").pick_folder() else { return; };
                self.start_plan(PlanJob::Move { tracks, destination }, ctx);
            },
            TrackAction::RemoveFromLibrary => {
                let remove: HashSet<_> = tracks.iter().map(|t| t.path.clone()).collect();
                self.tracks.retain(|t| !remove.contains(&t.path));
                self.selection.retain(|p| !remove.contains(p));
                self.health = None;
                self.refresh();
                self.notice = format!("Removed {} tracks from the library index. No files were changed; a rescan adds them back.", remove.len());
            },
        }
    }
    fn submit_edit(&mut self, edit: Edit, ctx: &egui::Context) {
        match edit {
            Edit::Rename { path, disc, artist, title, .. } => {
                if let Some(track) = self.track(&path).cloned() {
                    self.plan_fields(vec![track], "Rename", move |_| (disc.clone(), artist.clone(), title.clone()), ctx);
                    // Already confirmed in the dialog: apply as soon as the checks pass.
                    self.apply_when_ready = self.plan_receiver.is_some();
                }
            },
            Edit::SetField { title_field, value, tracks } => {
                let label = if title_field { "Change title" } else { "Change artist" };
                self.plan_fields(tracks, label, move |t| if title_field { (t.disc_id.clone(), t.artist.clone(), value.clone()) } else { (t.disc_id.clone(), value.clone(), t.title.clone()) }, ctx);
            },
            Edit::FindReplace { tracks, find, replace, scope } => {
                if find.is_empty() { self.notice = "Find text cannot be blank.".into(); return; }
                let (d, a, t) = scope.fields();
                let rep = move |s: &str, on: bool| if on { s.replace(&find, &replace) } else { s.to_owned() };
                self.plan_fields(tracks, &format!("Find/Replace ({})", scope.label()), move |x| (rep(&x.disc_id, d), rep(&x.artist, a), rep(&x.title, t)), ctx);
            },
            Edit::Bulk { tracks, rule, disc, artist, title } => {
                let apply = match rule.compile() { Ok(apply) => apply, Err(error) => { self.notice = error; return; } };
                self.plan_fields(tracks, "Bulk rename", move |x| (if disc { apply(&x.disc_id) } else { x.disc_id.clone() }, if artist { apply(&x.artist) } else { x.artist.clone() }, if title { apply(&x.title) } else { x.title.clone() }), ctx);
            },
            Edit::Prefix { tracks, prefix } => {
                let (requests, unchanged) = edits::prefix_requests(&tracks, &prefix);
                if requests.is_empty() { self.notice = format!("Add filename prefix: nothing to change ({unchanged} already start with it)."); return; }
                self.start_plan(PlanJob::Rename { requests, unchanged, label: "Add filename prefix".into() }, ctx);
            },
            Edit::ClearLibrary => {
                let count = self.tracks.len();
                self.tracks.clear(); self.selection.clear(); self.selection_anchor = None;
                self.health = None; self.dup_groups = None; self.view = View::Library; self.details_open = false;
                self.refresh();
                self.notice = format!("Cleared {count} tracks from the library index. Folders are kept; no files were changed.");
            },
        }
    }

    // ---------- windows ----------

    fn edit_window(&mut self, ctx: &egui::Context) {
        let Some(mut edit) = self.edit.take() else { return };
        let (mut open, mut submit, mut cancel) = (true, false, false);
        let roots = &self.roots;
        egui::Window::new(edit.title()).collapsible(false).default_width(600.0).open(&mut open).show(ctx, |ui| { theme::window_style(ui);
            let ok = match &mut edit {
                Edit::Rename { path, disc, artist, title, confirming } => {
                    ui.add_enabled_ui(!*confirming, |ui| {
                        egui::Grid::new("rename").num_columns(2).show(ui, |ui| {
                            ui.label("Disc ID:"); ui.text_edit_singleline(disc); ui.end_row();
                            ui.label("Artist:"); ui.text_edit_singleline(artist); ui.end_row();
                            ui.label("Title:"); ui.text_edit_singleline(title); ui.end_row();
                        });
                    });
                    let pattern = pattern_for(roots, path);
                    let stem = edits::build_stem(pattern, disc, artist, title, &path.file_stem().unwrap_or_default().to_string_lossy());
                    let ext = path.extension().map(|e| format!(".{}", e.to_string_lossy())).unwrap_or_default();
                    let old = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
                    let is_zip = path.extension().is_some_and(|e| e.eq_ignore_ascii_case("zip"));
                    let partner = if is_zip { "The MP3 and CDG inside the ZIP are renamed to match." } else { "Its MP3/CDG partner is renamed with it." };
                    ui.label(format!("Folder layout: {}", pattern.label()));
                    if *confirming {
                        ui.add_space(4.0);
                        ui.strong(format!("Rename “{old}” to “{stem}{ext}”?"));
                        ui.small(format!("{partner} You can undo this in History."));
                        "Yes, rename"
                    } else {
                        ui.strong(format!("New filename: {stem}{ext}"));
                        ui.small(partner);
                        "Rename"
                    }
                },
                Edit::SetField { title_field, value, .. } => {
                    ui.horizontal(|ui| { ui.label(if *title_field { "New title:" } else { "New artist:" }); ui.add(egui::TextEdit::singleline(value).desired_width(380.0)); });
                    "Preview…"
                },
                Edit::FindReplace { find, replace, scope, .. } => {
                    egui::Grid::new("find").num_columns(2).show(ui, |ui| {
                        ui.label("Find:"); ui.text_edit_singleline(find); ui.end_row();
                        ui.label("Replace with:"); ui.text_edit_singleline(replace).on_hover_text("Leave blank to remove the text."); ui.end_row();
                        ui.label("Apply to:");
                        egui::ComboBox::from_id_salt("scope").selected_text(scope.label()).show_ui(ui, |ui| { for s in Scope::ALL { ui.selectable_value(scope, s, s.label()); } });
                        ui.end_row();
                    });
                    ui.small("Matching is case-sensitive. Use Bulk rename for case-insensitive or regex rules.");
                    "Preview…"
                },
                Edit::Bulk { tracks, rule, disc, artist, title } => {
                    egui::Grid::new("bulk").num_columns(2).show(ui, |ui| {
                        ui.label("Find:"); ui.text_edit_singleline(&mut rule.find); ui.end_row();
                        ui.label("Replace:"); ui.text_edit_singleline(&mut rule.replace); ui.end_row();
                        ui.label("Apply to:"); ui.horizontal(|ui| { ui.checkbox(disc, "Disc ID"); ui.checkbox(artist, "Artist"); ui.checkbox(title, "Title"); }); ui.end_row();
                    });
                    ui.checkbox(&mut rule.case_insensitive, "Case-insensitive");
                    ui.checkbox(&mut rule.regex, "Use regex (advanced; \\1 or $1 for groups)");
                    ui.checkbox(&mut rule.normalize_spaces, "Normalize spaces (trim + collapse whitespace)");
                    ui.separator();
                    match rule.compile() {
                        Err(error) => { ui.colored_label(egui::Color32::LIGHT_RED, error); },
                        Ok(apply) => {
                            let sample = &tracks[..tracks.len().min(12)];
                            let (d, a, t) = (*disc, *artist, *title);
                            let (requests, unchanged) = edits::field_requests(sample, roots, |x| (if d { apply(&x.disc_id) } else { x.disc_id.clone() }, if a { apply(&x.artist) } else { x.artist.clone() }, if t { apply(&x.title) } else { x.title.clone() }));
                            ui.label(format!("Preview of the first {} selected: {} change, {unchanged} unchanged", sample.len(), requests.len()));
                            egui::ScrollArea::vertical().max_height(220.0).show(ui, |ui| {
                                for r in &requests { ui.small(format!("{}  →  {}", r.path.file_name().unwrap_or_default().to_string_lossy(), r.new_name)); }
                            });
                        },
                    }
                    if !(*disc || *artist || *title) { ui.colored_label(egui::Color32::LIGHT_RED, "Choose at least one field."); }
                    "Preview all…"
                },
                Edit::Prefix { prefix, .. } => {
                    ui.horizontal(|ui| { ui.label("Prefix:"); ui.text_edit_singleline(prefix); });
                    ui.small("Added to the start of each filename (and its MP3/CDG partner). Fields are re-read from the new name.");
                    "Preview…"
                },
                Edit::ClearLibrary => {
                    ui.label("Remove every track from the library index? Folders stay configured and no files are changed. Scan again to rebuild the list.");
                    "Clear library"
                },
            };
            ui.add_space(6.0);
            let back = if matches!(&edit, Edit::Rename { confirming: true, .. }) { "Back" } else { "Cancel" };
            ui.horizontal(|ui| { if ui.button(ok).clicked() { submit = true; } if ui.button(back).clicked() { cancel = true; } });
        });
        let blocked = matches!(&edit, Edit::Bulk { disc: false, artist: false, title: false, .. });
        // A single rename asks once, right in the dialog, before it is applied.
        if submit { if let Edit::Rename { confirming: confirming @ false, .. } = &mut edit { *confirming = true; self.edit = Some(edit); return; } }
        if cancel { if let Edit::Rename { confirming: confirming @ true, .. } = &mut edit { *confirming = false; self.edit = Some(edit); return; } }
        if submit && !blocked { self.submit_edit(edit, ctx); }
        else if open && !cancel { self.edit = Some(edit); }
    }
    fn review_window(&mut self, ctx: &egui::Context) {
        let mut execute = false;
        let mut unlock = false;
        let mut skip = false;
        let busy = self.busy();
        let pending = self.pending();
        let journal = self.journal_folder.is_some();
        let title = self.review.as_ref().map_or("Review", Review::title);
        let mut open = self.review_open;
        egui::Window::new(title).id(egui::Id::new("review")).open(&mut open).default_size([1050.0, 540.0]).show(ctx, |ui| { theme::window_style(ui);
            let Some(review) = &self.review else { return; };
            ui.strong("Check the list below, then confirm. Existing files are never overwritten or deleted.");
            if let Some(summary) = &self.review_summary { ui.label(summary); }
            let (changing, blocked, total) = review.counts();
            ui.label(format!("{total} tracks • {changing} will change • {blocked} blocked"));
            ui.small(review.explanation());
            for error in &review.errors() { ui.colored_label(egui::Color32::LIGHT_RED, error); }
            if blocked > 0 {
                ui.horizontal(|ui| {
                    ui.colored_label(egui::Color32::LIGHT_RED, "Blocked tracks stop the whole batch. Fix the conflict, or skip them and preview the rest.");
                    if ui.add_enabled(!busy && changing > 0, egui::Button::new(format!("Skip {blocked} blocked")))
                        .on_hover_text("Preview this change again without the blocked tracks. Nothing changes until you confirm.").clicked() { skip = true; }
                });
            }
            if !self.review_locked.is_empty() {
                let n = self.review_locked.len();
                ui.horizontal(|ui| {
                    ui.label(format!("{n} file{} locked (Finder: Locked, or read-only from Windows).", if n == 1 { " is" } else { "s are" }));
                    if ui.add_enabled(!busy, egui::Button::new(format!("Unlock {n} file{}", if n == 1 { "" } else { "s" })))
                        .on_hover_text(self.review_locked.iter().map(|p| p.display().to_string()).collect::<Vec<_>>().join("\n")).clicked() { unlock = true; }
                });
            }
            if pending { ui.colored_label(egui::Color32::LIGHT_RED, "Resolve earlier operations in History before starting another change."); }
            let ready = !busy && !pending && blocked == 0 && changing > 0 && review.errors().is_empty() && journal;
            if ui.add_enabled(ready, egui::Button::new(review.confirm_label())).clicked() { execute = true; }
            let rows = review.rows();
            TableBuilder::new(ui).striped(true).resizable(true)
                .column(Column::initial(150.0)).column(Column::initial(300.0)).column(Column::initial(300.0)).column(Column::remainder())
                .header(24.0, |mut row| { for label in ["Status", "From", "To", "Notes"] { row.col(|ui| { ui.strong(label); }); } })
                .body(|body| { body.rows(26.0, rows.len(), |mut row| {
                    let cells = &rows[row.index()];
                    for (i, hover) in [(0, 0), (1, 4), (2, 5), (3, 3)] {
                        row.col(|ui| { ui.add(egui::Label::new(&cells[i]).selectable(false).truncate()).on_hover_text(&cells[hover]); });
                    }
                }); });
        });
        self.review_open = open;
        if unlock { self.unlock_and_replan(ctx); }
        if skip { self.skip_blocked(ctx); }
        if execute { self.review_confirmed = true; self.run_file_operation(ctx, None); }
    }
    fn history_window(&mut self, ctx: &egui::Context) {
        let mut refresh = false; let mut restore = None;
        let busy = self.busy();
        egui::Window::new("History, undo and recovery").open(&mut self.history_open).default_size([850.0, 470.0]).show(ctx, |ui| { theme::window_style(ui);
            ui.label("Undo restores moved/renamed files to their original names and folders. It never overwrites existing files or accepts files that changed since.");
            ui.small("Zip, unzip and cross-drive moves send verified originals to the Trash; restore those from the Trash if needed. Recover finishes or rolls back an interrupted operation.");
            if let Some(folder) = &self.journal_folder { ui.small(format!("Operation records: {}", folder.display())); }
            if ui.add_enabled(!busy,egui::Button::new("Refresh history")).clicked() { refresh = true; }
            for error in self.history.errors.iter().chain(&self.transforms.errors) { ui.colored_label(egui::Color32::LIGHT_RED,error); }
            if self.history.records.is_empty() && self.transforms.records.is_empty() { ui.label("No recorded operations yet."); }
            let mut entries: Vec<(&PathBuf, u64)> = self.history.records.iter().map(|r| (&r.path, r.header.created))
                .chain(self.transforms.records.iter().map(|r| (&r.path, r.header.created))).collect();
            entries.sort_by(|a, b| b.1.cmp(&a.1).then(b.0.cmp(a.0)));
            egui::ScrollArea::vertical().show(ui, |ui| {
                for (path, _) in entries {
                    ui.push_id(path, |ui| {
                        ui.separator();
                        let (title, state, warning, files, can_undo) = if let Some(r) = self.history.records.iter().find(|r| &r.path == path) {
                            let files: Vec<String> = r.header.files.iter().map(|f| format!("{} → {}", f.source.display(), f.destination.display())).collect();
                            (r.header.kind.label().to_owned(), &r.state, r.warning.clone(), files, r.state == State::Completed)
                        } else if let Some(r) = self.transforms.records.iter().find(|r| &r.path == path) {
                            let mut files: Vec<String> = r.header.groups.iter().map(|g| format!("{} → {}", g.inputs.iter().map(|i| i.path.display().to_string()).collect::<Vec<_>>().join(" + "), g.outputs.iter().map(|o| o.display().to_string()).collect::<Vec<_>>().join(" + "))).collect();
                            files.extend(r.leftovers.iter().map(|l| format!("Left in place: {l}")));
                            (r.header.method.label().to_owned(), &r.state, r.warning.clone(), files, r.header.method == Method::Rezip && r.state == State::Completed)
                        } else { return; };
                        ui.strong(format!("{title} — {}", state.label()));
                        ui.label(format!("{} entries • {}", files.len(), path.file_name().unwrap_or_default().to_string_lossy()));
                        if let Some(warning) = warning { ui.colored_label(egui::Color32::LIGHT_RED, warning); }
                        ui.collapsing("Recorded paths", |ui| { for file in &files { ui.label(file); } });
                        if can_undo || state.pending() {
                            if self.restore_confirmation.as_ref() == Some(path) {
                                ui.label(if can_undo { "Restore this operation's files to their original names and folders?" } else { "Recover this interrupted operation now?" });
                                ui.horizontal(|ui| {
                                    if ui.add_enabled(!busy,egui::Button::new("Confirm")).clicked() { restore = Some(path.clone()); }
                                    if ui.button("Cancel").clicked() { self.restore_confirmation = None; }
                                });
                            } else if ui.add_enabled(!busy,egui::Button::new(if can_undo { "Undo…" } else { "Recover…" })).clicked() { self.restore_confirmation = Some(path.clone()); }
                        }
                    });
                }
            });
        });
        if refresh { self.load_move_history(ctx); }
        if let Some(path) = restore { self.run_file_operation(ctx,Some(path)); }
    }
    fn select_row(&mut self, path: PathBuf, range: bool, toggle: bool, right: bool) {
        let order: Vec<PathBuf> = if range { self.visible.iter().map(|&i| self.tracks[i].path.clone()).collect() } else { Vec::new() };
        select_in(&mut self.selection, &mut self.selection_anchor, &order, path, range, toggle, right);
    }
    fn jump_to(&mut self, path: &PathBuf) {
        if self.view != View::Library || !self.visible.iter().any(|&i| &self.tracks[i].path == path) {
            self.view = View::Library; self.query.clear(); self.incomplete_only = false; self.refresh();
        }
        if let Some(row) = self.visible.iter().position(|&i| &self.tracks[i].path == path) {
            self.selection = HashSet::from([path.clone()]); self.selection_anchor = Some(path.clone()); self.scroll_to = Some(row);
        }
    }
    fn path_action(&mut self, action: PathAction, ctx: &egui::Context) {
        if let PathAction::Copy(path) = action { ctx.copy_text(path.display().to_string()); self.notice = "Path copied.".into(); return; }
        if self.inspect_receiver.is_some() { self.notice = "Please wait for the current inspection to finish.".into(); return; }
        if let PathAction::Details(path) = &action {
            self.detail_track = Some(self.track(path).cloned().unwrap_or_else(|| Track::from_pattern(path.clone(), pattern_for(&self.roots, path))));
            self.detail_data = None;
            self.details_open = true;
        }
        let (send, receive) = mpsc::channel();
        self.inspect_receiver = Some(receive);
        self.notice = "Opening selection…".into();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let result = match action {
                PathAction::Details(path) => InspectResult::Details(inspect::details(&path)),
                PathAction::Reveal(path) => match inspect::reveal(&path) { Ok(()) => InspectResult::Message("Revealed file or nearest existing containing folder.".into()), Err(e) => InspectResult::Error(e) },
                PathAction::Copy(_) => unreachable!(),
            };
            let _ = send.send(result);
            ctx.request_repaint();
        });
    }
    fn poll_inspection(&mut self) {
        let received = self.inspect_receiver.as_ref().map(|r| r.try_recv());
        match received {
            Some(Ok(result)) => {
                self.inspect_receiver = None;
                match result {
                    InspectResult::Details(details) => { self.detail_data = Some(details); self.notice = "Details loaded. No media changed.".into(); },
                    InspectResult::Message(message) => self.notice = message,
                    InspectResult::Error(message) => self.notice = format!("Could not open selection: {message}"),
                }
            },
            Some(Err(mpsc::TryRecvError::Disconnected)) => { self.inspect_receiver = None; self.notice = "Inspection worker stopped unexpectedly.".into(); },
            _ => (),
        }
    }
    fn details_window(&mut self, ctx: &egui::Context) {
        let mut action = None;
        egui::Window::new("Track details").open(&mut self.details_open).default_width(680.0).show(ctx, |ui| { theme::window_style(ui);
            let Some(track) = &self.detail_track else { return; };
            ui.label(format!("Disc: {}", track.disc_id));
            ui.label(format!("Artist: {}", track.artist));
            ui.label(format!("Title: {}", track.title));
            ui.label(format!("Type: {}", track.kind));
            if let Some(note) = &track.metadata_note { ui.label(format!("Metadata: {note}")); }
            ui.label(format!("Layout: {}", pattern_for(&self.roots, &track.path).label()));
            ui.label(format!("Filename: {}", track.path.file_name().unwrap_or_default().to_string_lossy()));
            ui.label(track.path.display().to_string());
            if let Some(data) = &self.detail_data {
                ui.label(&data.status);
                if let Some(size) = data.size { ui.label(format!("Size: {size} bytes ({:.2} MiB)", size as f64 / 1_048_576.0)); }
                ui.label(&data.pair_note);
                for partner in &data.related {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(partner.display().to_string());
                        if ui.button("Copy partner path").clicked() { ctx.copy_text(partner.display().to_string()); }
                        if ui.button("Reveal partner").clicked() { action = Some(PathAction::Reveal(partner.clone())); }
                    });
                }
            } else { ui.spinner(); ui.label("Reading file details…"); }
            ui.horizontal(|ui| {
                if ui.button("Copy path").clicked() { action = Some(PathAction::Copy(track.path.clone())); }
                if ui.button("Reveal in Finder / Explorer").clicked() { action = Some(PathAction::Reveal(track.path.clone())); }
            });
        });
        if let Some(action) = action { self.path_action(action, ctx); }
    }

    // ---------- library ----------

    fn refresh(&mut self) {
        self.path_index = self.tracks.iter().enumerate().map(|(i,t)| (t.path.clone(), i)).collect();
        let words: Vec<_> = self.query.to_lowercase().split_whitespace().map(str::to_owned).collect();
        let matches = |t: &Track| {
            let haystack = format!("{} {} {} {}", t.disc_id, t.artist, t.title, t.path.display()).to_lowercase();
            words.iter().all(|w| haystack.contains(w))
        };
        let (column, reverse) = (self.sort_column, self.reverse);
        let key = |i: usize| cell(&self.tracks[i], column).to_lowercase();
        self.row_group.clear();
        let mut visible = Vec::new();
        if self.view == View::Duplicates {
            // Whole groups only: a group shows when any of its tracks matches the search.
            let mut groups: Vec<(String, usize, Vec<usize>)> = self.dup_groups.as_deref().unwrap_or(&[]).iter()
                .filter(|g| (!self.dup_needs_fix || (g.needs_fix && !(self.dup_ignore_case && g.case_only))) && (!self.dup_similar_artist || g.similar_artist) && (!self.dup_similar_title || g.similar_title))
                .map(|g| {
                    let mut rows: Vec<usize> = g.paths.iter().filter_map(|p| self.path_index.get(p).copied()).collect();
                    rows.sort_unstable(); rows.dedup();
                    rows.sort_by_cached_key(|&i| key(i));
                    if reverse { rows.reverse(); }
                    (rows.first().map(|&i| key(i)).unwrap_or_default(), g.id, rows)
                })
                .filter(|(_, _, rows)| !rows.is_empty() && rows.iter().any(|&i| matches(&self.tracks[i])))
                .collect();
            groups.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)));
            if reverse { groups.reverse(); }
            for (_, id, rows) in groups {
                for (n, i) in rows.into_iter().enumerate() { visible.push(i); self.row_group.push((id, n == 0)); }
            }
        } else {
            visible = self.tracks.iter().enumerate()
                .filter(|(_,t)| matches(t) && (!self.incomplete_only || t.artist.trim().is_empty() || t.title.trim().is_empty()))
                .map(|(i,_)| i).collect();
            visible.sort_by_cached_key(|&i| key(i));
            if reverse { visible.reverse(); }
        }
        self.visible = visible;
        let shown: HashSet<_> = self.visible.iter().map(|&i| self.tracks[i].path.clone()).collect();
        self.selection.retain(|p| shown.contains(p));
        if self.selection_anchor.as_ref().is_some_and(|p| !shown.contains(p)) { self.selection_anchor = None; }
    }
    /// Switch between the whole library and the duplicate groups (same table, same actions).
    fn set_view(&mut self, view: View) {
        if self.view == view { return; }
        self.view = view;
        if view == View::Duplicates { self.sort_column = 1; self.reverse = false; }
        self.refresh();
    }
    fn add_folder(&mut self) {
        let Some(path) = rfd::FileDialog::new().set_title("Add karaoke folder").pick_folder() else { return };
        let path = path.canonicalize().unwrap_or(path);
        if self.roots.iter().any(|r| r.path == path) {
            self.notice = "That folder is already configured.".into();
            return;
        }
        self.roots.push(Root { path, pattern: Pattern::default() });
        self.reparse();
        self.notice = "Folder added. Choose its naming layout, then Scan all folders.".into();
    }
    fn reparse(&mut self) {
        self.health = None;
        for track in &mut self.tracks {
            if self.roots.iter().any(|r| track.path.starts_with(&r.path)) {
                let pattern = pattern_for(&self.roots, &track.path);
                if pattern == Pattern::FileMetadata {
                    if track.metadata_note.is_none() { track.metadata_note = Some("File tags not read yet; Scan all folders to read metadata.".into()); }
                } else { *track = Track::from_pattern(track.path.clone(), pattern); }
            }
        }
        self.refresh();
    }
    fn start_work(&mut self, ctx: &egui::Context, work: Work) {
        if self.receiver.is_some() { return; }
        if work == Work::Scan && self.roots.is_empty() { self.notice = "Add a folder first.".into(); return; }
        let roots = self.roots.clone();
        let tracks = if work == Work::Scan { Vec::new() } else { self.tracks.clone() };
        let (send, receive) = mpsc::channel();
        self.receiver = Some(receive);
        self.work = Some(work);
        self.cancel = Arc::new(AtomicBool::new(false));
        self.progress = Arc::new(Mutex::new(WorkProgress::default()));
        self.notice = match work { Work::Health => "Checking library health…".into(), Work::Scan => format!("Scanning {} configured folders…", roots.len()), Work::Duplicates => format!("Comparing {} tracks for possible duplicates…", tracks.len()) };
        if work == Work::Health { self.health_open = true; }
        let cancel = self.cancel.clone();
        let progress = self.progress.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let publish = |value: &WorkProgress| { if let Ok(mut current) = progress.lock() { *current = value.clone(); } };
            let result = match work {
                Work::Health => WorkResult::Health(check_health(&roots, &tracks, &cancel, publish)),
                Work::Scan => WorkResult::Scan(scan_roots_controlled(&roots, &cancel, publish)),
                Work::Duplicates => {
                    // Entries whose file is gone (renamed or moved outside the app) would show up as duplicates of themselves.
                    publish(&WorkProgress { phase: "Checking which files are still there".into(), ..Default::default() });
                    let present: Vec<Track> = tracks.into_iter().filter(|t| std::fs::symlink_metadata(&t.path).is_ok()).collect();
                    publish(&WorkProgress { phase: "Comparing artists and titles".into(), ..Default::default() });
                    WorkResult::Duplicates(duplicates::find_duplicates(&present, &cancel))
                },
            };
            let _ = send.send(result);
            ctx.request_repaint();
        });
    }
    fn finish_work(&mut self, result: WorkResult) {
        self.receiver = None;
        self.work = None;
        let canceled = self.cancel.load(Ordering::Relaxed);
        match result {
            WorkResult::Scan(result) => {
                if result.cancelled || canceled {
                    self.notice = "Scan canceled. Partial results discarded; existing library kept unchanged.".into();
                } else {
                    self.warnings = result.warnings;
                    let count = self.merge(result.tracks);
                    self.health = None;
                    self.notice = format!("Scan complete: {count} new tracks; {} folders/files could not be read.", self.warnings.len());
                    self.prune_due = true;
                }
            },
            WorkResult::Health(report) => {
                if report.cancelled || canceled {
                    self.notice = "Health check canceled. Previous report and library kept unchanged.".into();
                } else {
                    self.notice = format!("Health check complete: {} indexed files checked, {} loose MP3 files found, {} findings, {} scan warnings.", report.checked, report.audio_files, report.issues.len(), report.warnings.len());
                    self.health = Some(report);
                    self.health_open = true;
                }
            },
            WorkResult::Duplicates(groups) => match groups {
                Some(groups) if !canceled => {
                    self.notice = if groups.is_empty() { "No likely duplicates found.".into() } else { format!("Found {} possible duplicate groups ({} need fixing).", groups.len(), groups.iter().filter(|g| g.needs_fix).count()) };
                    let found = !groups.is_empty();
                    self.dup_groups = Some(groups);
                    if found { self.view = View::Library; self.set_view(View::Duplicates); } else { self.set_view(View::Library); }
                },
                _ => self.notice = "Duplicate check canceled.".into(),
            },
        }
    }
    fn health_window(&mut self, ctx: &egui::Context) {
        let mut action = None;
        let mut prune = None;
        egui::Window::new("Library health — read only").open(&mut self.health_open).default_size([950.0, 520.0]).show(ctx, |ui| { theme::window_style(ui);
            ui.label("Checks file availability and same-name loose MP3/CDG partners. No repairs or file changes.");
            ui.small("ZIP contents and playback are not checked. An unavailable drive can make many indexed files appear unavailable. Reports are snapshots; rerun after external changes.");
            let Some(report) = &self.health else { ui.label("Run a health check to see results."); return; };
            ui.label(format!("{} indexed files checked • {} loose MP3 files found • {} findings • {} warnings", report.checked, report.audio_files, report.issues.len(), report.warnings.len()));
            let unavailable: Vec<PathBuf> = report.issues.iter().filter(|i| i.kind == HealthKind::Unavailable).map(|i| i.path.clone()).collect();
            if !unavailable.is_empty() && ui.button(format!("Remove {} unavailable entries from the library index…", unavailable.len()))
                .on_hover_text("Index only; no files are touched. If a drive is just disconnected, reconnect it instead.").clicked() { prune = Some(unavailable); }
            ui.horizontal_wrapped(|ui| {
                ui.label("Filter:");
                ui.text_edit_singleline(&mut self.health_query);
                egui::ComboBox::from_id_salt("health-kind").selected_text(self.health_kind.map_or("All findings", HealthKind::label)).show_ui(ui, |ui| {
                    ui.selectable_value(&mut self.health_kind, None, "All findings");
                    for kind in [HealthKind::Unavailable, HealthKind::MissingMp3, HealthKind::MissingCdg, HealthKind::AmbiguousPair, HealthKind::CannotInspect] {
                        let count = report.issues.iter().filter(|i| i.kind == kind).count();
                        ui.selectable_value(&mut self.health_kind, Some(kind), format!("{} ({count})", kind.label()));
                    }
                });
            });
            if !report.warnings.is_empty() {
                ui.collapsing("Folders or files that could not be inspected", |ui| {
                    egui::ScrollArea::vertical().max_height(100.0).show(ui, |ui| { for warning in &report.warnings { ui.label(warning); } });
                });
            }
            if report.issues.is_empty() { ui.label("No issues found within the scope checked. This does not verify media integrity."); }
            let words: Vec<_> = self.health_query.to_lowercase().split_whitespace().map(str::to_owned).collect();
            let visible: Vec<_> = report.issues.iter().filter(|i| {
                let text = format!("{} {} {}", i.kind.label(), i.path.display(), i.detail).to_lowercase();
                self.health_kind.is_none_or(|kind| i.kind == kind) && words.iter().all(|w| text.contains(w))
            }).collect();
            ui.label(format!("{} findings shown", visible.len()));
            ui.small("Double-click a finding for details; right-click for reveal or copy path.");
            TableBuilder::new(ui).striped(true).resizable(true).sense(egui::Sense::click())
                .column(Column::initial(185.0)).column(Column::initial(330.0)).column(Column::remainder())
                .header(24.0, |mut row| { for label in ["Finding", "File", "Details"] { row.col(|ui| { ui.strong(label); }); } })
                .body(|body| { body.rows(26.0, visible.len(), |mut row| {
                    let issue = visible[row.index()];
                    for text in [issue.kind.label().to_owned(), issue.path.display().to_string(), issue.detail.clone()] {
                        row.col(|ui| { ui.add(egui::Label::new(&text).selectable(false).truncate()).on_hover_text(&text); });
                    }
                    let response = row.response();
                    if response.double_clicked() { action = Some(PathAction::Details(issue.path.clone())); }
                    response.context_menu(|ui| { if let Some(chosen) = path_menu(ui, &issue.path) { action = Some(chosen); } });
                }); });
        });
        if let Some(paths) = prune {
            let remove: HashSet<_> = paths.into_iter().collect();
            self.tracks.retain(|t| !remove.contains(&t.path));
            self.health = None;
            self.refresh();
            self.notice = format!("Removed {} unavailable entries from the library index. No files were changed.", remove.len());
        }
        if let Some(action) = action { self.path_action(action, ctx); }
    }
    fn restore(library: Library) -> Self {
        let mut manager = Self::default();
        manager.roots = library.roots;
        manager.sort_column = 1;
        manager.journal_folder = move_ops::default_journal_folder();
        for root in &mut manager.roots {
            if let Ok(path) = root.path.canonicalize() { root.path = path; }
        }
        manager.merge(library.tracks);
        manager.reparse();
        manager.notice = if manager.tracks.is_empty() { "Add a folder and scan to begin. Scanning doesn't change media files.".into() }
            else { "Restored library. Scanning and folder layouts do not change media files.".into() };
        manager.prune_due = true;
        manager
    }
    fn library(&self) -> Library {
        Library { roots: self.roots.clone(), tracks: self.tracks.clone() }
    }
    fn save_library(&mut self) {
        let Some(path) = rfd::FileDialog::new().set_title("Save a new library snapshot").set_file_name("library.json").add_filter("Library", &["json"]).save_file() else { return };
        let result = (|| -> Result<(), Box<dyn std::error::Error>> {
            if path.extension().and_then(|e| e.to_str()).map(str::to_lowercase).as_deref() != Some("json") { return Err("Choose a .json filename".into()); }
            let data = serde_json::to_vec_pretty(&self.library())?;
            let mut file = fs::OpenOptions::new().write(true).create_new(true).open(&path)?;
            file.write_all(&data)?;
            file.sync_all()?;
            Ok(())
        })();
        self.notice = match result { Ok(()) => format!("Saved library: {}", path.display()), Err(e) => format!("Could not save: {e}. Existing files are never overwritten; choose a new name.") };
    }
    fn load_library(&mut self) {
        let Some(path) = rfd::FileDialog::new().set_title("Load library (adds to current list)").add_filter("Library", &["json"]).pick_file() else { return };
        match fs::read(&path).map_err(|e| e.to_string()).and_then(|bytes| decode_library(&bytes).map_err(|e| e.to_string())) {
            Ok(library) => {
                for mut root in library.roots {
                    if let Ok(path) = root.path.canonicalize() { root.path = path; }
                    if !self.roots.iter().any(|r| r.path == root.path) { self.roots.push(root); }
                }
                let count = self.merge(library.tracks);
                self.reparse();
                self.notice = format!("Added {count} tracks from library snapshot. Media files were not changed.");
            },
            Err(e) => self.notice = format!("Could not load library: {e}"),
        }
    }
    fn merge(&mut self, tracks: Vec<Track>) -> usize {
        self.health = None;
        let mut positions: HashMap<PathBuf, usize> = self.tracks.iter().enumerate().map(|(i,t)| (t.path.clone(), i)).collect();
        let before = self.tracks.len();
        for mut t in tracks {
            if let Ok(path) = t.path.canonicalize() { t.path = path; }
            if let Some(&index) = positions.get(&t.path) { self.tracks[index] = t; }
            else { positions.insert(t.path.clone(), self.tracks.len()); self.tracks.push(t); }
        }
        self.refresh();
        self.tracks.len() - before
    }
    /// Look, in the background, for tracks whose file is gone from a folder that
    /// is still there, and take them off the list. Waits while anything else runs.
    fn start_prune(&mut self, ctx: &egui::Context) {
        if !self.prune_due || self.prune_receiver.is_some() || self.busy() || self.pending() || self.roots.is_empty() || self.tracks.is_empty() { return; }
        self.prune_due = false;
        self.last_prune = Some(std::time::Instant::now());
        self.drop_outside_folders();
        let paths: Vec<PathBuf> = self.tracks.iter().map(|t| t.path.clone()).collect();
        let (roots, cancel) = (self.roots.clone(), self.cancel.clone());
        let (send, receive) = mpsc::channel();
        self.prune_receiver = Some(receive);
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let _ = send.send(missing_tracks(&paths, &roots, &cancel));
            ctx.request_repaint();
        });
    }
    /// The list shows only what's in the added folders: entries left from a removed
    /// folder or an old snapshot, or a file moved out to another folder, go.
    fn drop_outside_folders(&mut self) {
        if self.roots.is_empty() { return; }
        let outside: HashSet<PathBuf> = self.tracks.iter().filter(|t| !self.roots.iter().any(|r| t.path.starts_with(&r.path))).map(|t| t.path.clone()).collect();
        let removed = self.forget(&outside);
        if removed > 0 { self.notice = format!("Removed {removed} track{} outside your added folders (files not changed).", if removed == 1 { "" } else { "s" }); }
    }
    fn poll_prune(&mut self) {
        let Some(received) = self.prune_receiver.as_ref().map(|r| r.try_recv()) else { return };
        match received {
            Ok(missing) => { self.prune_receiver = None; self.remove_missing(missing); },
            Err(mpsc::TryRecvError::Disconnected) => self.prune_receiver = None,
            Err(mpsc::TryRecvError::Empty) => (),
        }
    }
    /// Remove entries the background check found missing, if they still are:
    /// a file put back, or renamed by the app meanwhile, stays.
    fn remove_missing(&mut self, missing: Vec<PathBuf>) {
        if missing.is_empty() { return; }
        if self.busy() || self.pending() { self.prune_due = true; return; }
        let still = missing_tracks(&missing, &self.roots, &AtomicBool::new(false));
        if still.is_empty() { return; }
        let removed = self.forget(&still.into_iter().collect());
        if removed == 0 { return; }
        self.notice = format!("Removed {removed} track{} whose file is no longer in its folder (moved or deleted outside this app).", if removed == 1 { "" } else { "s" });
    }
    /// Take tracks off the list (never touching files), with their selection and duplicate-group entries.
    fn forget(&mut self, gone: &HashSet<PathBuf>) -> usize {
        if gone.is_empty() { return 0; }
        let before = self.tracks.len();
        self.tracks.retain(|t| !gone.contains(&t.path));
        let removed = before - self.tracks.len();
        if removed == 0 { return 0; }
        self.selection.retain(|p| !gone.contains(p));
        if self.selection_anchor.as_ref().is_some_and(|p| gone.contains(p)) { self.selection_anchor = None; }
        if let Some(groups) = &mut self.dup_groups {
            for group in groups.iter_mut() { group.paths.retain(|p| !gone.contains(p)); }
            groups.retain(|g| !g.paths.is_empty());
        }
        if self.detail_track.as_ref().is_some_and(|t| gone.contains(&t.path)) { self.details_open = false; self.detail_data = None; }
        self.health = None;
        self.refresh();
        removed
    }
    fn poll_workers(&mut self, ctx: &egui::Context) {
        if let Some(received) = self.engine_receiver.as_ref().map(|r| r.try_recv()) {
            match received {
                Ok(message) => { self.engine_receiver = None; self.operation_running = false; self.apply_engine_message(message); },
                Err(mpsc::TryRecvError::Disconnected) => { self.engine_receiver = None; self.operation_running = false; self.history_requested = false; self.notice = "File operation worker stopped. Open History to review/recover.".into(); },
                Err(mpsc::TryRecvError::Empty) => (),
            }
        }
        if let Some(received) = self.plan_receiver.as_ref().map(|r| r.try_recv()) {
            match received {
                Ok((ready, locked)) => {
                    self.plan_receiver = None; self.review = Some(ready.review); self.review_summary = ready.summary;
                    self.review_locked = locked;
                    self.review_confirmed = false;
                    let auto = std::mem::take(&mut self.apply_when_ready);
                    let clean = self.review.as_ref().is_some_and(|r| { let (changing, blocked, _) = r.counts(); changing > 0 && blocked == 0 && r.errors().is_empty() });
                    if auto && clean && !self.pending() && self.journal_folder.is_some() {
                        self.review_confirmed = true;
                        self.run_file_operation(ctx, None);
                    } else {
                        self.review_open = true;
                        self.notice = if auto { "This rename can't be done as typed; see why below. Nothing has changed.".into() } else { "Preview ready. Nothing has changed yet.".into() };
                    }
                },
                Err(mpsc::TryRecvError::Disconnected) => { self.plan_receiver = None; self.apply_when_ready = false; self.notice = "Preview worker stopped unexpectedly.".into(); },
                Err(mpsc::TryRecvError::Empty) => (),
            }
        }
        if let Some(receiver) = &self.receiver {
            match receiver.try_recv() {
                Ok(result) => self.finish_work(result),
                Err(mpsc::TryRecvError::Disconnected) => { self.receiver = None; self.work = None; self.notice = "Background task stopped unexpectedly. Media files were not changed.".into(); },
                Err(mpsc::TryRecvError::Empty) => (),
            }
        }
        if self.busy() || self.inspect_receiver.is_some() { ctx.request_repaint_after(std::time::Duration::from_millis(100)); }
    }
}
impl Drop for Manager {
    fn drop(&mut self) { self.cancel.store(true, Ordering::Relaxed); }
}
fn cell(track: &Track, column: usize) -> String {
    match column { 0 => track.disc_id.clone(), 1 => track.artist.clone(), 2 => track.title.clone(), 3 => track.kind.clone(), _ => track.path.display().to_string() }
}
impl eframe::App for Manager {
    fn save(&mut self, storage: &mut dyn eframe::Storage) {
        // Each launch starts empty: the folders and songs aren't kept between runs.
        // Overwrite what earlier builds saved so it doesn't sit on disk.
        storage.set_string("library-v2", String::new());
    }

    fn ui(&mut self, ui: &mut egui::Ui, _: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.poll_inspection();
        if !self.history_requested { self.history_requested = true; self.load_move_history(&ctx); }
        self.poll_workers(&ctx);
        // Coming back to the window (e.g. from the Finder) checks for files moved out of the folders.
        let focused = ctx.input(|i| i.focused);
        if focused && !self.was_focused && self.last_prune.is_none_or(|t| t.elapsed().as_secs() >= 3) { self.prune_due = true; }
        self.was_focused = focused;
        self.poll_prune();
        self.start_prune(&ctx);
        if self.operation_running && ctx.input(|i| i.viewport().close_requested()) {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.notice = "Please wait for the journalled operation to finish before closing.".into();
        }
        if !ctx.egui_wants_keyboard_input() && ctx.input(|i| i.modifiers.command && i.key_pressed(egui::Key::A)) {
            self.selection = self.visible.iter().map(|&i| self.tracks[i].path.clone()).collect();
        }
        let busy = self.busy();
        let idle = !busy;
        egui::Panel::top("toolbar").show(ui, |ui| {
            ui.add_space(6.0);
            ui.horizontal_wrapped(|ui| {
                if ui.add_enabled(idle, egui::Button::new("Add folder…")).clicked() { self.add_folder(); }
                if ui.add_enabled(idle && !self.roots.is_empty(), egui::Button::new("Scan all folders")).clicked() { self.start_work(&ctx, Work::Scan); }
                if ui.add_enabled(idle, egui::Button::new("Load library…")).clicked() { self.load_library(); }
                if ui.add_enabled(!self.operation_running,egui::Button::new("Save library…")).clicked() { self.save_library(); }
                if ui.button("Export CSV…").on_hover_text("Artist,Title songbook in the format singws.com accepts.").clicked() {
                    if let Some(path) = rfd::FileDialog::new().set_file_name("songbook.csv").add_filter("CSV", &["csv"]).save_file() {
                        self.notice = match export_csv(&path, &self.tracks) {
                            Ok(()) => format!("Exported {} unique songs to {}", songbook(&self.tracks).len(), path.display()),
                            Err(e) => format!("Export failed: {e}. Choose a new .csv filename; existing files are never overwritten."),
                        };
                    }
                }
                if ui.add_enabled(idle && !self.tracks.is_empty(), egui::Button::new("Clear library…")).clicked() { self.edit = Some(Edit::ClearLibrary); }
                ui.separator();
                if ui.add_enabled(idle && !self.tracks.is_empty(), egui::Button::new("Find duplicates")).on_hover_text("Group tracks with the same or nearly the same artist and title, and show them here.").clicked() { self.start_work(&ctx, Work::Duplicates); }
                if ui.add_enabled(idle && (!self.tracks.is_empty() || !self.roots.is_empty()), egui::Button::new("Check library health")).clicked() { self.start_work(&ctx, Work::Health); }
                if self.health.is_some() && ui.button("View health report").clicked() { self.health_open = true; }
                if ui.add_enabled(idle && !self.tracks.is_empty(), egui::Button::new("Repair MP3 pair casing…")).on_hover_text("Make each loose MP3's filename match its CDG exactly. You review the list first.").clicked() {
                    let tracks = self.tracks.clone();
                    self.start_plan(PlanJob::Casing(tracks), &ctx);
                }
                if ui.button("History…").clicked() { self.history_open = true; }
                if self.review.is_some() && !self.review_open && ui.button("Reopen preview").clicked() { self.review_open = true; }
                if self.receiver.is_some() {
                    ui.spinner();
                    let stopping = self.cancel.load(Ordering::Relaxed);
                    if ui.add_enabled(!stopping, egui::Button::new(if stopping { "Canceling…" } else { "Cancel" })).clicked() {
                        self.cancel.store(true, Ordering::Relaxed);
                    }
                }
            });
            egui::CollapsingHeader::new("Library folders and naming layouts").default_open(true).show(ui, |ui| {
                let mut changed = false;
                let mut remove = None;
                egui::ScrollArea::vertical().max_height(160.0).show(ui, |ui| {
                    ui.add_enabled_ui(idle, |ui| {
                        for (index, root) in self.roots.iter_mut().enumerate() {
                            ui.horizontal(|ui| {
                                ui.add_sized([380.0, 22.0], egui::Label::new(root.path.display().to_string()).truncate()).on_hover_text(root.path.display().to_string());
                                egui::ComboBox::from_id_salt(("layout", index)).selected_text(root.pattern.label()).width(235.0).show_ui(ui, |ui| {
                                    for pattern in Pattern::ALL { changed |= ui.selectable_value(&mut root.pattern, pattern, pattern.label()).changed(); }
                                });
                                if ui.button("Remove").on_hover_text("Remove this folder from the index only; no files are deleted.").clicked() { remove = Some(index); }
                            });
                        }
                    });
                });
                if let Some(index) = remove {
                    let removed = self.roots.remove(index);
                    let gone: HashSet<PathBuf> = self.tracks.iter().filter(|t| t.path.starts_with(&removed.path) && !self.roots.iter().any(|r| t.path.starts_with(&r.path))).map(|t| t.path.clone()).collect();
                    self.forget(&gone);
                    changed = true;
                    self.notice = "Removed folder from the index only. No media files were changed.".into();
                }
                if changed {
                    self.reparse();
                    if self.roots.iter().any(|r| r.pattern == Pattern::FileMetadata) { self.notice = "Folder settings updated. Scan all folders to read file tags; existing files are never edited.".into(); }
                }
                if self.roots.is_empty() { ui.label("Add a folder, choose its layout, then scan."); }
            });
            ui.add_space(2.0);
            let mut changed = false;
            ui.horizontal(|ui| {
                if self.dup_groups.is_some() {
                    let groups = self.dup_groups.as_ref().map_or(0, Vec::len);
                    if ui.selectable_label(self.view == View::Library, "Library").clicked() { self.set_view(View::Library); }
                    if ui.selectable_label(self.view == View::Duplicates, format!("Duplicates ({groups} groups)")).clicked() { self.set_view(View::Duplicates); }
                    ui.separator();
                }
                changed |= theme::search_box(ui, &mut self.query, "Search artist, title, disc, or path", 360.0);
                if self.view == View::Duplicates {
                    changed |= ui.checkbox(&mut self.dup_needs_fix, "Show only needs-fixing groups").on_hover_text("Hide exact-only duplicate sets. Shows only groups with at least one near-duplicate (spelling, punctuation, 'The', feat. or brackets), including exact copies connected to them.").changed();
                    changed |= ui.add_enabled(self.dup_needs_fix, egui::Checkbox::new(&mut self.dup_ignore_case, "Ignore capitals"))
                        .on_hover_text("Don't count groups whose only difference is capitals (\"Alice in Chains\" / \"Alice In Chains\") as needs-fixing.").changed();
                    if ui.checkbox(&mut self.dup_similar_artist, "Similar artists only").on_hover_text("Only groups whose artist names are similar but spelled differently. Sorted by artist.").changed() {
                        if self.dup_similar_artist { self.dup_similar_title = false; self.sort_column = 1; self.reverse = false; }
                        changed = true;
                    }
                    if ui.checkbox(&mut self.dup_similar_title, "Similar song titles only").on_hover_text("Only groups whose song titles are similar but spelled differently. Sorted by title.").changed() {
                        if self.dup_similar_title { self.dup_similar_artist = false; self.sort_column = 2; self.reverse = false; }
                        changed = true;
                    }
                } else {
                    changed |= ui.checkbox(&mut self.incomplete_only, "Missing artist/title").on_hover_text("Only tracks whose filename couldn't be split into an artist and a title with the folder's naming layout.").changed();
                }
            });
            if changed { self.refresh(); }
            ui.add_space(4.0);
        });
        egui::Panel::bottom("status").show(ui, |ui| {
            let groups = if self.view == View::Duplicates { { let n = self.row_group.iter().filter(|g| g.1).count(); format!(" in {n} group{}", if n == 1 { "" } else { "s" }) } } else { String::new() };
            ui.label(egui::RichText::new(format!("{} tracks • {} shown{groups} • {} selected", self.tracks.len(), self.visible.len(), self.selection.len())).size(12.0).color(egui::Color32::GRAY));
            ui.label(&self.notice);
            if self.operation_running { ui.horizontal(|ui| { ui.spinner(); ui.label("Changing files with operation journal…"); }); }
            if self.plan_receiver.is_some() { ui.horizontal(|ui| { ui.spinner(); ui.label("Preparing preview…"); }); }
            if self.receiver.is_some() {
                if let Ok(progress) = self.progress.lock() {
                    if self.work == Some(Work::Duplicates) { ui.label(&progress.phase); }
                    else { ui.label(format!("{} • {} folders • {} files examined • {} karaoke files found", progress.phase, progress.folders, progress.files, progress.songs)); }
                    ui.add(egui::Label::new(progress.current_folder.display().to_string()).truncate()).on_hover_text(progress.current_folder.display().to_string());
                    if progress.total > 0 { ui.add(egui::ProgressBar::new(progress.checked as f32 / progress.total as f32).text(format!("{} / {}", progress.checked, progress.total))); }
                }
                if self.cancel.load(Ordering::Relaxed) { ui.small("Waiting for the current filesystem call to return; no library changes will be applied."); }
            }
            if !self.warnings.is_empty() {
                ui.collapsing("Scan warnings", |ui| { egui::ScrollArea::vertical().max_height(100.0).show(ui, |ui| {
                    for warning in self.warnings.iter().take(100) { ui.label(warning); }
                    if self.warnings.len() > 100 { ui.label(format!("{} additional warnings", self.warnings.len()-100)); }
                }); });
            }
        });
        let mut sort = None;
        let mut path_action = None;
        let mut track_action = None;
        let mut selection_click = None;
        let mut rename = None;
        let mut show_in_library = None;
        let mut select_all = false;
        let mut clear_selection = false;
        let selected = self.selection.len();
        let scroll_to = self.scroll_to.take();
        egui::CentralPanel::default().show(ui, |ui| {
            if self.tracks.is_empty() && self.view == View::Library { ui.label("Add a folder and scan to begin. ZIP, MP4, and CDG files are indexed; CDG represents its MP3+G pair."); }
            let duplicates = self.view == View::Duplicates;
            if duplicates && self.visible.is_empty() { ui.label("No duplicate groups match these filters."); }
            theme::hide_column_lines(ui);
            let centered = egui::Layout::left_to_right(egui::Align::Center);
            let mut table = TableBuilder::new(ui).id_salt(self.view).striped(true).resizable(true).sense(egui::Sense::click()).cell_layout(centered);
            if duplicates { table = table.column(Column::initial(60.0)); }
            table = table.column(Column::initial(100.0)).column(Column::initial(220.0)).column(Column::initial(280.0)).column(Column::initial(60.0)).column(Column::remainder().at_least(200.0));
            if let Some(row) = scroll_to { table = table.scroll_to_row(row, Some(egui::Align::Center)); }
            let (sort_column, reverse) = (self.sort_column, self.reverse);
            table.header(theme::HEADER_HEIGHT, |mut row| {
                    if duplicates { row.col(|ui| { ui.label(egui::RichText::new("GROUP").size(theme::HEADER_FONT).color(egui::Color32::GRAY)); }); }
                    for (column,label) in ["DISC", "ARTIST", "TITLE", "TYPE", "PATH"].iter().enumerate() {
                        let arrow = if column == sort_column { if reverse { " ⏷" } else { " ⏶" } } else { "" };
                        row.col(|ui| {
                            let text = egui::RichText::new(format!("{label}{arrow}")).size(theme::HEADER_FONT).color(egui::Color32::GRAY);
                            if ui.add(egui::Label::new(text).sense(egui::Sense::click())).on_hover_cursor(egui::CursorIcon::PointingHand).clicked() { sort = Some(column); }
                        });
                    }
                }).body(|body| {
                    body.rows(theme::ROW_HEIGHT, self.visible.len(), |mut row| {
                        let index = row.index();
                        let track = &self.tracks[self.visible[index]];
                        row.set_selected(self.selection.contains(&track.path));
                        let group = if duplicates { self.row_group.get(index).copied() } else { None };
                        let starts_group = group.is_some_and(|g| g.1 && index > 0);
                        if let Some((id, _)) = group {
                            row.col(|ui| { if starts_group { theme::group_line(ui); } ui.add(egui::Label::new(egui::RichText::new(id.to_string()).size(theme::DETAIL_FONT)).selectable(false)); });
                        }
                        for column in 0..5 {
                            row.col(|ui| {
                                if starts_group { theme::group_line(ui); }
                                let value = cell(track,column);
                                let size = if column == 1 || column == 2 { theme::LIST_FONT } else { theme::DETAIL_FONT };
                                ui.add(egui::Label::new(egui::RichText::new(&value).size(size)).selectable(false).truncate()).on_hover_text(&value);
                            });
                        }
                        let response = row.response();
                        if response.clicked() || response.secondary_clicked() {
                            let modifiers = ctx.input(|i| i.modifiers);
                            selection_click = Some((track.path.clone(), modifiers.shift, modifiers.command, response.secondary_clicked()));
                        }
                        if response.double_clicked() { rename = Some(track.path.clone()); }
                        response.context_menu(|ui| {
                            if duplicates && ui.button("Show in library").clicked() { show_in_library = Some(track.path.clone()); ui.close(); }
                            if let Some(chosen) = path_menu(ui, &track.path) { path_action = Some(chosen); }
                            ui.separator();
                            let count = if self.selection.contains(&track.path) { selected } else { 1 };
                            if let Some(chosen) = track_menu(ui, count, busy) { track_action = Some(chosen); }
                            ui.separator();
                            if ui.button("Select all shown").clicked() { select_all = true; ui.close(); }
                            if ui.button("Clear selection").clicked() { clear_selection = true; ui.close(); }
                        });
                    });
                });
        });
        if let Some((path,range,toggle,right)) = selection_click { self.select_row(path,range,toggle,right); }
        if select_all { self.selection = self.visible.iter().map(|&i| self.tracks[i].path.clone()).collect(); }
        if clear_selection { self.selection.clear(); self.selection_anchor = None; }
        if let Some(path) = rename {
            if !busy { if let Some(track) = self.track(&path).cloned() { self.run_action(TrackAction::Rename, vec![track], &ctx); } }
        }
        if let Some(action) = track_action { let tracks = self.selected_tracks(); self.run_action(action, tracks, &ctx); }
        if let Some(action) = path_action { self.path_action(action, &ctx); }
        if let Some(path) = show_in_library { self.jump_to(&path); }
        if let Some(text) = self.alert.clone() {
            let mut close = false;
            egui::Window::new("Couldn't finish").collapsible(false).resizable(false).anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0]).default_width(520.0).show(&ctx, |ui| { theme::window_style(ui);
                ui.label(&text);
                ui.add_space(6.0);
                if ui.button("OK").clicked() { close = true; }
            });
            if close { self.alert = None; }
        }
        self.review_window(&ctx);
        self.edit_window(&ctx);
        self.history_window(&ctx);
        self.health_window(&ctx);
        self.details_window(&ctx);
        if let Some(column) = sort { if self.sort_column == column { self.reverse = !self.reverse; } else { self.sort_column = column; self.reverse = false; } self.refresh(); }
    }
}
fn main() -> eframe::Result {
    // The app name is also the storage folder for the saved library: keep it.
    eframe::run_native("Karaoke File Manager — Rust preview", eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default().with_title("Karaoke File Manager").with_inner_size([1200.0, 760.0]), ..Default::default()
    }, Box::new(|cc| {
        // Match SingWS 110%: scale the whole interface on top of system DPI.
        cc.egui_ctx.set_zoom_factor(1.1);
        theme::apply(&cc.egui_ctx);
        // Start empty every time: add a folder and scan. Save/Load library still work by hand.
        Ok(Box::new(Manager::restore(Library::default())))
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skipping_blocked_tracks_keeps_the_rest_and_their_pairs_count_as_one() {
        let request = |p: &str| RenameRequest { path: PathBuf::from(p), new_name: "x.cdg".into(), pair: true, expected: None, pattern: Pattern::default() };
        let job = PlanJob::Rename { requests: vec![request("/k/A - B.cdg"), request("/k/C - D.cdg"), request("/k/E - F.zip")], unchanged: 2, label: "Bulk".into() };
        // The plan reports the MP3 of the first pair as blocked: the whole track goes.
        let (job, left) = job.without(&[PathBuf::from("/k/a - b.MP3")]);
        assert_eq!(left, 2);
        let PlanJob::Rename { requests, unchanged, .. } = job else { panic!() };
        assert_eq!(requests.iter().map(|r| r.path.to_string_lossy().into_owned()).collect::<Vec<_>>(), ["/k/C - D.cdg", "/k/E - F.zip"]);
        assert_eq!(unchanged, 2);
        let (_, left) = PlanJob::Transform(Method::Zip, vec![PathBuf::from("/k/C - D.cdg")]).without(&[PathBuf::from("/other/C - D.cdg")]);
        assert_eq!(left, 1, "same name in another folder is a different track");
    }

    #[test]
    fn search_and_matching_view_preserve_all_tracks() {
        let mut manager = Manager::default();
        manager.merge(vec![
            Track::from_path("/a/D1 - Queen - SOS.zip".into()),
            Track::from_path("/b/D2 - QUEEN - SOS.cdg".into()),
            Track::from_path("/c/D3 - ABBA - Waterloo.mp4".into()),
        ]);
        manager.query = "queen sos".into();
        manager.refresh();
        assert_eq!(manager.visible.len(), 2);
        manager.query.clear();
        let queen: Vec<PathBuf> = manager.tracks.iter().filter(|t| t.artist.eq_ignore_ascii_case("queen")).map(|t| t.path.clone()).collect();
        let abba = manager.tracks.iter().find(|t| t.artist == "ABBA").unwrap().path.clone();
        manager.dup_groups = Some(vec![
            DuplicateGroup { id: 1, paths: queen, needs_fix: false, similar_artist: false, similar_title: false, case_only: false },
            DuplicateGroup { id: 2, paths: vec![abba.clone(), abba], needs_fix: true, similar_artist: true, similar_title: false, case_only: false },
        ]);
        manager.set_view(View::Duplicates);
        assert_eq!(manager.visible.len(), 3, "a file listed twice in a group shows once");
        assert_eq!(manager.row_group.iter().filter(|g| g.1).count(), 2);
        manager.dup_needs_fix = true; manager.refresh();
        assert_eq!(manager.row_group.iter().map(|g| g.0).collect::<Vec<_>>(), [2]);
        manager.dup_groups.as_mut().unwrap()[1].case_only = true;
        manager.dup_ignore_case = true; manager.refresh();
        assert!(manager.visible.is_empty(), "a capitals-only group is hidden when capitals are ignored");
        manager.dup_ignore_case = false;
        manager.dup_needs_fix = false; manager.query = "sos".into(); manager.refresh();
        assert_eq!(manager.visible.len(), 2, "search keeps whole groups that match");
        manager.jump_to(&manager.tracks[0].path.clone());
        assert!(manager.view == View::Library && manager.query.is_empty());
        assert_eq!(manager.tracks.len(), 3);
        assert_eq!(songbook(&manager.tracks).len(), 2);
    }

    #[test]
    fn repeated_load_does_not_duplicate_paths() {
        let mut manager = Manager::default();
        let track = Track::from_path("/missing/D1 - Artist - Song.zip".into());
        assert_eq!(manager.merge(vec![track.clone()]), 1);
        assert_eq!(manager.merge(vec![track]), 0);
        assert_eq!(manager.tracks.len(), 1);
    }
}

#[cfg(test)]
mod task_tests {
    use super::*;
    #[test]
    fn cancel_even_after_worker_finished_keeps_index_unchanged() {
        let mut manager = Manager::default();
        manager.merge(vec![Track::from_path("/old/D1 - Original - Song.zip".into())]);
        let before = serde_json::to_vec(&manager.library()).unwrap();
        manager.cancel.store(true, Ordering::Relaxed);
        manager.finish_work(WorkResult::Scan(ScanResult {
            tracks: vec![Track::from_path("/new/D2 - New - Song.zip".into())], warnings: vec![], cancelled: false,
        }));
        assert_eq!(serde_json::to_vec(&manager.library()).unwrap(), before);
        assert!(manager.notice.contains("canceled"));
    }
    #[test]
    fn completed_scan_adds_results_and_keeps_unavailable_old_entries() {
        let mut manager = Manager::default();
        manager.merge(vec![Track::from_path("/old/D1 - Original - Song.zip".into())]);
        manager.finish_work(WorkResult::Scan(ScanResult {
            tracks: vec![Track::from_path("/new/D2 - New - Song.zip".into())], warnings: vec![], cancelled: false,
        }));
        assert_eq!(manager.tracks.len(), 2);
    }
    #[test]
    fn files_moved_out_of_a_folder_leave_the_list_but_an_unplugged_drive_keeps_them() {
        let dir = tempfile::tempdir().unwrap();
        let songs = dir.path().canonicalize().unwrap().join("songs");
        fs::create_dir(&songs).unwrap();
        let (kept, twin, moved) = (songs.join("D1 - A - B.mp4"), songs.join("D2 - A - B.mp4"), songs.join("D3 - A - B.mp4"));
        for p in [&kept, &twin, &moved] { fs::write(p, b"x").unwrap(); }
        let unplugged = PathBuf::from("/Volumes/kfm-not-plugged-in/D4 - A - B.mp4");
        let mut manager = Manager::default();
        manager.roots = vec![Root { path: songs.clone(), pattern: Pattern::default() }, Root { path: "/Volumes/kfm-not-plugged-in".into(), pattern: Pattern::default() }];
        manager.merge(vec![Track::from_path(kept.clone()), Track::from_path(twin.clone()), Track::from_path(moved.clone()), Track::from_path(unplugged.clone())]);
        manager.selection = [moved.clone(), kept.clone()].into();
        manager.dup_groups = Some(vec![
            DuplicateGroup { id: 1, paths: vec![kept.clone(), moved.clone()], needs_fix: false, similar_artist: false, similar_title: false, case_only: false },
            DuplicateGroup { id: 2, paths: vec![kept.clone(), twin.clone(), unplugged.clone()], needs_fix: false, similar_artist: false, similar_title: false, case_only: false },
        ]);
        fs::remove_file(&moved).unwrap();
        let found = missing_tracks(&manager.tracks.iter().map(|t| t.path.clone()).collect::<Vec<_>>(), &manager.roots, &AtomicBool::new(false));
        assert_eq!(found, vec![moved.clone()]);
        manager.remove_missing(found);
        let paths: Vec<_> = manager.tracks.iter().map(|t| t.path.clone()).collect();
        assert_eq!(paths, vec![kept.clone(), twin, unplugged]);
        assert_eq!(manager.selection, [kept.clone()].into());
        assert_eq!(manager.dup_groups.as_ref().unwrap()[0].paths, vec![kept.clone()], "the song left behind stays in its group");
        assert!(manager.notice.contains("Removed 1 track "));
        // An entry outside every added folder (e.g. moved to "Dupe Moved") goes; its file isn't touched.
        let elsewhere = dir.path().canonicalize().unwrap().join("Dupe Moved/D6 - A - B.mp4");
        manager.merge(vec![Track::from_path(elsewhere.clone())]);
        manager.drop_outside_folders();
        assert!(manager.track(&elsewhere).is_none());
        assert_eq!(manager.tracks.len(), 3);
        // A file put back before the result is applied stays.
        let mut manager2 = Manager::default();
        manager2.roots = manager.roots.clone();
        let back = songs.join("D5 - A - B.mp4");
        fs::write(&back, b"x").unwrap();
        manager2.merge(vec![Track::from_path(back.clone())]);
        manager2.remove_missing(vec![back]);
        assert_eq!(manager2.tracks.len(), 1);
    }
    #[test]
    fn canceled_report_preserves_previous_report_and_library() {
        let mut manager = Manager::default();
        manager.health = Some(HealthReport { checked: 42, ..Default::default() });
        manager.finish_work(WorkResult::Health(HealthReport { cancelled: true, ..Default::default() }));
        assert_eq!(manager.health.as_ref().unwrap().checked, 42);
        assert!(manager.tracks.is_empty());
    }
}

#[cfg(test)]
mod selection_tests {
    use super::*;
    fn manager() -> Manager {
        let mut manager = Manager::default();
        manager.merge((0..5).map(|i| Track::from_path(format!("/songs/D{i} - Artist - Title{i}.zip").into())).collect());
        manager
    }
    fn path(manager: &Manager, row: usize) -> PathBuf { manager.tracks[manager.visible[row]].path.clone() }
    #[test]
    fn normal_toggle_and_range_selection() {
        let mut manager = manager();
        let a=path(&manager,0); let b=path(&manager,1); let d=path(&manager,3);
        manager.select_row(a.clone(),false,false,false);
        manager.select_row(b.clone(),false,true,false);
        assert_eq!(manager.selection.len(),2);
        manager.select_row(b.clone(),false,true,false);
        assert_eq!(manager.selection,HashSet::from([a]));
        manager.select_row(b.clone(),false,false,false);
        manager.select_row(d.clone(),true,false,false);
        assert_eq!(manager.selection.len(),3);
        assert!(manager.selection.contains(&b) && manager.selection.contains(&d));
    }
    #[test]
    fn right_click_preserves_group_unless_clicked_outside_selection() {
        let mut manager = manager();
        let a=path(&manager,0);let b=path(&manager,1);let c=path(&manager,2);
        manager.select_row(a.clone(),false,false,false);
        manager.select_row(b.clone(),false,true,false);
        manager.select_row(a.clone(),false,false,true);
        assert_eq!(manager.selection.len(),2);
        manager.select_row(c.clone(),false,false,true);
        assert_eq!(manager.selection,HashSet::from([c]));
    }
    #[test]
    fn sorting_preserves_selected_paths_and_filter_excludes_hidden_tracks() {
        let mut manager = manager();
        let a=path(&manager,0);let d=path(&manager,3);
        manager.select_row(a.clone(),false,false,false);
        manager.select_row(d.clone(),false,true,false);
        manager.reverse=true;manager.refresh();
        assert_eq!(manager.selection,HashSet::from([a.clone(),d]));
        manager.query="Title0".into();manager.refresh();
        assert_eq!(manager.selection,HashSet::from([a]));
        assert!(manager.selection_anchor.is_none());
    }
}

#[cfg(all(test, any(target_os="macos", target_os="linux")))]
mod move_index_tests {
    use super::*;
    #[test]
    fn index_follows_move_undo_and_restart_without_changing_metadata() {
        let dir=tempfile::tempdir().unwrap();
        let source=dir.path().join("source");let destination=dir.path().join("dest");let journals=dir.path().join("journal");
        fs::create_dir(&source).unwrap();fs::create_dir(&destination).unwrap();
        let song=source.join("D1 - Artist - Song.zip");fs::write(&song,b"precious karaoke").unwrap();
        let song=song.canonicalize().unwrap();
        let mut manager=Manager::default();manager.merge(vec![Track::from_path(song.clone())]);
        let saved=manager.library();
        let result=move_ops::apply(&move_plan::plan_moves(&manager.tracks,&destination),&journals).unwrap();
                manager.apply_engine_message(EngineMessage{snapshot:move_ops::snapshot(&journals),message:Some(result.message)});
        assert_eq!(manager.tracks[0].path,destination.canonicalize().unwrap().join(song.file_name().unwrap()));
        assert_eq!(manager.tracks[0].artist,"Artist");
        assert_eq!(manager.tracks[0].title,"Song");
        // The saved index predates the move, so restart must reconcile it from journals.
        let mut restarted=Manager::default();restarted.merge(saved.tracks);
                restarted.apply_engine_message(EngineMessage{snapshot:move_ops::snapshot(&journals),message:None});
        assert_eq!(restarted.tracks[0].path,manager.tracks[0].path);
        move_ops::recover(&result.record.as_ref().unwrap().path,&journals).unwrap();
                manager.apply_engine_message(EngineMessage{snapshot:move_ops::snapshot(&journals),message:Some("Restored".into())});
        assert_eq!(manager.tracks[0].path,song);
        assert_eq!(fs::read(&manager.tracks[0].path).unwrap(),b"precious karaoke");
    }
}

#[cfg(test)]
mod metadata_index_tests {
    use super::*;
    #[test]
    fn reparse_retains_saved_tags_and_switching_back_restores_filename_fields() {
        let mut manager=Manager::default();
        manager.roots.push(Root {path:"/songs".into(),pattern:Pattern::FileMetadata});
        let mut track=Track::from_pattern("/songs/D1 - Filename Artist - Filename Title.zip".into(),Pattern::FileMetadata);
        track.artist="Tagged Artist".into();track.title="Tagged Title".into();track.metadata_note=Some("Tags: artist, title".into());
        manager.merge(vec![track]);manager.reparse();
        assert_eq!(manager.tracks[0].artist,"Tagged Artist");
        assert_eq!(manager.tracks[0].title,"Tagged Title");
        manager.roots[0].pattern=Pattern::DiscidArtistTitle;manager.reparse();
        assert_eq!(manager.tracks[0].artist,"Filename Artist");
        assert_eq!(manager.tracks[0].title,"Filename Title");
        assert!(manager.tracks[0].metadata_note.is_none());
    }
}

#[cfg(all(test, any(target_os="macos", target_os="linux")))]
mod rename_index_tests {
    use super::*;
    #[test]
    fn rename_updates_fields_selection_and_duplicate_groups() {
        let dir=tempfile::tempdir().unwrap();
        let folder=dir.path().join("songs");fs::create_dir(&folder).unwrap();let folder=folder.canonicalize().unwrap();let journals=dir.path().join("journal");
        let song=folder.join("D1 - Queen - Bohemian Rapsody.zip");fs::write(&song,b"zip").unwrap();
        let mut manager=Manager::default();
        manager.roots.push(Root{path:folder.clone(),pattern:Pattern::DiscidArtistTitle});
        manager.merge(vec![Track::from_path(song.clone())]);
        manager.selection.insert(song.clone());
        let twin=folder.join("D2 - Queen - Bohemian Rhapsody.zip");fs::write(&twin,b"zip2").unwrap();
        manager.merge(vec![Track::from_path(twin.clone())]);
        manager.dup_groups=Some(vec![DuplicateGroup{id:1,paths:vec![song.clone(),twin],needs_fix:true,similar_artist:false,similar_title:true, case_only: false}]);
        let (requests,_)=edits::field_requests(&manager.tracks,&manager.roots,|t|(t.disc_id.clone(),t.artist.clone(),"Bohemian Rhapsody".into()));
        let outcome=move_ops::apply(&move_plan::plan_renames(&requests),&journals).unwrap();
        manager.apply_engine_message(EngineMessage{snapshot:move_ops::snapshot(&journals),message:Some(outcome.message)});
        let renamed=folder.join("D1 - Queen - Bohemian Rhapsody.zip");
        assert_eq!(manager.tracks[0].path,renamed);
        assert_eq!(manager.tracks[0].title,"Bohemian Rhapsody");
        assert!(manager.selection.contains(&renamed));
        assert_eq!(manager.dup_groups.as_ref().unwrap()[0].paths[0],renamed);
    }
    #[test]
    fn rename_onto_a_stale_entry_leaves_one_row() {
        let dir=tempfile::tempdir().unwrap();
        let folder=dir.path().join("songs");fs::create_dir(&folder).unwrap();let folder=folder.canonicalize().unwrap();let journals=dir.path().join("journal");
        let real=folder.join("D1 - ACDC - Rock 'N' Roll Dream.zip");fs::write(&real,b"zip").unwrap();
        let stale=folder.join("D1 - ACDC - Rock 'N Roll Dream.zip"); // in the library, no longer on disk
        let other=folder.join("D2 - ACDC - Rock 'N Roll Dream.cdg");fs::write(&other,b"cdg").unwrap();
        let mut manager=Manager::default();
        manager.roots.push(Root{path:folder.clone(),pattern:Pattern::DiscidArtistTitle});
        manager.merge(vec![Track::from_path(real.clone()),Track::from_path(stale.clone()),Track::from_path(other.clone())]);
        manager.dup_groups=Some(vec![DuplicateGroup{id:1,paths:vec![real.clone(),stale.clone(),other.clone()],needs_fix:true,similar_artist:false,similar_title:true, case_only: false}]);
        manager.set_view(View::Duplicates);
        let (requests,_)=edits::field_requests(&[manager.track(&real).unwrap().clone()],&manager.roots,|t|(t.disc_id.clone(),t.artist.clone(),"Rock 'N Roll Dream".into()));
        let outcome=move_ops::apply(&move_plan::plan_renames(&requests),&journals).unwrap();
        manager.apply_engine_message(EngineMessage{snapshot:move_ops::snapshot(&journals),message:Some(outcome.message)});
        assert_eq!(manager.tracks.iter().filter(|t|t.path==stale).count(),1);
        assert_eq!(manager.dup_groups.as_ref().unwrap()[0].paths,vec![stale.clone(),other.clone()]);
        assert_eq!(manager.visible.len(),2,"one row per file");
    }
}
