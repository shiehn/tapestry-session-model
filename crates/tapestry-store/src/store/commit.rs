//! Commits: validation as a pure step, then the two-barrier protocol.
//!
//! # Validation
//!
//! [`Store::validate`] and the first step of [`Store::commit`] gather facts
//! with read-only probes:
//! - the folder's identity, its volume and any sync markers;
//! - the presence of listed blobs, and trash copies of missing ones;
//! - whether anything already sits at the path of a log being created.
//!
//! They then check the commit against the manifest and the in-memory log
//! state. A refused commit writes nothing.
//!
//! # The protocol
//!
//! **Prepare.** No live name changes in this phase.
//! 1. Restore listed blobs from trash.
//! 2. Write each changed named file, and each compacted log, to a fresh
//!    temporary beside it, and `fsync` it.
//! 3. `fsync` each log whose committed prefix grows.
//! 4. Hard-link the outgoing and the incoming version of every replaced or
//!    removed file into the journal.
//! 5. Link the current manifest to a temporary for `manifest.prev.json`.
//! 6. Write the new manifest to a temporary, link it into `journal/m`, and
//!    `fsync` every folder involved.
//!
//! **Barrier 1.**
//!
//! **Publish.** Rename everything into place, the manifest last, then
//! `fsync` the folders. The order is chosen so that a full disk can only
//! strike before anything needs undoing with a new name:
//! 1. Renames to names that do not exist yet. These may need a new folder
//!    entry, and so new space. Each is undone by removing the name, which
//!    needs none.
//! 2. Renames over existing names: replaced files and compacted logs.
//!    These reuse the existing entry. Each is undone by renaming its
//!    journal entry back over the path, which is also a rename over an
//!    existing name.
//! 3. Unlinks of removed files and logs. These free space.
//! 4. `manifest.prev.json`, if it exists, then `manifest.json`. Both are
//!    renames over existing names. If `manifest.prev.json` does not exist
//!    yet, its rename goes in group 1 instead.
//!
//! **Barrier 2.**
//!
//! **Prune.** Remove journal entries that neither manifest names.
//!
//! # Leftovers of earlier crashes
//!
//! - A temporary name in use is skipped and left alone.
//! - A journal entry already present is kept only if it is the right one;
//!   otherwise it is replaced. See `JournalCheck`.
//!
//! # Failures
//!
//! - A failure before barrier 1 leaves no live name changed.
//! - A failure while publishing, before the manifest rename, rolls the
//!   applied steps back. The store stays usable. Only a rollback that
//!   cannot finish poisons the store.
//! - A failure after the manifest rename poisons the store; the project
//!   opens as the old or the new version.

use std::collections::{BTreeMap, BTreeSet};
use std::io;

use super::{JournalCheck, LogState, Store};
use crate::canonical::{self, CanonError, Value};
use crate::error::{CommitError, Failure, FailureOutcome, Refusal, Stage};
use crate::hash::{Hasher, Sha256};
use crate::io::{Io, IoFile, RawPath, is_not_found};
use crate::layout::{self, raw};
use crate::logfmt::{self, ScanEnd};
use crate::manifest::{FileEntry, LogPrefix, Manifest};
use crate::names::{BlobId, FilePath, LogName, META_DIR, Seq, TrashId, check_tree};
use crate::trash;

/// How long a rename keeps retrying after sharing violations, in
/// milliseconds.
const RENAME_RETRY_MS: u64 = 2_000;

/// A set of changes to make durable together, or not at all.
///
/// Build one with [`Store::begin`] or [`Commit::new`], then pass it to
/// [`Store::commit`]. Nothing is written until then. Writing the same path
/// twice keeps the last bytes.
#[derive(Default, Debug, Clone)]
pub struct Commit {
    files: BTreeMap<FilePath, Vec<u8>>,
    removals: BTreeSet<FilePath>,
    create_logs: BTreeSet<LogName>,
    remove_logs: BTreeSet<LogName>,
    log_ends: BTreeMap<LogName, Seq>,
    compactions: BTreeMap<LogName, Seq>,
    add_blobs: BTreeSet<BlobId>,
    unlist_blobs: BTreeSet<BlobId>,
}

impl Commit {
    /// An empty commit.
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether nothing has been asked of this commit. An empty commit
    /// writes nothing.
    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
            && self.removals.is_empty()
            && self.create_logs.is_empty()
            && self.remove_logs.is_empty()
            && self.log_ends.is_empty()
            && self.compactions.is_empty()
            && self.add_blobs.is_empty()
            && self.unlist_blobs.is_empty()
    }

    /// Writes a named file whole.
    ///
    /// A file whose size and SHA-256 equal the manifest's entry is not a
    /// change, and nothing is written for it.
    pub fn write_file(&mut self, path: FilePath, bytes: Vec<u8>) -> &mut Self {
        self.files.insert(path, bytes);
        self
    }

    /// Writes a named file as canonical JSON.
    pub fn write_canonical(
        &mut self,
        path: FilePath,
        value: &Value,
    ) -> Result<&mut Self, CanonError> {
        Ok(self.write_file(path, canonical::to_vec(value)))
    }

    /// Writes a named file as canonical JSON from a `serde` value. NaN and
    /// infinite floats are refused.
    #[cfg(feature = "serde")]
    pub fn write_json<T: serde::Serialize + ?Sized>(
        &mut self,
        path: FilePath,
        value: &T,
    ) -> Result<&mut Self, CanonError> {
        let bytes = canonical::to_vec_serde(value)?;
        Ok(self.write_file(path, bytes))
    }

    /// Removes a named file. The manifest must list it.
    pub fn remove_file(&mut self, path: FilePath) -> &mut Self {
        self.removals.insert(path);
        self
    }

    /// Adds a log with nothing committed. Records can be appended once the
    /// commit is made. The path must be free on disk.
    pub fn create_log(&mut self, log: LogName) -> &mut Self {
        self.create_logs.insert(log);
        self
    }

    /// Removes a log and its file, including any uncommitted tail.
    ///
    /// This also cancels any compaction already asked for that log.
    pub fn remove_log(&mut self, log: LogName) -> &mut Self {
        self.compactions.remove(&log);
        self.remove_logs.insert(log);
        self
    }

    /// Makes the log's committed prefix end exactly at record `through`.
    ///
    /// Later records stay in the file as the uncommitted tail. `through`
    /// must be between the last committed and the last appended record.
    pub fn commit_log(&mut self, log: LogName, through: Seq) -> &mut Self {
        self.log_ends.insert(log, through);
        self
    }

    /// Drops the log's records up to and including `drop_through`.
    ///
    /// Rules:
    /// - The drop never passes the committed prefix, and always keeps the
    ///   newest committed record, so numbering never restarts.
    /// - It takes effect in this commit. Records appended since are kept.
    pub fn compact_log(&mut self, log: LogName, drop_through: Seq) -> &mut Self {
        self.compactions.insert(log, drop_through);
        self
    }

    /// Asks for a compaction of every log that holds at least
    /// `2 * horizon` committed records, down to the newest `horizon`.
    ///
    /// Logs this commit removes are skipped, and a `horizon` of 0 does
    /// nothing. See [`DEFAULT_HORIZON`](crate::DEFAULT_HORIZON).
    pub fn apply_horizon<I: Io>(&mut self, store: &Store<I>, horizon: u64) -> &mut Self {
        if horizon == 0 {
            return self;
        }
        for (log, p) in store.manifest.logs() {
            if self.remove_logs.contains(log) {
                continue;
            }
            if let Some(last) = p.last
                && p.count() >= horizon.saturating_mul(2)
            {
                self.compactions.insert(log.clone(), Seq(last.0 - horizon));
            }
        }
        self
    }

    /// Lists a blob in the manifest.
    ///
    /// The blob must be present at its path, or restorable from trash. A
    /// blob that is already listed is not a change.
    pub fn add_blob(&mut self, id: BlobId) -> &mut Self {
        self.add_blobs.insert(id);
        self
    }

    /// Lists every blob written since open that no commit has listed yet.
    pub fn add_pending_blobs<I: Io>(&mut self, store: &Store<I>) -> &mut Self {
        for id in store.pending_blobs() {
            self.add_blobs.insert(id.clone());
        }
        self
    }

    /// Removes a blob from the manifest.
    ///
    /// The file stays where it is until GC moves it to trash. Unlisting a
    /// blob that is not listed is not a change.
    pub fn unlist_blob(&mut self, id: BlobId) -> &mut Self {
        self.unlist_blobs.insert(id);
        self
    }
}

/// What a commit will do, as found by validation.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Plan {
    /// Whether the commit changes nothing. An empty commit writes nothing.
    pub is_empty: bool,
    /// Named files whose contents change or that are new.
    pub files_written: usize,
    /// Named files removed.
    pub files_removed: usize,
    /// Logs created.
    pub logs_created: usize,
    /// Logs removed.
    pub logs_removed: usize,
    /// Logs whose committed prefix grows.
    pub logs_extended: usize,
    /// Logs compacted.
    pub logs_compacted: usize,
    /// Blobs newly listed, including those restored from trash.
    pub blobs_listed: usize,
    /// Blobs unlisted.
    pub blobs_unlisted: usize,
    /// Blobs restored from trash.
    pub blobs_restored: usize,
}

impl Plan {
    fn changes(&self) -> usize {
        self.files_written
            + self.files_removed
            + self.logs_created
            + self.logs_removed
            + self.logs_extended
            + self.logs_compacted
            + self.blobs_listed
            + self.blobs_unlisted
    }
}

/// What a commit did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommitOutcome {
    /// The commit changed nothing, and nothing was written.
    Unchanged,
    /// The commit is durable.
    Committed {
        /// The new manifest's generation.
        generation: u64,
        /// What the commit did.
        plan: Plan,
    },
}

/// One step of the publish phase.
enum PubOp {
    /// Rename a temporary over a live path. `undo` names the journal entry
    /// holding the outgoing version; `None` means the path was new, and
    /// undoing removes it.
    Rename {
        temp: RawPath,
        path: RawPath,
        undo: Option<RawPath>,
    },
    /// Unlink a live path. `undo` names the journal entry holding it.
    Unlink { path: RawPath, undo: RawPath },
}

/// The in-memory change to a log's state once the commit is durable.
struct LogUpdate {
    log: LogName,
    prefix: LogPrefix,
    hasher: Hasher,
    /// Where the new committed prefix ends, in the old file's offsets.
    old_end: u64,
    /// How many bytes compaction dropped from the front.
    shift: u64,
    /// The file was replaced, so the append handle must be reopened.
    reopen: bool,
}

/// The result of validation, borrowing the commit's bytes.
struct Prepared<'c> {
    plan: Plan,
    next: Manifest,
    writes: Vec<(&'c FilePath, &'c [u8], FileEntry)>,
    removals: Vec<(&'c FilePath, FileEntry)>,
    ends: BTreeMap<&'c LogName, Seq>,
    compactions: BTreeMap<&'c LogName, Seq>,
    created: Vec<&'c LogName>,
    removed_logs: Vec<&'c LogName>,
    restores: Vec<(&'c BlobId, TrashId)>,
    sync_blobs: Vec<&'c BlobId>,
}

/// What the prepare phase left for publishing.
struct Staged {
    next: Manifest,
    ops: Vec<PubOp>,
    /// Temporaries this commit created, and only those.
    temps: Vec<RawPath>,
    dirs: BTreeSet<RawPath>,
    updates: Vec<LogUpdate>,
    prev_temp: RawPath,
    manifest_temp: RawPath,
}

impl Staged {
    fn new(next: Manifest) -> Self {
        Self {
            next,
            ops: Vec::new(),
            temps: Vec::new(),
            dirs: BTreeSet::new(),
            updates: Vec::new(),
            prev_temp: RawPath::root(),
            manifest_temp: RawPath::root(),
        }
    }
}

fn failed(stage: Stage, outcome: FailureOutcome, cause: io::Error) -> CommitError {
    CommitError::Failed(Failure {
        stage,
        outcome,
        cause,
    })
}

fn invalid_data(msg: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg)
}

fn us(x: u64) -> usize {
    usize::try_from(x).unwrap_or(usize::MAX)
}

fn parent(p: &RawPath) -> RawPath {
    p.parent().unwrap_or_default()
}

/// Waits between rename retries. `wasm32-unknown-unknown` cannot sleep, so
/// it retries at once.
fn pause(ms: u64) {
    #[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
    std::thread::sleep(std::time::Duration::from_millis(ms));
    #[cfg(all(target_family = "wasm", target_os = "unknown"))]
    let _ = ms;
}

fn apply_update<F>(st: &mut LogState<F>, u: LogUpdate) {
    let drop_bytes = us(u.old_end.saturating_sub(st.committed.bytes)).min(st.tail.len());
    st.tail.drain(..drop_bytes);
    st.tail_lines.retain(|s| s.end > u.old_end);
    for s in &mut st.tail_lines {
        s.start -= u.shift;
        s.payload_start -= u.shift;
        s.end -= u.shift;
    }
    st.end -= u.shift;
    st.committed = u.prefix;
    st.committed_hasher = u.hasher;
    st.dir_dirty = false;
    if u.reopen {
        st.handle = None;
        st.exists = true;
    }
}

impl<I: Io> Store<I> {
    /// An empty commit. Commits are only built here; nothing is written
    /// until [`Store::commit`].
    pub fn begin(&self) -> Commit {
        Commit::new()
    }

    /// Checks a commit without writing anything.
    ///
    /// It runs read-only probes (folder identity, volume, sync markers,
    /// blob presence and trash), then checks the commit against the
    /// manifest. It returns what the commit would do, or why it would be
    /// refused.
    pub fn validate(&self, commit: &Commit) -> Result<Plan, Refusal> {
        self.prepare(commit).map(|p| p.plan)
    }

    /// Makes a commit durable, or reports why it is not.
    ///
    /// The commit is validated first. A refusal writes nothing. A commit
    /// that changes nothing returns [`CommitOutcome::Unchanged`] and
    /// writes nothing.
    ///
    /// Otherwise the commit issues exactly two barriers. When it returns
    /// `Committed`, the new version survives any later crash.
    ///
    /// Appends wait while a commit runs, because the commit takes
    /// `&mut self`. Never call this on an audio thread.
    ///
    /// # Errors
    ///
    /// - [`CommitError::Refused`]: nothing was written.
    /// - [`CommitError::Failed`]: writing started. [`Failure::outcome`]
    ///   says what is guaranteed:
    ///   - before barrier 1, and if the publish phase was rolled back, the
    ///     project is the old version and the store stays usable. A full
    ///     disk ends here;
    ///   - if a rollback could not finish, the project still opens as the
    ///     old version, but the store is poisoned;
    ///   - after the manifest rename, it is the old or the new version,
    ///     and the store is poisoned.
    pub fn commit(&mut self, commit: Commit) -> Result<CommitOutcome, CommitError> {
        let prep = self.prepare(&commit)?;
        if prep.plan.is_empty {
            return Ok(CommitOutcome::Unchanged);
        }
        let generation = self.next_generation();
        let mut staged = Staged::new(prep.next.clone());
        if let Err(cause) = self.stage(&prep, generation, &mut staged) {
            self.discard(&staged);
            return Err(failed(Stage::Prepare, FailureOutcome::OldIntact, cause));
        }
        if let Err(cause) = self.barrier() {
            self.discard(&staged);
            return Err(failed(Stage::Barrier1, FailureOutcome::OldIntact, cause));
        }
        self.publish(&staged)?;
        let plan = prep.plan.clone();
        self.finish(&prep, staged);
        Ok(CommitOutcome::Committed { generation, plan })
    }

    /// Renames `from` to `to`, retrying with backoff for up to two seconds
    /// while the platform reports a sharing violation (`ResourceBusy`).
    /// The first retry is immediate.
    pub(crate) fn rename_retry(&self, from: &RawPath, to: &RawPath) -> io::Result<()> {
        let mut delay = 0u64;
        let mut waited = 0u64;
        loop {
            match self.io.rename(from, to) {
                Err(e) if e.kind() == io::ErrorKind::ResourceBusy && waited < RENAME_RETRY_MS => {
                    pause(delay);
                    waited += delay;
                    delay = (delay * 2).clamp(10, 250);
                }
                r => return r,
            }
        }
    }

    // ───────────────────────── Validation ─────────────────────────

    fn prepare<'c>(&self, c: &'c Commit) -> Result<Prepared<'c>, Refusal> {
        self.check_writable()?;
        let m = &self.manifest;
        let conflict = |path: &str, reason: &'static str| Refusal::Conflict {
            path: path.to_owned(),
            reason,
        };

        for p in &c.removals {
            if c.files.contains_key(p) {
                return Err(conflict(p.as_str(), "written and removed in one commit"));
            }
            if m.file(p).is_none() {
                return Err(Refusal::UnknownFile(p.clone()));
            }
        }
        for l in &c.create_logs {
            if c.remove_logs.contains(l) {
                return Err(conflict(l.as_str(), "created and removed in one commit"));
            }
            if m.log(l).is_some() {
                return Err(Refusal::LogExists(l.clone()));
            }
        }
        for l in c
            .remove_logs
            .iter()
            .chain(c.log_ends.keys())
            .chain(c.compactions.keys())
        {
            if !self.logs.contains_key(l) {
                return Err(Refusal::UnknownLog(l.clone()));
            }
        }
        for l in c.log_ends.keys().chain(c.compactions.keys()) {
            if c.remove_logs.contains(l) {
                return Err(conflict(l.as_str(), "removed and extended in one commit"));
            }
        }
        for b in &c.add_blobs {
            if c.unlist_blobs.contains(b) {
                return Err(conflict(&b.path(), "listed and unlisted in one commit"));
            }
        }

        let mut next = m.successor(m.generation);
        for l in &c.remove_logs {
            next.logs.remove(l);
        }
        for l in &c.create_logs {
            next.logs.insert(l.clone(), LogPrefix::empty());
        }

        // Named files.
        let log_paths: BTreeSet<&FilePath> = m
            .logs
            .keys()
            .map(LogName::as_path)
            .chain(c.create_logs.iter().map(LogName::as_path))
            .collect();
        let mut writes = Vec::new();
        for (p, bytes) in &c.files {
            if log_paths.contains(p) {
                return Err(conflict(p.as_str(), "a log has this path"));
            }
            let e = FileEntry {
                size: bytes.len() as u64,
                sha256: Sha256::of(bytes),
            };
            if m.file(p) == Some(&e) {
                continue;
            }
            next.files.insert(p.clone(), e);
            writes.push((p, bytes.as_slice(), e));
        }
        let mut removals = Vec::new();
        for p in &c.removals {
            if let Some(e) = next.files.remove(p) {
                removals.push((p, e));
            }
        }
        for l in &c.create_logs {
            if next.files.contains_key(l.as_path()) {
                return Err(conflict(l.as_str(), "a named file has this path"));
            }
            match self.io.metadata(&RawPath::from(l)) {
                Ok(None) => {}
                Ok(Some(_)) => {
                    return Err(conflict(
                        l.as_str(),
                        "something already exists at this path",
                    ));
                }
                Err(_) => return Err(conflict(l.as_str(), "the path could not be checked")),
            }
        }

        // Log ends.
        let mut ends: BTreeMap<&LogName, Seq> = BTreeMap::new();
        for (l, &through) in &c.log_ends {
            let st = self
                .logs
                .get(l)
                .ok_or_else(|| Refusal::UnknownLog(l.clone()))?;
            let base = st.committed.last.map_or(0, |s| s.0);
            if through.0 == base {
                continue;
            }
            let appended = st.last_appended();
            if through.0 < base || appended.is_none_or(|a| through > a) {
                return Err(Refusal::LogSeq {
                    log: l.clone(),
                    requested: through,
                    committed: st.committed.last,
                    appended,
                });
            }
            ends.insert(l, through);
        }

        // Compactions.
        let mut compactions: BTreeMap<&LogName, Seq> = BTreeMap::new();
        for (l, &cut) in &c.compactions {
            let st = self
                .logs
                .get(l)
                .ok_or_else(|| Refusal::UnknownLog(l.clone()))?;
            let refuse = |reason: &'static str| Refusal::Compaction {
                log: l.clone(),
                drop_through: cut,
                reason,
            };
            let new_last = ends.get(l).copied().or(st.committed.last);
            let first = st.committed.first.or_else(|| {
                if ends.contains_key(l) {
                    st.tail_lines.first().map(|s| s.seq)
                } else {
                    None
                }
            });
            let (Some(first), Some(new_last)) = (first, new_last) else {
                return Err(refuse("nothing is committed"));
            };
            if cut < first {
                return Err(refuse("before the first committed record"));
            }
            if cut >= new_last {
                return Err(refuse("would drop the newest committed record"));
            }
            compactions.insert(l, cut);
        }

        // Blobs.
        let mut restores = Vec::new();
        let mut sync_blobs = Vec::new();
        let mut listed = 0usize;
        for b in &c.add_blobs {
            if next.blobs.contains_key(b) {
                continue;
            }
            let at_path = self
                .io
                .metadata(&RawPath::from(b.path()))
                .ok()
                .flatten()
                .filter(|meta| !meta.is_dir);
            if let Some(meta) = at_path {
                next.blobs.insert(b.clone(), meta.len);
                if !self.pending_blobs.contains(b) {
                    sync_blobs.push(b);
                }
            } else if let Ok(Some((tid, origin))) = self.find_trashed_blob(b) {
                next.blobs.insert(b.clone(), origin.size);
                restores.push((b, tid));
            } else {
                return Err(Refusal::BlobMissing(b.clone()));
            }
            listed += 1;
        }
        let mut unlisted = 0usize;
        for b in &c.unlist_blobs {
            if next.blobs.remove(b).is_some() {
                unlisted += 1;
            }
        }

        // The new tree must be portable.
        let stores: BTreeSet<&str> = next.blobs.keys().map(|b| b.store.as_str()).collect();
        let paths = next
            .files
            .keys()
            .map(FilePath::as_str)
            .chain(next.logs.keys().map(LogName::as_str));
        check_tree(paths, stores.iter().copied())?;

        let mut plan = Plan {
            is_empty: false,
            files_written: writes.len(),
            files_removed: removals.len(),
            logs_created: c.create_logs.len(),
            logs_removed: c.remove_logs.len(),
            logs_extended: ends.len(),
            logs_compacted: compactions.len(),
            blobs_listed: listed,
            blobs_unlisted: unlisted,
            blobs_restored: restores.len(),
        };
        plan.is_empty = plan.changes() == 0;

        Ok(Prepared {
            plan,
            next,
            writes,
            removals,
            ends,
            compactions,
            created: c.create_logs.iter().collect(),
            removed_logs: c.remove_logs.iter().collect(),
            restores,
            sync_blobs,
        })
    }

    // ───────────────────────── Prepare ─────────────────────────

    fn stage(&mut self, prep: &Prepared<'_>, g: u64, s: &mut Staged) -> io::Result<()> {
        // Blobs restored from trash. A blob left at its path by a later
        // failure is harmless: no manifest needs it gone.
        for (id, tid) in &prep.restores {
            let path = RawPath::from(id.path());
            s.dirs.extend(self.ensure_parent_dirs(&path)?);
            self.rename_retry(&trash::item_path(tid), &path)?;
            s.dirs.insert(parent(&path));
            s.dirs.insert(trash::entry_dir(tid));
            self.mark_verified(id);
        }

        // Listed blobs this store did not write: hand them to the drive so
        // barrier 1 makes them durable.
        for id in &prep.sync_blobs {
            let path = RawPath::from(id.path());
            self.sync_existing_blob(&path)?;
            s.dirs.insert(parent(&path));
        }

        // Named files: the incoming and the outgoing version are both
        // journaled before barrier 1.
        for (p, bytes, e) in &prep.writes {
            let target = RawPath::from(*p);
            s.dirs.extend(self.ensure_parent_dirs(&target)?);
            s.dirs.insert(parent(&target));
            let temp = self.write_temp(&target, g, bytes, &mut s.temps)?;
            self.link_journal(
                &temp,
                &layout::journal_file(&e.sha256),
                JournalCheck::File(e),
            )?;
            let undo = match self.manifest.file(p) {
                Some(old) => {
                    let j = layout::journal_file(&old.sha256);
                    self.link_journal(&target, &j, JournalCheck::File(old))?;
                    Some(j)
                }
                None => None,
            };
            s.ops.push(PubOp::Rename {
                temp,
                path: target,
                undo,
            });
        }

        // Removed named files.
        for (p, old) in &prep.removals {
            let path = RawPath::from(*p);
            let j = layout::journal_file(&old.sha256);
            self.link_journal(&path, &j, JournalCheck::File(old))?;
            s.dirs.insert(parent(&path));
            s.ops.push(PubOp::Unlink { path, undo: j });
        }

        // Logs extended or compacted.
        let touched: BTreeSet<&LogName> = prep
            .ends
            .keys()
            .chain(prep.compactions.keys())
            .copied()
            .collect();
        for l in touched {
            self.stage_log(prep, l, g, s)?;
        }

        // Removed logs. A log file that exists is journaled, even with an
        // empty committed prefix, so a rollback can put it back.
        for l in &prep.removed_logs {
            let path = RawPath::from(*l);
            let Some(committed) = self.logs.get(*l).map(|st| st.committed) else {
                continue;
            };
            if self.io.metadata(&path)?.is_some_and(|m| !m.is_dir) {
                let j = layout::journal_log(l, &committed.sha256);
                self.link_journal(&path, &j, JournalCheck::Log)?;
                s.dirs.insert(parent(&path));
                s.ops.push(PubOp::Unlink { path, undo: j });
            }
        }

        // Manifests.
        let current = raw(layout::MANIFEST);
        self.link_journal(
            &current,
            &layout::journal_manifest(self.manifest.generation),
            JournalCheck::Name,
        )?;
        s.prev_temp = self.link_temp(&current, &raw(layout::PREV_MANIFEST), g, &mut s.temps)?;

        s.next.generation = g;
        let bytes = s.next.to_bytes();
        s.manifest_temp = self.write_temp(&current, g, &bytes, &mut s.temps)?;
        self.link_journal(
            &s.manifest_temp,
            &layout::journal_manifest(g),
            JournalCheck::Name,
        )?;

        for d in [
            META_DIR,
            layout::JOURNAL_FILES,
            layout::JOURNAL_LOGS,
            layout::JOURNAL_MANIFESTS,
        ] {
            s.dirs.insert(raw(d));
        }
        for d in &s.dirs {
            self.fsync_dir(d)?;
        }
        Ok(())
    }

    fn stage_log(
        &mut self,
        prep: &Prepared<'_>,
        l: &LogName,
        g: u64,
        s: &mut Staged,
    ) -> io::Result<()> {
        let path = RawPath::from(l);
        let st = self
            .logs
            .get(l)
            .ok_or_else(|| invalid_data("log state missing"))?;
        let committed = st.committed;
        let end = st.end;
        if st.dir_dirty {
            s.dirs.insert(RawPath::root());
            for a in layout::ancestors_of(l.as_str()) {
                s.dirs.insert(raw(a));
            }
        }
        let through = prep
            .ends
            .get(l)
            .copied()
            .or(committed.last)
            .ok_or_else(|| invalid_data("nothing to commit"))?;

        if let Some(&cut) = prep.compactions.get(l) {
            let bytes = self.io.open_read(&path)?.read_range(0, end)?;
            let prefix_ok = bytes
                .get(..us(committed.bytes))
                .is_some_and(|b| Sha256::of(b) == committed.sha256);
            if !prefix_ok {
                return Err(invalid_data("the committed prefix changed on disk"));
            }
            let scan = logfmt::scan(&bytes, None);
            if scan.end != ScanEnd::Clean {
                return Err(invalid_data("the log has a bad line before its end"));
            }
            let keep_start = scan
                .find(cut.plus_one())
                .ok_or_else(|| invalid_data("compaction point not found"))?
                .start;
            let keep_end = scan
                .find(through)
                .ok_or_else(|| invalid_data("committed record not found"))?
                .end;
            let kept = bytes
                .get(us(keep_start)..)
                .ok_or_else(|| invalid_data("compaction point out of range"))?;
            let committed_part = bytes
                .get(us(keep_start)..us(keep_end))
                .ok_or_else(|| invalid_data("committed record out of range"))?;
            let mut hasher = Hasher::new();
            hasher.update(committed_part);
            let prefix = LogPrefix {
                first: Some(cut.plus_one()),
                last: Some(through),
                bytes: keep_end - keep_start,
                sha256: hasher.clone().finish(),
            };
            let temp = self.write_temp(&path, g, kept, &mut s.temps)?;
            self.link_journal(
                &temp,
                &layout::journal_log(l, &prefix.sha256),
                JournalCheck::Log,
            )?;
            let j = layout::journal_log(l, &committed.sha256);
            self.link_journal(&path, &j, JournalCheck::Log)?;
            s.dirs.insert(parent(&path));
            s.ops.push(PubOp::Rename {
                temp,
                path,
                undo: Some(j),
            });
            s.next.logs.insert(l.clone(), prefix);
            s.updates.push(LogUpdate {
                log: l.clone(),
                prefix,
                hasher,
                old_end: keep_end,
                shift: keep_start,
                reopen: true,
            });
            return Ok(());
        }

        // Extend in place: hand the appended bytes to the drive.
        let taken = self.logs.get_mut(l).and_then(|st| st.handle.take());
        let was_taken = taken.is_some();
        let mut handle = match taken {
            Some(h) => h,
            None => self.io.open_write(&path)?,
        };
        let synced = self.fsync_file(&mut handle);
        if was_taken && let Some(st) = self.logs.get_mut(l) {
            st.handle = Some(handle);
        }
        synced?;

        let st = self
            .logs
            .get(l)
            .ok_or_else(|| invalid_data("log state missing"))?;
        let span = st
            .tail_lines
            .iter()
            .find(|sp| sp.seq == through)
            .ok_or_else(|| invalid_data("committed record not found"))?;
        let k = us(span.end.saturating_sub(st.committed.bytes));
        let mut hasher = st.committed_hasher.clone();
        hasher.update(
            st.tail
                .get(..k)
                .ok_or_else(|| invalid_data("committed record out of range"))?,
        );
        let prefix = LogPrefix {
            first: st.committed.first.or(st.tail_lines.first().map(|x| x.seq)),
            last: Some(through),
            bytes: span.end,
            sha256: hasher.clone().finish(),
        };
        s.next.logs.insert(l.clone(), prefix);
        s.updates.push(LogUpdate {
            log: l.clone(),
            prefix,
            hasher,
            old_end: span.end,
            shift: 0,
            reopen: false,
        });
        Ok(())
    }

    /// Removes the temporaries this commit made. Best effort; stray
    /// temporaries are also removed at the next open.
    ///
    /// `Staged::temps` holds only names this commit created, so nothing
    /// else is ever removed here. Any `journal/m/<g>` link already made
    /// stays, as the record of the reserved generation.
    fn discard(&self, s: &Staged) {
        for t in &s.temps {
            let _ = self.io.remove_file(t);
        }
    }

    // ───────────────────────── Publish ─────────────────────────

    /// Renames everything into place, the manifest last, then `fsync`s the
    /// folders and issues barrier 2.
    ///
    /// Steps that may need new space (renames to names that do not exist
    /// yet) come first. Their undo is a removal. Steps after them reuse
    /// existing names or free space, so a full disk cannot strike once
    /// anything needs a new name to be undone. See the module docs.
    ///
    /// The order inside the publish phase does not affect crash safety.
    /// Between the barriers, every subset of these renames is already
    /// covered.
    fn publish(&mut self, s: &Staged) -> Result<(), CommitError> {
        let prev = raw(layout::PREV_MANIFEST);
        // Only a certain absence counts as new. If the probe fails,
        // `manifest.prev.json` is treated as existing, so a rollback never
        // removes it.
        let prev_is_new = matches!(self.io.metadata(&prev), Ok(None));
        let prev_op = PubOp::Rename {
            temp: s.prev_temp.clone(),
            path: prev.clone(),
            undo: None,
        };

        let mut order: Vec<&PubOp> = Vec::with_capacity(s.ops.len() + 1);
        if prev_is_new {
            order.push(&prev_op);
        }
        order.extend(
            s.ops
                .iter()
                .filter(|op| matches!(op, PubOp::Rename { undo: None, .. })),
        );
        order.extend(
            s.ops
                .iter()
                .filter(|op| matches!(op, PubOp::Rename { undo: Some(_), .. })),
        );
        order.extend(s.ops.iter().filter(|op| matches!(op, PubOp::Unlink { .. })));

        for (i, op) in order.iter().enumerate() {
            let r = match op {
                PubOp::Rename { temp, path, .. } => self.rename_retry(temp, path),
                PubOp::Unlink { path, .. } => match self.io.remove_file(path) {
                    Err(e) if is_not_found(&e) => Ok(()),
                    r => r,
                },
            };
            if let Err(cause) = r {
                return Err(self.roll_back(&order[..i], s, cause));
            }
        }
        // A `manifest.prev.json` that existed is not put back by a
        // rollback: it then links to the manifest still in force.
        if !prev_is_new && let Err(cause) = self.rename_retry(&s.prev_temp, &prev) {
            return Err(self.roll_back(&order, s, cause));
        }
        if let Err(cause) = self.rename_retry(&s.manifest_temp, &raw(layout::MANIFEST)) {
            return Err(self.roll_back(&order, s, cause));
        }
        // The manifest rename is issued: from here the project opens as the
        // old or the new version.
        for d in &s.dirs {
            if let Err(cause) = self.fsync_dir(d) {
                self.poisoned = true;
                return Err(failed(Stage::Publish, FailureOutcome::OldOrNew, cause));
            }
        }
        if let Err(cause) = self.barrier() {
            self.poisoned = true;
            return Err(failed(Stage::Barrier2, FailureOutcome::OldOrNew, cause));
        }
        Ok(())
    }

    /// Undoes `applied` in reverse order.
    ///
    /// - A rename to a new name is undone by removing that name.
    /// - A rename over an existing name is undone by renaming its journal
    ///   entry back over the path. This needs no new folder entry, so it
    ///   works on a full disk.
    /// - An unlink is undone by linking the journal entry back. This needs
    ///   a new name.
    /// - When two undos need the same journal entry, every use but the last
    ///   links it instead.
    ///
    /// The journal entry that a rename consumes is no longer needed. Until
    /// the manifest rename, `manifest.json` is the old manifest, and after
    /// the undo the outgoing version is at its path. Each rename is
    /// atomic. Whether or not the publish rename and the undo rename
    /// survive a crash, the outgoing version is at the path or still in
    /// the journal. So no barrier is needed here.
    ///
    /// When anything was undone, the folders are `fsync`ed. This hands the
    /// undo to the drive, so the next barrier makes the restored path
    /// durable together with the journal entry's removal.
    ///
    /// The store is poisoned only when the rollback cannot finish
    /// (`OldIntactNeedsHeal`). The paths then no longer match the
    /// in-memory state; reopening heals them.
    fn roll_back(&mut self, applied: &[&PubOp], s: &Staged, cause: io::Error) -> CommitError {
        let mut uses: BTreeMap<&RawPath, usize> = BTreeMap::new();
        for op in applied {
            match op {
                PubOp::Rename { undo: Some(j), .. } | PubOp::Unlink { undo: j, .. } => {
                    *uses.entry(j).or_default() += 1;
                }
                PubOp::Rename { undo: None, .. } => {}
            }
        }
        let mut ok = true;
        for op in applied.iter().rev() {
            let r = match op {
                PubOp::Rename {
                    path,
                    undo: Some(j),
                    ..
                } => {
                    let left = uses.get_mut(j).map_or(0, |n| {
                        *n = n.saturating_sub(1);
                        *n
                    });
                    if left == 0 {
                        self.rename_retry(j, path)
                    } else {
                        self.put_back(j, path)
                    }
                }
                PubOp::Unlink { path, undo: j } => {
                    if let Some(n) = uses.get_mut(j) {
                        *n = n.saturating_sub(1);
                    }
                    self.put_back(j, path)
                }
                PubOp::Rename {
                    path, undo: None, ..
                } => match self.io.remove_file(path) {
                    Err(e) if is_not_found(&e) => Ok(()),
                    r => r,
                },
            };
            ok &= r.is_ok();
        }
        if !applied.is_empty() {
            for d in &s.dirs {
                ok &= self.fsync_dir(d).is_ok();
            }
        }
        self.discard(s);
        let outcome = if ok {
            FailureOutcome::OldIntactHealed
        } else {
            self.poisoned = true;
            FailureOutcome::OldIntactNeedsHeal
        };
        failed(Stage::Publish, outcome, cause)
    }

    /// Puts the journal entry `from_journal` back at `path`, by link to a
    /// fresh temporary and rename. The journal entry stays.
    fn put_back(&mut self, from_journal: &RawPath, path: &RawPath) -> io::Result<()> {
        let g = self.high_water;
        let mut temps = Vec::new();
        let t = self.link_temp(from_journal, path, g, &mut temps)?;
        self.rename_retry(&t, path).inspect_err(|_| {
            let _ = self.io.remove_file(&t);
        })
    }

    // ───────────────────────── After barrier 2 ─────────────────────────

    fn finish(&mut self, prep: &Prepared<'_>, staged: Staged) {
        let Staged { next, updates, .. } = staged;
        let old = std::mem::replace(&mut self.manifest, next);
        for u in updates {
            if let Some(st) = self.logs.get_mut(&u.log) {
                apply_update(st, u);
            }
        }
        for l in &prep.removed_logs {
            self.logs.remove(*l);
        }
        for l in &prep.created {
            self.logs
                .insert((*l).clone(), LogState::fresh(RawPath::from(*l)));
        }
        let manifest = &self.manifest;
        self.pending_blobs
            .retain(|b| manifest.blob_size(b).is_none());
        self.previous = Some(old);
        self.prune();
    }

    /// Removes journal entries that neither the current nor the previous
    /// manifest names. Best effort, and no barrier: the next commit's
    /// folder `fsync`s pick the removals up.
    ///
    /// `journal/m` entries above the current generation are kept. Those
    /// below it are covered by the durable current manifest.
    fn prune(&self) {
        let Some(prev) = self.previous.as_ref() else {
            return;
        };
        let cur = &self.manifest;
        let files: BTreeSet<Sha256> = cur
            .files
            .values()
            .chain(prev.files.values())
            .map(|e| e.sha256)
            .collect();
        let logs: BTreeSet<Vec<u8>> = cur
            .logs
            .iter()
            .chain(prev.logs.iter())
            .map(|(l, p)| layout::journal_log(l, &p.sha256).file_name().to_vec())
            .collect();
        let gens = [cur.generation, prev.generation];
        self.prune_dir(layout::JOURNAL_FILES, |n| {
            std::str::from_utf8(n)
                .ok()
                .and_then(Sha256::from_hex)
                .is_none_or(|h| files.contains(&h))
        });
        self.prune_dir(layout::JOURNAL_LOGS, |n| {
            logs.contains(n)
                || std::str::from_utf8(n)
                    .ok()
                    .and_then(layout::parse_journal_log)
                    .is_none()
        });
        self.prune_dir(layout::JOURNAL_MANIFESTS, |n| {
            std::str::from_utf8(n)
                .ok()
                .and_then(layout::parse_journal_manifest)
                .is_none_or(|g| gens.contains(&g) || g > cur.generation)
        });
    }

    fn prune_dir(&self, dir: &str, keep: impl Fn(&[u8]) -> bool) {
        let d = raw(dir);
        let Ok(entries) = self.io.list(&d) else {
            return;
        };
        for e in entries {
            if e.meta.is_dir || keep(e.name.as_bytes()) {
                continue;
            }
            let _ = self.io.remove_file(&d.join_bytes(e.name.as_bytes()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::ReadError;
    use crate::options::{AppInfo, OpenOptions};
    use crate::sim::{Fault, Op, SimIo};

    fn rw() -> OpenOptions {
        OpenOptions::read_write(AppInfo::new("test", "1.0"))
    }

    fn fp(s: &str) -> FilePath {
        FilePath::new(s).unwrap()
    }

    fn barriers(ops: &[Op]) -> usize {
        ops.iter().filter(|o| matches!(o, Op::Barrier)).count()
    }

    #[test]
    fn commit_read_reopen() {
        let io = SimIo::default();
        let mut s = Store::create(io.clone(), rw()).unwrap();
        let mut c = s.begin();
        c.write_file(fp("session.json"), b"{}\n".to_vec())
            .write_file(fp("clips/c1.json"), b"1".to_vec());
        let m = io.mark();
        let out = s.commit(c).unwrap();
        assert!(matches!(
            out,
            CommitOutcome::Committed { generation: 2, .. }
        ));
        assert_eq!(barriers(&io.trace_since(m)), 2);
        assert_eq!(s.read_file(&fp("clips/c1.json")).unwrap(), b"1");
        s.close().unwrap();

        let (s, r) = Store::open(io, rw()).unwrap();
        assert_eq!(r.barriers, 0);
        assert!(r.healed.is_empty());
        assert_eq!(s.generation(), 2);
        assert_eq!(s.read_file(&fp("session.json")).unwrap(), b"{}\n");
        assert_eq!(s.previous.as_ref().map(Manifest::generation), Some(1));
    }

    #[test]
    fn unchanged_writes_nothing() {
        let io = SimIo::default();
        let mut s = Store::create(io.clone(), rw()).unwrap();
        let mut c = Commit::new();
        c.write_file(fp("a.json"), b"x".to_vec());
        s.commit(c.clone()).unwrap();
        let m = io.mark();
        assert_eq!(s.commit(c).unwrap(), CommitOutcome::Unchanged);
        assert_eq!(s.commit(Commit::new()).unwrap(), CommitOutcome::Unchanged);
        assert!(io.trace_since(m).is_empty());
        assert_eq!(s.generation(), 2);
    }

    #[test]
    fn refusals_write_nothing() {
        let io = SimIo::default();
        let mut s = Store::create(io.clone(), rw()).unwrap();
        let m = io.mark();
        let mut c = Commit::new();
        c.remove_file(fp("nope.json"));
        assert!(matches!(
            s.commit(c),
            Err(CommitError::Refused(Refusal::UnknownFile(_)))
        ));
        let mut c = Commit::new();
        c.write_file(fp("Clips/a"), Vec::new())
            .write_file(fp("clips/b"), Vec::new());
        assert!(matches!(
            s.commit(c),
            Err(CommitError::Refused(Refusal::Name(_)))
        ));
        let mut c = Commit::new();
        c.write_file(fp("x"), Vec::new()).remove_file(fp("x"));
        assert!(matches!(
            s.commit(c),
            Err(CommitError::Refused(Refusal::Conflict { .. }))
        ));
        let mut c = Commit::new();
        c.commit_log(LogName::new("l.log").unwrap(), Seq(1));
        assert!(matches!(
            s.commit(c),
            Err(CommitError::Refused(Refusal::UnknownLog(_)))
        ));
        assert!(io.trace_since(m).is_empty());
    }

    #[test]
    fn remove_file_and_journal_prune() {
        let io = SimIo::default();
        let mut s = Store::create(io.clone(), rw()).unwrap();
        for v in [b"1", b"2"] {
            let mut c = Commit::new();
            c.write_file(fp("a.json"), v.to_vec());
            s.commit(c).unwrap();
        }
        let mut c = Commit::new();
        c.remove_file(fp("a.json"));
        s.commit(c).unwrap();
        assert!(!io.raw_exists("a.json"));
        assert!(matches!(
            s.read_file(&fp("a.json")),
            Err(ReadError::Missing)
        ));
        let j1 = layout::journal_file(&Sha256::of(b"1"));
        let j2 = layout::journal_file(&Sha256::of(b"2"));
        assert!(
            !io.raw_exists(j1.to_str().unwrap()),
            "named by neither manifest"
        );
        assert!(
            io.raw_exists(j2.to_str().unwrap()),
            "named by the previous manifest"
        );
    }

    #[test]
    fn a_damaged_journal_entry_is_replaced_not_trusted() {
        let io = SimIo::default();
        let mut s = Store::create(io.clone(), rw()).unwrap();
        // A link that survived a crash without its data.
        let j = layout::journal_file(&Sha256::of(b"2"));
        io.raw_write(j.to_str().unwrap(), b"9");
        let mut c = Commit::new();
        c.write_file(fp("a.json"), b"2".to_vec());
        s.commit(c).unwrap();
        assert_eq!(io.raw_read(j.to_str().unwrap()), Some(b"2".to_vec()));
    }

    #[test]
    fn failed_barrier_poisons() {
        let io = SimIo::default();
        let mut s = Store::create(io.clone(), rw()).unwrap();
        io.inject(Fault::EioAtBarrier(0));
        let mut c = Commit::new();
        c.write_file(fp("a.json"), b"1".to_vec());
        match s.commit(c.clone()) {
            Err(CommitError::Failed(f)) => {
                assert_eq!(f.stage, Stage::Barrier1);
                assert_eq!(f.outcome, FailureOutcome::OldIntact);
            }
            r => panic!("expected a failure, got {r:?}"),
        }
        assert!(s.is_poisoned());
        assert!(matches!(
            s.commit(c),
            Err(CommitError::Refused(Refusal::Poisoned))
        ));
    }

    #[test]
    fn a_rolled_back_replacement_needs_no_new_space() {
        let io = SimIo::default();
        let mut s = Store::create(io.clone(), rw()).unwrap();
        let mut c = Commit::new();
        c.write_file(fp("a.json"), b"1".to_vec());
        s.commit(c).unwrap();

        // Publish a replacement by hand, as a commit would after barrier 1.
        let path = RawPath::from("a.json");
        let j = layout::journal_file(&Sha256::of(b"1"));
        assert!(io.raw_exists(j.to_str().unwrap()));
        let mut temps = Vec::new();
        let t = s.write_temp(&path, 9, b"2", &mut temps).unwrap();
        s.io.rename(&t, &path).unwrap();

        // The disk is full from here on.
        io.inject(Fault::NoSpaceAt(0));
        let op = PubOp::Rename {
            temp: t,
            path: path.clone(),
            undo: Some(j.clone()),
        };
        let staged = Staged::new(s.manifest.clone());
        match s.roll_back(&[&op], &staged, io::Error::other("simulated")) {
            CommitError::Failed(f) => assert_eq!(f.outcome, FailureOutcome::OldIntactHealed),
            CommitError::Refused(r) => panic!("refused: {r:?}"),
        }
        assert!(!s.is_poisoned());
        assert_eq!(io.raw_read("a.json"), Some(b"1".to_vec()));
        assert!(
            !io.raw_exists(j.to_str().unwrap()),
            "the journal entry was renamed back"
        );
        assert_eq!(s.read_file(&fp("a.json")).unwrap(), b"1");

        io.clear_faults();
        s.close().unwrap();
        let (s, _) = Store::open(io, rw()).unwrap();
        assert_eq!(s.read_file(&fp("a.json")).unwrap(), b"1");
    }
}
