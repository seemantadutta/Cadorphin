//! Undo/redo: snapshots of a project's source files in `.cad/history/`.
//!
//! The files are the model's whole state, so undo puts an earlier set of files back, whoever
//! changed them (the Parameters panel, an agent, an editor), and the file watcher rebuilds as for
//! any edit. Each distinct file content is stored once, compressed, under `objects/<sha256>`;
//! `history.json` lists the steps. It is read afresh for every operation, so nothing is cached
//! that another Cadorphin window could change.
//!
//! Rules that keep it safe:
//! - Changes not yet recorded are recorded before any undo or redo, so they can be got back.
//! - Everything needed is read and verified before the first file is touched, and a failure
//!   part-way puts back what was there.
//! - A file is only deleted or overwritten if its current content is in the history.
//! - Only tracked files inside the project are touched, and never through a symlink.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};

const VERSION: u32 = 1;
pub const DEFAULT_STEPS: usize = 200;
/// File edits this close together (an agent working through one request) are one step.
const MERGE_FILES_MS: u64 = 5_000;
/// Changes to the same parameter this close together (arrow-key nudges) are one step.
const MERGE_PARAM_MS: u64 = 2_000;
const MAX_FILES: usize = 2_000;
/// Larger files (big STEP files in boards/) are left alone by undo.
const MAX_FILE_BYTES: u64 = 10 << 20;
const IGNORED_DIRS: &[&str] = &["__pycache__", "node_modules", "venv", "env", "site-packages"];

/// Is this project file (given by its path parts) part of the model? The file watcher uses the
/// same rule, so what triggers a rebuild and what undo covers are the same files.
pub fn is_tracked(parts: &[String]) -> bool {
    let Some(name) = parts.last() else { return false };
    if parts.iter().any(|p| p.starts_with('.') || IGNORED_DIRS.contains(&p.as_str())) || name.ends_with(".tmp") {
        return false;
    }
    let ext = Path::new(name).extension().and_then(|e| e.to_str()).unwrap_or("");
    ext == "py" || ext == "toml" || (parts.len() > 1 && (parts[0] == "boards" || parts[0] == "profiles"))
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct FileRef {
    hash: String,
    /// False: too large to store, so undo leaves it as it is.
    stored: bool,
}

type Files = BTreeMap<String, FileRef>;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Cause {
    /// The state when history began.
    Start,
    /// Files changed by an agent, an editor or a terminal command.
    Files,
    /// One parameter, set in the app.
    Param { name: String, from: String, to: String },
    /// Any other change made in the app.
    App { label: String },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Step {
    /// Names the step to the UI: positions shift as steps are dropped. Never reused.
    #[serde(default)]
    id: u64,
    files: Files,
    cause: Cause,
    label: String,
    time_ms: u64,
    /// Did model.py run? None until this state has been built.
    built: Option<bool>,
}

#[derive(Debug, Serialize, Deserialize)]
struct Journal {
    version: u32,
    steps: Vec<Step>,
    /// The step the project's files are at.
    pos: usize,
    /// The next change starts a new step, even if it comes soon (set after undo, redo and reopening).
    sealed: bool,
    #[serde(default)]
    next_id: u64,
}

/// What Undo and Redo would do now.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Status {
    pub undo: Option<String>,
    pub redo: Option<String>,
    /// The current state doesn't build and an earlier one did.
    pub back_to_working: bool,
    /// Every step, oldest first, and which one the project is at.
    pub steps: Vec<StepInfo>,
    pub pos: usize,
}

/// One row of the History pane.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct StepInfo {
    pub id: u64,
    pub label: String,
    /// Made in the app, rather than by an agent or editor.
    pub by_app: bool,
    pub time_ms: u64,
    pub built: Option<bool>,
    /// Files it changed (the first few).
    pub files: Vec<String>,
}

const MAX_FILES_SHOWN: usize = 12;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Move {
    Undo,
    Redo,
    BackToWorking,
    /// To the step with this id (a click in the History pane).
    Jump(u64),
}

#[derive(Debug, Serialize)]
pub struct Moved {
    /// The change that was undone or redone.
    pub label: String,
    pub files: Vec<String>,
    /// Files too large for the history, left as they are.
    pub skipped: Vec<String>,
}

pub fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

/// A scan of the project's tracked files: what they are, and their bytes (stored ones only).
struct Scan {
    files: Files,
    bytes: BTreeMap<String, Vec<u8>>,
}

pub struct History {
    root: PathBuf,
    dir: PathBuf,
    journal: Journal,
    max_steps: usize,
}

impl History {
    /// On opening the project: records its current files, as the first step or as changes made
    /// while Cadorphin was closed.
    pub fn begin_session(&mut self, now: u64) -> Result<(), String> {
        self.journal.sealed = true;
        self.record(Cause::Files, now)?;
        self.journal.sealed = true;
        self.save()
    }

    pub fn load(root: &Path, max_steps: usize) -> Result<Self, String> {
        let dir = root.join(".cad").join("history");
        fs::create_dir_all(dir.join("objects")).map_err(|e| format!("{}: {e}", dir.display()))?;
        let path = dir.join("history.json");
        let journal = match fs::read(&path) {
            Ok(bytes) => match serde_json::from_slice::<Journal>(&bytes) {
                Ok(j) if j.version == VERSION && j.pos < j.steps.len() && j.valid() => Some(j),
                _ => {
                    // Damaged, or from another version: keep it aside and start again
                    fs::rename(&path, dir.join("history.unreadable.json")).map_err(|e| format!("{}: {e}", path.display()))?;
                    None
                }
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(format!("{}: {e}", path.display())),
        };
        let journal = journal.unwrap_or(Journal { version: VERSION, steps: vec![], pos: 0, sealed: true, next_id: 1 });
        let journal = journal.with_ids();
        Ok(Self { root: root.to_path_buf(), dir, journal, max_steps: max_steps.max(2) })
    }

    pub fn status(&self) -> Status {
        let j = &self.journal;
        Status {
            undo: (j.pos > 0).then(|| j.steps[j.pos].label.clone()),
            redo: j.steps.get(j.pos + 1).map(|s| s.label.clone()),
            back_to_working: j.steps.get(j.pos).is_some_and(|s| s.built == Some(false)) && self.last_working().is_some(),
            steps: j.steps.iter().enumerate().map(|(i, s)| StepInfo {
                id: s.id,
                label: s.label.clone(),
                by_app: matches!(s.cause, Cause::Param { .. } | Cause::App { .. }),
                time_ms: s.time_ms,
                built: s.built,
                files: match i.checked_sub(1) {
                    Some(prev) => changed_files(&j.steps[prev].files, &s.files).into_iter().take(MAX_FILES_SHOWN).cloned().collect(),
                    None => vec![],
                },
            }).collect(),
            pos: j.pos,
        }
    }

    fn last_working(&self) -> Option<usize> {
        (0..self.journal.pos).rev().find(|&i| self.journal.steps[i].built == Some(true))
    }

    /// Records the project's files if they changed since the current step. True if they had.
    pub fn record(&mut self, cause: Cause, now: u64) -> Result<bool, String> {
        let scan = self.scan()?;
        self.record_scan(&scan, cause, now)
    }

    fn record_scan(&mut self, scan: &Scan, cause: Cause, now: u64) -> Result<bool, String> {
        let j = &self.journal;
        if j.steps.get(j.pos).is_some_and(|s| s.files == scan.files) {
            return Ok(false);
        }
        for (rel, bytes) in &scan.bytes {
            self.store(&scan.files[rel].hash, bytes)?;
        }
        let j = &mut self.journal;
        if j.steps.is_empty() {
            let label = "Start".to_string();
            let id = j.new_id();
            j.steps.push(Step { id, files: scan.files.clone(), cause: Cause::Start, label, time_ms: now, built: None });
            j.pos = 0;
            self.save()?;
            return Ok(true);
        }
        let dropped = j.steps.len() > j.pos + 1;
        j.steps.truncate(j.pos + 1); // a new change ends what could be redone
        let (cause, id) = match j.merged_cause(&cause, now) {
            Some(merged) => {
                let id = j.steps[j.pos].id;
                j.steps.pop();
                j.pos -= 1;
                (merged, id)
            }
            None => (cause, j.new_id()),
        };
        // Merging may cancel out: the files are back to what they were before
        if j.steps[j.pos].files != scan.files {
            let label = label_for(&cause, &j.steps[j.pos].files, &scan.files);
            j.steps.push(Step { id, files: scan.files.clone(), cause, label, time_ms: now, built: None });
            j.pos += 1;
            j.sealed = false;
        } else {
            j.sealed = true;
        }
        let pruned = j.steps.len() > self.max_steps;
        if pruned {
            let extra = j.steps.len() - self.max_steps;
            j.steps.drain(..extra);
            j.pos -= extra;
        }
        self.save()?;
        if dropped || pruned {
            self.collect_garbage();
        }
        Ok(true)
    }

    /// Notes whether the model ran, if `files_id` (from `state_id`) is still the current state.
    pub fn mark_built(&mut self, files_id: &str, ok: bool) -> Result<(), String> {
        let pos = self.journal.pos;
        if let Some(step) = self.journal.steps.get_mut(pos) {
            if id_of(&step.files) == files_id && step.built != Some(ok) {
                step.built = Some(ok);
                self.save()?;
            }
        }
        Ok(())
    }

    /// Identifies the project's files as they are on disk now.
    pub fn state_id(&self) -> Result<String, String> {
        Ok(id_of(&self.scan()?.files))
    }

    /// Undoes or redoes. None if there is nothing to undo or redo.
    pub fn go(&mut self, to: Move, now: u64) -> Result<Option<Moved>, String> {
        let scan = self.scan()?;
        self.record_scan(&scan, Cause::Files, now)?; // anything not recorded yet can be got back
        let pos = self.journal.pos;
        let (target, label) = match to {
            Move::Undo if pos > 0 => (pos - 1, self.journal.steps[pos].label.clone()),
            Move::Redo if pos + 1 < self.journal.steps.len() => (pos + 1, self.journal.steps[pos + 1].label.clone()),
            Move::BackToWorking => match self.last_working() {
                Some(i) => (i, self.journal.steps[i].label.clone()),
                None => return Ok(None),
            },
            Move::Jump(id) => match self.journal.steps.iter().position(|s| s.id == id) {
                Some(i) if i == pos => return Ok(None),
                Some(i) => (i, self.journal.steps[i].label.clone()),
                // Usually because files had changed unrecorded, which ended what could be redone
                None => return Err("That change is no longer in the history".into()),
            },
            _ => return Ok(None),
        };
        let goal = self.journal.steps[target].files.clone();
        let (files, skipped) = self.restore(&scan, &goal)?;
        // Files too large for the history stay as they are, in every step from here on the disk's way
        let disk = &scan.files;
        let step = &mut self.journal.steps[target];
        for rel in &skipped {
            match disk.get(rel) {
                Some(f) => step.files.insert(rel.clone(), f.clone()),
                None => step.files.remove(rel),
            };
        }
        self.journal.pos = target;
        self.journal.sealed = true;
        self.save()?;
        let note = json!({
            "action": match to { Move::Undo => "undo", Move::Redo => "redo", Move::BackToWorking => "back_to_working", Move::Jump(_) => "go_to_state_after" },
            "change": label, "files": files, "time_ms": now,
        });
        let _ = write_atomic(&self.dir.join("last-undo.json"), note.to_string().as_bytes());
        Ok(Some(Moved { label, files, skipped }))
    }

    /// Makes the files on disk match `goal`. Returns the files it changed and those it had to leave.
    fn restore(&self, scan: &Scan, goal: &Files) -> Result<(Vec<String>, Vec<String>), String> {
        let mut writes: Vec<(&String, Vec<u8>)> = vec![];
        let mut deletes: Vec<&String> = vec![];
        let mut skipped = vec![];
        let names: BTreeSet<&String> = scan.files.keys().chain(goal.keys()).collect();
        for rel in names {
            let (now, want) = (scan.files.get(rel), goal.get(rel));
            if now == want {
                continue;
            }
            if now.is_some_and(|f| !f.stored) || want.is_some_and(|f| !f.stored) {
                skipped.push(rel.clone());
                continue;
            }
            self.check_path(rel)?;
            match want {
                Some(f) => writes.push((rel, self.fetch(&f.hash)?)),
                None => deletes.push(rel),
            }
        }
        let done = || -> Result<(), String> {
            // Deletions first: on Windows and macOS, Lid.py and lid.py are the same file
            for rel in &deletes {
                let p = self.root.join(rel);
                fs::remove_file(&p).map_err(|e| format!("{}: {e}", p.display()))?;
            }
            for (rel, bytes) in &writes {
                let p = self.root.join(rel);
                if let Some(parent) = p.parent() {
                    fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
                }
                write_atomic(&p, bytes)?;
            }
            Ok(())
        };
        if let Err(e) = done() {
            let mut lost = vec![];
            for (rel, _) in &writes {
                if !scan.files.contains_key(*rel) {
                    let _ = fs::remove_file(self.root.join(rel));
                }
            }
            for rel in deletes.iter().copied().chain(writes.iter().map(|w| w.0)) {
                if let Some(bytes) = scan.bytes.get(rel) {
                    let p = self.root.join(rel);
                    if fs::read(&p).ok().as_ref() != Some(bytes) && write_atomic(&p, bytes).is_err() {
                        lost.push(rel.clone());
                    }
                }
            }
            return Err(if lost.is_empty() {
                format!("{e}. Nothing was changed.")
            } else {
                format!("{e}. Could not put back {}; its content is kept in .cad/history.", lost.join(", "))
            });
        }
        let mut changed: Vec<String> = deletes.into_iter().cloned().chain(writes.into_iter().map(|w| w.0.clone())).collect();
        changed.sort();
        Ok((changed, skipped))
    }

    /// A path from the journal must be a tracked file inside the project, not reached by a symlink.
    fn check_path(&self, rel: &str) -> Result<(), String> {
        if !valid_rel(rel) {
            return Err(format!("{rel} is not a project file"));
        }
        let mut p = self.root.clone();
        for part in rel.split('/') {
            p.push(part);
            if fs::symlink_metadata(&p).is_ok_and(|m| m.file_type().is_symlink()) {
                return Err(format!("{rel} is a link, so undo leaves it alone"));
            }
        }
        Ok(())
    }

    fn scan(&self) -> Result<Scan, String> {
        let mut scan = Scan { files: Files::new(), bytes: BTreeMap::new() };
        let mut dirs: Vec<Vec<String>> = vec![vec![]];
        while let Some(parts) = dirs.pop() {
            let dir = parts.iter().fold(self.root.clone(), |p, part| p.join(part));
            let entries = match fs::read_dir(&dir) {
                Ok(e) => e,
                Err(e) if !parts.is_empty() && e.kind() == std::io::ErrorKind::NotFound => continue, // just deleted
                Err(e) => return Err(format!("{}: {e}", dir.display())),
            };
            for entry in entries {
                let entry = entry.map_err(|e| format!("{}: {e}", dir.display()))?;
                let Ok(name) = entry.file_name().into_string() else { continue };
                let Ok(kind) = entry.file_type() else { continue };
                let mut child = parts.clone();
                child.push(name.clone());
                if kind.is_dir() {
                    let venv = entry.path().join("pyvenv.cfg").exists();
                    if !name.starts_with('.') && !IGNORED_DIRS.contains(&name.as_str()) && !venv {
                        dirs.push(child);
                    }
                } else if kind.is_file() && is_tracked(&child) {
                    self.scan_file(&entry.path(), child.join("/"), &mut scan)?;
                    if scan.files.len() > MAX_FILES {
                        return Err(format!("Undo is off: the project has more than {MAX_FILES} source files"));
                    }
                }
            }
        }
        Ok(scan)
    }

    fn scan_file(&self, path: &Path, rel: String, scan: &mut Scan) -> Result<(), String> {
        let gone = |e: &std::io::Error| e.kind() == std::io::ErrorKind::NotFound;
        let meta = match fs::metadata(path) {
            Ok(m) => m,
            Err(e) if gone(&e) => return Ok(()),
            Err(e) => return Err(format!("{}: {e}", path.display())),
        };
        if meta.len() > MAX_FILE_BYTES {
            let time = meta.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map(|d| d.as_nanos()).unwrap_or(0);
            scan.files.insert(rel, FileRef { hash: format!("large:{}:{time}", meta.len()), stored: false });
            return Ok(());
        }
        match fs::read(path) {
            Ok(bytes) => {
                scan.files.insert(rel.clone(), FileRef { hash: hash(&bytes), stored: true });
                scan.bytes.insert(rel, bytes);
                Ok(())
            }
            Err(e) if gone(&e) => Ok(()),
            Err(e) => Err(format!("{}: {e}", path.display())),
        }
    }

    fn object(&self, hash: &str) -> PathBuf {
        self.dir.join("objects").join(hash)
    }

    fn store(&self, hash: &str, bytes: &[u8]) -> Result<(), String> {
        let path = self.object(hash);
        if path.is_file() {
            return Ok(());
        }
        let mut enc = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        let packed = enc.write_all(bytes).and_then(|_| enc.finish()).map_err(|e| e.to_string())?;
        write_atomic(&path, &packed)
    }

    fn fetch(&self, want: &str) -> Result<Vec<u8>, String> {
        let damaged = || "That step's files are missing or damaged in .cad/history".to_string();
        let packed = fs::read(self.object(want)).map_err(|_| damaged())?;
        let mut bytes = vec![];
        flate2::read::ZlibDecoder::new(&packed[..])
            .take(MAX_FILE_BYTES + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| damaged())?;
        if hash(&bytes) != want {
            return Err(damaged());
        }
        Ok(bytes)
    }

    fn save(&self) -> Result<(), String> {
        let bytes = serde_json::to_vec(&self.journal).map_err(|e| e.to_string())?;
        write_atomic(&self.dir.join("history.json"), &bytes)
    }

    /// Removes stored contents no step uses any more.
    fn collect_garbage(&self) {
        let used: BTreeSet<&str> = self.journal.steps.iter().flat_map(|s| s.files.values().map(|f| f.hash.as_str())).collect();
        for entry in fs::read_dir(self.dir.join("objects")).into_iter().flatten().flatten() {
            if entry.file_name().to_str().is_some_and(|n| !used.contains(n)) {
                let _ = fs::remove_file(entry.path());
            }
        }
    }
}

impl Journal {
    fn new_id(&mut self) -> u64 {
        self.next_id += 1;
        self.next_id - 1
    }

    /// Histories written before steps had ids get them now; later loads of the same file agree.
    fn with_ids(mut self) -> Self {
        let distinct: BTreeSet<u64> = self.steps.iter().map(|s| s.id).collect();
        if distinct.len() != self.steps.len() || distinct.contains(&0) {
            for (i, s) in self.steps.iter_mut().enumerate() {
                s.id = i as u64 + 1;
            }
        }
        let max = self.steps.iter().map(|s| s.id).max().unwrap_or(0);
        self.next_id = self.next_id.max(max.saturating_add(1));
        self
    }

    /// The cause of the current step if this change belongs to it.
    fn merged_cause(&self, cause: &Cause, now: u64) -> Option<Cause> {
        if self.sealed || self.pos == 0 {
            return None;
        }
        let step = &self.steps[self.pos];
        let age = now.saturating_sub(step.time_ms);
        match (&step.cause, cause) {
            (Cause::Files, Cause::Files) if age <= MERGE_FILES_MS => Some(Cause::Files),
            (Cause::Param { name: a, from, .. }, Cause::Param { name: b, to, .. }) if a == b && age <= MERGE_PARAM_MS => {
                Some(Cause::Param { name: a.clone(), from: from.clone(), to: to.clone() })
            }
            _ => None,
        }
    }

    /// Only project files and real object names: the journal is a file anyone could have edited.
    fn valid(&self) -> bool {
        self.steps.iter().flat_map(|s| s.files.iter()).all(|(rel, f)| {
            valid_rel(rel) && (!f.stored || (f.hash.len() == 64 && f.hash.chars().all(|c| c.is_ascii_hexdigit())))
        })
    }
}

fn valid_rel(rel: &str) -> bool {
    let plain = Path::new(rel).components().all(|c| matches!(c, Component::Normal(_)));
    let parts: Vec<String> = rel.split('/').map(str::to_string).collect();
    plain && !rel.contains(['\\', ':']) && parts.iter().all(|p| !p.is_empty()) && is_tracked(&parts)
}

fn changed_files<'a>(before: &'a Files, after: &'a Files) -> BTreeSet<&'a String> {
    before.keys().chain(after.keys()).filter(|r| before.get(*r) != after.get(*r)).collect()
}

fn label_for(cause: &Cause, before: &Files, after: &Files) -> String {
    match cause {
        Cause::Start => "Start".into(),
        Cause::Param { name, from, to } => format!("{name} {from} → {to}"),
        Cause::App { label } => label.clone(),
        Cause::Files => {
            match changed_files(before, after).iter().collect::<Vec<_>>().as_slice() {
                [one] => format!("edit to {one}"),
                [a, b] => format!("edits to {a} and {b}"),
                many => format!("edits to {} files", many.len()),
            }
        }
    }
}

fn hash(bytes: &[u8]) -> String {
    Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
}

fn id_of(files: &Files) -> String {
    hash(&serde_json::to_vec(files).unwrap_or_default())
}

/// Writes `<name>.tmp` next to the file, then renames it, so no reader sees half a file.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let tmp = path.with_file_name(format!(".{name}.cadorphin.tmp"));
    let perms = fs::metadata(path).ok().map(|m| m.permissions());
    let written = fs::write(&tmp, bytes).and_then(|_| match perms {
        Some(p) if !p.readonly() => fs::set_permissions(&tmp, p),
        _ => Ok(()),
    });
    written.and_then(|_| fs::rename(&tmp, path)).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        format!("{}: {e}", path.display())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    struct Project(PathBuf);

    impl Project {
        fn new() -> Self {
            static N: AtomicU32 = AtomicU32::new(0);
            let n = N.fetch_add(1, Ordering::Relaxed);
            let root = std::env::temp_dir().join(format!("cadorphin-history-{}-{n}", std::process::id()));
            let _ = fs::remove_dir_all(&root);
            fs::create_dir_all(&root).unwrap();
            let p = Self(root);
            p.write("model.py", "v1");
            p.write("params.toml", "wall = 2");
            p
        }
        fn write(&self, rel: &str, text: &str) {
            let p = self.0.join(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, text).unwrap();
        }
        fn read(&self, rel: &str) -> Option<String> {
            fs::read_to_string(self.0.join(rel)).ok()
        }
        fn open(&self) -> History {
            let mut h = History::load(&self.0, DEFAULT_STEPS).unwrap();
            h.begin_session(0).unwrap();
            h
        }
        fn objects(&self) -> usize {
            fs::read_dir(self.0.join(".cad/history/objects")).unwrap().count()
        }
    }

    impl Drop for Project {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn param(from: &str, to: &str) -> Cause {
        Cause::Param { name: "wall".into(), from: from.into(), to: to.into() }
    }

    #[test]
    fn undo_and_redo_restore_exact_bytes() {
        let p = Project::new();
        p.write("model.py", "a\r\nb\n");
        let mut h = p.open();
        assert_eq!((h.status().undo, h.status().redo), (None, None));
        p.write("model.py", "changed");
        assert!(h.record(Cause::Files, 10_000).unwrap());
        assert_eq!(h.status().undo.as_deref(), Some("edit to model.py"));

        let moved = h.go(Move::Undo, 20_000).unwrap().unwrap();
        assert_eq!(moved.files, ["model.py"]);
        assert_eq!(p.read("model.py").unwrap(), "a\r\nb\n");
        assert!(!h.record(Cause::Files, 20_300).unwrap(), "our own restore is not a new change");
        assert_eq!(h.status().redo.as_deref(), Some("edit to model.py"));
        assert!(h.go(Move::Undo, 21_000).unwrap().is_none());

        h.go(Move::Redo, 22_000).unwrap().unwrap();
        assert_eq!(p.read("model.py").unwrap(), "changed");
        assert!(h.go(Move::Redo, 23_000).unwrap().is_none());
        assert!(p.read(".cad/history/last-undo.json").unwrap().contains("redo"));
    }

    #[test]
    fn created_and_deleted_files_come_and_go() {
        let p = Project::new();
        let mut h = p.open();
        p.write("boards/feather.step", "STEP");
        fs::remove_file(p.0.join("params.toml")).unwrap();
        h.record(Cause::Files, 10_000).unwrap();
        h.go(Move::Undo, 20_000).unwrap();
        assert_eq!(p.read("boards/feather.step"), None);
        assert_eq!(p.read("params.toml").unwrap(), "wall = 2");
        h.go(Move::Redo, 30_000).unwrap();
        assert_eq!(p.read("boards/feather.step").unwrap(), "STEP");
        assert_eq!(p.read("params.toml"), None);
    }

    #[test]
    fn unrelated_files_are_never_touched() {
        let p = Project::new();
        for f in ["CLAUDE.md", "notes.txt", ".venv/x.py", "venv/y.py", ".git/z.py", "myenv/lib/w.py"] {
            p.write(f, "old");
        }
        p.write("myenv/pyvenv.cfg", "");
        let mut h = p.open();
        p.write("model.py", "v2");
        for f in ["CLAUDE.md", "notes.txt", ".venv/x.py", "venv/y.py", ".git/z.py", "myenv/lib/w.py"] {
            p.write(f, "new");
        }
        h.record(Cause::Files, 10_000).unwrap();
        assert_eq!(h.go(Move::Undo, 20_000).unwrap().unwrap().files, ["model.py"]);
        for f in ["CLAUDE.md", "notes.txt", ".venv/x.py", "venv/y.py", ".git/z.py", "myenv/lib/w.py"] {
            assert_eq!(p.read(f).unwrap(), "new", "{f}");
        }
    }

    #[test]
    fn quick_file_edits_merge_but_app_changes_stay_apart() {
        let p = Project::new();
        let mut h = p.open();
        p.write("model.py", "v2");
        h.record(Cause::Files, 10_000).unwrap();
        p.write("params.toml", "wall = 3");
        h.record(Cause::Files, 14_000).unwrap(); // same burst
        assert_eq!(h.status().undo.as_deref(), Some("edits to model.py and params.toml"));
        p.write("params.toml", "wall = 4");
        h.record(param("3", "4"), 15_000).unwrap();
        p.write("model.py", "v3");
        h.record(Cause::Files, 16_000).unwrap(); // not merged into the parameter change
        p.write("model.py", "v4");
        h.record(Cause::Files, 30_000).unwrap(); // a later edit
        let mut labels = vec![];
        while let Some(m) = h.go(Move::Undo, 40_000).unwrap() {
            labels.push(m.label);
        }
        assert_eq!(labels, ["edit to model.py", "edit to model.py", "wall 3 → 4", "edits to model.py and params.toml"]);
        assert_eq!(p.read("model.py").unwrap(), "v1");
    }

    #[test]
    fn nudging_one_parameter_is_one_step_and_back_again_is_none() {
        let p = Project::new();
        let mut h = p.open();
        for (i, v) in ["3", "4", "5"].iter().enumerate() {
            p.write("params.toml", &format!("wall = {v}"));
            h.record(param(["2", "3", "4"][i], v), 10_000 + 500 * i as u64).unwrap();
        }
        assert_eq!(h.status().undo.as_deref(), Some("wall 2 → 5"));
        p.write("params.toml", "wall = 2");
        h.record(param("5", "2"), 12_000).unwrap();
        assert_eq!(h.status().undo, None);
    }

    #[test]
    fn unrecorded_changes_are_kept_before_undo() {
        let p = Project::new();
        let mut h = p.open();
        p.write("model.py", "v2");
        h.record(Cause::Files, 10_000).unwrap();
        p.write("model.py", "the agent is mid-edit"); // the watcher has not reported this yet
        h.go(Move::Undo, 60_000).unwrap();
        assert_eq!(p.read("model.py").unwrap(), "v2");
        h.go(Move::Redo, 61_000).unwrap();
        assert_eq!(p.read("model.py").unwrap(), "the agent is mid-edit");
    }

    #[test]
    fn a_new_change_after_undo_replaces_redo() {
        let p = Project::new();
        let mut h = p.open();
        p.write("model.py", "v2");
        h.record(Cause::Files, 10_000).unwrap();
        p.write("model.py", "v3");
        h.record(Cause::Files, 20_000).unwrap();
        h.go(Move::Undo, 20_100).unwrap();
        p.write("model.py", "other");
        h.record(Cause::Files, 20_200).unwrap(); // soon after, but never merged into what was undone
        assert_eq!(h.status().redo, None);
        h.go(Move::Undo, 30_000).unwrap();
        assert_eq!(p.read("model.py").unwrap(), "v2");
    }

    #[test]
    fn survives_reopening_and_records_changes_made_meanwhile() {
        let p = Project::new();
        {
            let mut h = p.open();
            p.write("model.py", "v2");
            h.record(Cause::Files, 10_000).unwrap();
        }
        p.write("model.py", "v3"); // edited while the app was closed
        let mut h = History::load(&p.0, DEFAULT_STEPS).unwrap();
        h.begin_session(10_500).unwrap();
        h.go(Move::Undo, 20_000).unwrap();
        assert_eq!(p.read("model.py").unwrap(), "v2");
        h.go(Move::Undo, 20_000).unwrap();
        assert_eq!(p.read("model.py").unwrap(), "v1");
    }

    #[test]
    fn back_to_the_last_working_build() {
        let p = Project::new();
        let mut h = p.open();
        let id = h.state_id().unwrap();
        h.mark_built(&id, true).unwrap();
        for (i, v) in ["broken 1", "broken 2"].iter().enumerate() {
            p.write("model.py", v);
            h.record(Cause::Files, 10_000 * (i as u64 + 1)).unwrap();
            let id = h.state_id().unwrap();
            h.mark_built(&id, false).unwrap();
        }
        h.mark_built("some other state", true).unwrap(); // a build of files that have since changed
        assert!(h.status().back_to_working);
        h.go(Move::BackToWorking, 90_000).unwrap().unwrap();
        assert_eq!(p.read("model.py").unwrap(), "v1");
        assert!(!h.status().back_to_working);
        assert!(h.status().redo.is_some());
    }

    #[test]
    fn a_damaged_object_changes_nothing() {
        let p = Project::new();
        let mut h = p.open();
        p.write("model.py", "v2");
        p.write("params.toml", "wall = 9");
        h.record(Cause::Files, 10_000).unwrap();
        fs::write(h.object(&hash(b"wall = 2")), "garbage").unwrap();
        assert!(h.go(Move::Undo, 20_000).is_err());
        assert_eq!(p.read("model.py").unwrap(), "v2");
        assert_eq!(p.read("params.toml").unwrap(), "wall = 9");
    }

    #[test]
    fn a_failed_restore_puts_everything_back() {
        let p = Project::new();
        p.write("zz.py", "z1");
        let mut h = p.open();
        p.write("model.py", "v2");
        p.write("new.py", "n");
        fs::remove_file(p.0.join("zz.py")).unwrap();
        h.record(Cause::Files, 10_000).unwrap();
        fs::create_dir_all(p.0.join("zz.py/in_the_way")).unwrap(); // zz.py can't be written back
        let err = h.go(Move::Undo, 20_000).unwrap_err();
        assert!(err.contains("Nothing was changed"), "{err}");
        assert_eq!(p.read("model.py").unwrap(), "v2");
        assert_eq!(p.read("new.py").unwrap(), "n");
        fs::remove_dir_all(p.0.join("zz.py")).unwrap();
        h.go(Move::Undo, 30_000).unwrap().unwrap(); // and undo still works afterwards
        assert_eq!(p.read("zz.py").unwrap(), "z1");
    }

    #[test]
    fn a_damaged_or_hostile_journal_starts_afresh() {
        for bad in [
            "{not json".to_string(),
            r#"{"version":1,"steps":[],"pos":5,"sealed":true}"#.to_string(),
            format!(
                r#"{{"version":1,"pos":0,"sealed":true,"steps":[{{"files":{{"../evil.py":{{"hash":"{}","stored":true}}}},"cause":"Files","label":"x","time_ms":0,"built":null}}]}}"#,
                "a".repeat(64)
            ),
        ] {
            let p = Project::new();
            fs::create_dir_all(p.0.join(".cad/history")).unwrap();
            fs::write(p.0.join(".cad/history/history.json"), bad).unwrap();
            let mut h = p.open();
            assert_eq!((h.status().undo, h.status().redo, h.status().steps.len()), (None, None, 1));
            assert!(p.0.join(".cad/history/history.unreadable.json").is_file());
            assert!(h.go(Move::Undo, 1).unwrap().is_none());
        }
    }

    #[test]
    fn jumping_to_any_step() {
        let p = Project::new();
        let mut h = p.open();
        for v in 2..6u64 {
            p.write("model.py", &format!("v{v}"));
            h.record(Cause::Files, v * 10_000).unwrap();
        }
        let s = h.status();
        assert_eq!((s.steps.len(), s.pos), (5, 4));
        assert_eq!(s.steps[1].files, ["model.py"]);
        assert!(!s.steps[1].by_app);
        h.go(Move::Jump(s.steps[1].id), 100_000).unwrap().unwrap();
        assert_eq!(p.read("model.py").unwrap(), "v2");
        assert_eq!(h.status().steps, s.steps, "jumping back keeps the later steps");
        h.go(Move::Jump(s.steps[4].id), 100_000).unwrap().unwrap();
        assert_eq!(p.read("model.py").unwrap(), "v5");
        assert!(h.go(Move::Jump(s.steps[4].id), 100_000).unwrap().is_none()); // already there
        assert!(h.go(Move::Jump(999), 100_000).is_err());

        // A step dropped by a new change is never mistaken for the one that took its place
        h.go(Move::Jump(s.steps[2].id), 110_000).unwrap();
        p.write("model.py", "other");
        h.record(Cause::Files, 120_000).unwrap();
        for gone in [s.steps[3].id, s.steps[4].id] {
            assert!(h.go(Move::Jump(gone), 130_000).is_err());
        }
        assert_eq!(p.read("model.py").unwrap(), "other");
    }

    #[test]
    fn unrecorded_changes_survive_a_jump() {
        let p = Project::new();
        let mut h = p.open();
        for v in 2..5u64 {
            p.write("model.py", &format!("v{v}"));
            h.record(Cause::Files, v * 10_000).unwrap();
        }
        let s = h.status();
        h.go(Move::Jump(s.steps[1].id), 90_000).unwrap();
        p.write("model.py", "mid-edit"); // not reported yet, and it ends the redo steps
        assert!(h.go(Move::Jump(s.steps[3].id), 95_000).is_err());
        assert_eq!(p.read("model.py").unwrap(), "mid-edit");
        h.go(Move::Jump(s.steps[0].id), 99_000).unwrap().unwrap();
        h.go(Move::Redo, 99_000).unwrap();
        h.go(Move::Redo, 99_000).unwrap();
        assert_eq!(p.read("model.py").unwrap(), "mid-edit");
    }

    #[test]
    fn a_history_from_before_steps_had_ids_still_loads() {
        let p = Project::new();
        let mut h = p.open();
        p.write("model.py", "v2");
        h.record(Cause::Files, 10_000).unwrap();
        let mut j: serde_json::Value = serde_json::from_slice(&fs::read(h.dir.join("history.json")).unwrap()).unwrap();
        j.as_object_mut().unwrap().remove("next_id");
        for s in j["steps"].as_array_mut().unwrap() {
            s.as_object_mut().unwrap().remove("id");
        }
        fs::write(h.dir.join("history.json"), j.to_string()).unwrap();
        let mut h = History::load(&p.0, DEFAULT_STEPS).unwrap();
        let ids: Vec<u64> = h.status().steps.iter().map(|s| s.id).collect();
        assert_eq!(ids, [1, 2]);
        h.go(Move::Jump(1), 20_000).unwrap().unwrap();
        assert_eq!(p.read("model.py").unwrap(), "v1");
        p.write("model.py", "v3");
        h.record(Cause::Files, 30_000).unwrap();
        assert_eq!(h.status().steps[1].id, 3);
    }

    #[test]
    fn paths_that_undo_may_touch() {
        for good in ["model.py", "boards/a/b.step", "profiles/x.json", "lib/util.py"] {
            assert!(valid_rel(good), "{good}");
        }
        for bad in ["", "../a.py", "/a.py", "C:/a.py", r"..\a.py", "a//b.py", "./a.py", ".git/a.py", "CLAUDE.md", "boards", ".cad/x.py"] {
            assert!(!valid_rel(bad), "{bad}");
        }
    }

    #[test]
    fn large_files_are_left_alone() {
        let p = Project::new();
        p.write("boards/big.step", &"x".repeat(MAX_FILE_BYTES as usize + 1));
        let mut h = p.open();
        p.write("boards/big.step", &"y".repeat(MAX_FILE_BYTES as usize + 5));
        p.write("model.py", "v2");
        h.record(Cause::Files, 10_000).unwrap();
        let moved = h.go(Move::Undo, 20_000).unwrap().unwrap();
        assert_eq!((moved.files, moved.skipped), (vec!["model.py".to_string()], vec!["boards/big.step".to_string()]));
        assert!(p.read("boards/big.step").unwrap().starts_with('y'));
        assert!(!h.record(Cause::Files, 30_000).unwrap(), "the file left alone is not a new change");
        assert!(h.status().redo.is_some());
    }

    #[test]
    fn old_steps_and_their_contents_are_dropped() {
        let p = Project::new();
        let mut h = p.open();
        h.max_steps = 50;
        for i in 0..70 {
            p.write("model.py", &format!("version {i}"));
            h.record(Cause::Files, 10_000 * (i as u64 + 1)).unwrap();
        }
        assert_eq!(h.journal.steps.len(), 50);
        assert_eq!(p.objects(), 51); // each model.py, and the one params.toml
        let mut undone = 0;
        while h.go(Move::Undo, u64::MAX / 2).unwrap().is_some() {
            undone += 1;
        }
        assert_eq!(undone, 49);
        assert_eq!(p.read("model.py").unwrap(), "version 20");
    }

    #[cfg(unix)]
    #[test]
    fn links_are_not_followed() {
        let p = Project::new();
        let outside = Project::new();
        p.write("lib/a.py", "a1");
        let mut h = p.open();
        p.write("lib/a.py", "a2");
        h.record(Cause::Files, 10_000).unwrap();
        fs::remove_dir_all(p.0.join("lib")).unwrap();
        std::os::unix::fs::symlink(&outside.0, p.0.join("lib")).unwrap();
        assert!(h.go(Move::Undo, 20_000).is_err());
        assert_eq!(outside.read("a.py"), None);
    }
}
