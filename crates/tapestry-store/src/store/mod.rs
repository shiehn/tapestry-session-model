//! The store: one open project folder.
//!
//! This module holds the [`Store`] type, its accessors and the helpers that
//! the commit, log, blob, GC, heal and export code share:
//!
//! - poisoning flushes and barriers;
//! - folder checks;
//! - temporaries and journal links that tolerate leftovers of a crash;
//! - trash entries;
//! - the in-memory state of each log.

mod blobs;
mod commit;
mod export;
mod gc;
mod heal;
mod logs;
mod open;
mod verify;

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

pub use self::blobs::{BlobReader, BlobWriter};
pub use self::commit::{Commit, CommitOutcome, Plan};
pub use self::gc::{Ref, References};
pub use self::logs::{LogRecords, Record};

use crate::error::{CloseError, ReadError, Refusal};
use crate::hash::{Hasher, Sha256};
use crate::io::{Identity, Io, IoFile, RawPath, VolumeInfo, is_not_found, read_file_opt};
use crate::layout::{self, raw};
use crate::logfmt::{self, LineSpan, ScanEnd};
use crate::manifest::{FileEntry, LogPrefix, Manifest};
use crate::names::{BlobId, FilePath, LogName, Seq, TrashId};
use crate::options::OpenOptions;
use crate::trash::{self, Origin, TrashKind};
use crate::volume::{check_identity, check_sync, check_volume};

/// How many names a new temporary tries before giving up.
const TEMP_TRIES: u32 = 1_000;

/// What the store may do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// The writer lock is held, and commits, appends and GC are allowed.
    ReadWrite,
    /// Opened read-only: nothing is ever written, and no lock is held.
    ReadOnly,
    /// Neither manifest verified. Everything that exists can be read and
    /// exported, but nothing can be saved.
    Recovery,
}

/// One open project.
///
/// # Opening
///
/// - [`Store::create`] makes a new project.
/// - [`Store::open`] opens an existing one. It verifies the manifest,
///   falls back to the previous manifest, and heals the folder when opened
///   read-write.
/// - With the `real-io` feature, [`Store::create_at`] and
///   [`Store::open_at`] do the same for a real folder.
///
/// # Modes
///
/// A read-write store holds the project's writer lock from open to
/// [`Store::close`], or to drop. A clean close empties the lock record, so
/// the next open can tell whether the last writer died while holding it.
///
/// A store opened read-only never writes. A store in recovery mode can only
/// read and export. See [`Mode`].
///
/// # Poisoning
///
/// After any failed `fsync` or barrier, the store is *poisoned*: every
/// later write is refused with [`Refusal::Poisoned`]. Reopen the project
/// to continue; the page cache can no longer be trusted.
pub struct Store<I: Io> {
    /// The storage behind the project folder.
    pub(crate) io: I,
    /// The options the store was opened with.
    pub(crate) opts: OpenOptions,
    /// What the store may do.
    pub(crate) mode: Mode,
    /// The manifest in force. In recovery mode, the best-effort view.
    pub(crate) manifest: Manifest,
    /// The parsed contents of `manifest.prev.json`, if it parses. After a
    /// commit, the manifest the commit replaced. GC treats everything it
    /// lists as listed.
    pub(crate) previous: Option<Manifest>,
    /// The highest generation ever seen or reserved in this folder.
    pub(crate) high_water: u64,
    /// The project folder's identity at open.
    pub(crate) identity: Identity,
    /// Set once the folder is found moved or replaced. Never cleared.
    pub(crate) moved: AtomicBool,
    /// The writer lock, in read-write mode.
    pub(crate) lock: Option<I::Lock>,
    /// The state of each log in the manifest.
    pub(crate) logs: BTreeMap<LogName, LogState<I::File>>,
    /// Blobs written since open that no commit has listed yet.
    pub(crate) pending_blobs: BTreeSet<BlobId>,
    /// Blobs whose bytes have been hashed and found to match their names.
    pub(crate) verified_blobs: Arc<Mutex<BTreeSet<BlobId>>>,
    /// Set by any failed `fsync` or barrier.
    pub(crate) poisoned: bool,
    /// The state of the temporary-name generator.
    pub(crate) nonce: u64,
    /// The per-process trash counter.
    pub(crate) trash_counter: u32,
    /// How many barriers this store has issued.
    pub(crate) barriers: u64,
}

impl<I: Io> fmt::Debug for Store<I> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Store")
            .field("mode", &self.mode)
            .field("generation", &self.manifest.generation)
            .field("poisoned", &self.poisoned)
            .field("logs", &self.logs.len())
            .finish_non_exhaustive()
    }
}

/// What healing at open must do. Built by `open`, carried out by `heal`.
///
/// `heal` follows these rules:
///
/// - **Empty plan.** When every list is empty and `regenerate` is false,
///   `heal` writes nothing and issues no barrier.
/// - **Only torn cuts and stray temporaries.** `heal` truncates and
///   `fsync`s each torn log, issues one barrier if there were any torn
///   cuts, then removes the temporaries. Every stray then carries a
///   generation at or below the manifest in force, because otherwise
///   `regenerate` is set.
/// - **Anything else.** `heal` runs a two-barrier protocol:
///   1. Write `evidence` to trash.
///   2. Link each journal entry to a fresh temporary beside its path. A
///      name already in use is skipped, never removed.
///   3. Truncate torn logs. A restored log is truncated through its
///      temporary, which shares the inode.
///   4. If `regenerate`, write the manifest under `next_generation()`.
///   5. `fsync` the folders involved.
///   6. Barrier.
///   7. Rename everything into place, the manifest last.
///   8. `fsync` the folders.
///   9. Barrier.
///   10. Remove `stray_temps`.
///
///   `manifest.prev.json` is never relinked during heal.
#[derive(Clone, Debug, Default)]
pub(crate) struct HealPlan {
    /// Named files that verified only at `journal/f/<sha256>`.
    pub(crate) restore_files: Vec<(FilePath, Sha256)>,
    /// Logs that verified only at `journal/l/<key>-<prefix sha256>`.
    pub(crate) restore_logs: Vec<(LogName, Sha256)>,
    /// Logs whose last line is torn, with the offset to cut them to.
    pub(crate) torn: Vec<(LogName, u64)>,
    /// Write the manifest in force under a new generation.
    ///
    /// This happens after falling back to the previous manifest, or when
    /// any name in the folder (a manifest, a `journal/m` entry or a
    /// temporary) carries a generation above the manifest in force. Strays
    /// are removed only after this manifest is durable, so after any
    /// read-write open `manifest.json` records the highest generation
    /// ever named here.
    pub(crate) regenerate: bool,
    /// The bytes of an unverified `manifest.json` to keep in trash before
    /// it is replaced.
    pub(crate) evidence: Option<Vec<u8>>,
    /// Stray temporaries to remove once the barriers are done.
    pub(crate) stray_temps: Vec<RawPath>,
}

/// What an existing journal entry must be to count as already made.
#[derive(Clone, Copy, Debug)]
pub(crate) enum JournalCheck<'a> {
    /// `journal/m`: the name alone is the record of a generation.
    Name,
    /// `journal/f`: the same inode as the source, or the recorded size and
    /// SHA-256.
    File(&'a FileEntry),
    /// `journal/l`: the same inode as the source. A different inode may
    /// lack records appended since, so it is replaced.
    Log,
}

/// The in-memory state of one log.
pub(crate) struct LogState<F> {
    /// The append handle, opened lazily.
    pub(crate) handle: Option<F>,
    /// Whether the log file exists. A log with nothing committed may have
    /// no file yet; the first append creates it.
    pub(crate) exists: bool,
    /// The file was created since the last commit, so the next commit must
    /// `fsync` its folder.
    pub(crate) dir_dirty: bool,
    /// The committed prefix, as the manifest records it.
    pub(crate) committed: LogPrefix,
    /// The SHA-256 state after hashing the committed prefix.
    pub(crate) committed_hasher: Hasher,
    /// The bytes after the committed prefix: complete, valid lines only.
    pub(crate) tail: Vec<u8>,
    /// The lines in `tail`, with offsets measured from the file's start.
    pub(crate) tail_lines: Vec<LineSpan>,
    /// The offset just past the last valid line. Appends go here.
    pub(crate) end: u64,
    /// The sequence number the next append gets.
    pub(crate) next_seq: Seq,
    /// Where committed bytes are read from. This is the log's own path,
    /// except in read-only and recovery mode when the log verified only in
    /// the journal.
    pub(crate) read_path: RawPath,
}

impl<F> LogState<F> {
    /// Builds the state from the log's bytes.
    ///
    /// The first `committed.bytes` bytes are the committed prefix, which the
    /// caller has verified. The rest is scanned, expecting
    /// `expected_first` as the first sequence number if given.
    ///
    /// Returns the state and how the scan of the tail ended, with offsets
    /// measured from the file's start. The state stops at the last valid
    /// line, so it never includes a torn or broken line.
    pub(crate) fn load(
        committed: LogPrefix,
        bytes: &[u8],
        exists: bool,
        expected_first: Option<Seq>,
        read_path: RawPath,
    ) -> (Self, ScanEnd) {
        let p = usize::try_from(committed.bytes)
            .unwrap_or(usize::MAX)
            .min(bytes.len());
        let mut committed_hasher = Hasher::new();
        committed_hasher.update(&bytes[..p]);
        let scan = logfmt::scan(&bytes[p..], expected_first);
        let base = p as u64;
        let tail_lines: Vec<LineSpan> = scan
            .lines
            .iter()
            .map(|l| LineSpan {
                seq: l.seq,
                start: l.start + base,
                payload_start: l.payload_start + base,
                end: l.end + base,
            })
            .collect();
        let valid = usize::try_from(scan.valid_len()).unwrap_or(0);
        let tail = bytes[p..p + valid].to_vec();
        let next_seq = tail_lines
            .last()
            .map(|l| l.seq.plus_one())
            .or(expected_first)
            .or(committed.last.map(Seq::plus_one))
            .unwrap_or(Seq(1));
        let scan_end = match scan.end {
            ScanEnd::Clean => ScanEnd::Clean,
            ScanEnd::Torn { offset } => ScanEnd::Torn {
                offset: offset + base,
            },
            ScanEnd::Broken { offset, error } => ScanEnd::Broken {
                offset: offset + base,
                error,
            },
        };
        let state = Self {
            handle: None,
            exists,
            dir_dirty: false,
            committed,
            committed_hasher,
            tail,
            tail_lines,
            end: base + valid as u64,
            next_seq,
            read_path,
        };
        (state, scan_end)
    }

    /// The last sequence number in the log, committed or not.
    pub(crate) fn last_appended(&self) -> Option<Seq> {
        self.tail_lines
            .last()
            .map(|l| l.seq)
            .or(self.committed.last)
    }

    /// Forgets every line that starts at or after `offset`, which must be
    /// at or after the committed prefix. The next append gets `next`.
    pub(crate) fn cut_to(&mut self, offset: u64, next: Seq) {
        let offset = offset.max(self.committed.bytes);
        self.tail_lines.retain(|l| l.end <= offset);
        let keep = usize::try_from(offset - self.committed.bytes).unwrap_or(usize::MAX);
        self.tail.truncate(keep);
        self.end = offset;
        self.next_seq = next;
    }
}

/// Milliseconds since the Unix epoch; 0 before it.
pub(crate) fn unix_ms(t: SystemTime) -> u64 {
    t.duration_since(UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

fn unqueryable(reason: &'static str) -> Refusal {
    Refusal::VolumeNotAllowed {
        volume: VolumeInfo {
            local: false,
            ..VolumeInfo::local("unknown")
        },
        reason,
    }
}

fn no_free_name() -> io::Error {
    io::Error::new(io::ErrorKind::AlreadyExists, "no free name for a temporary")
}

impl<I: Io> Store<I> {
    /// A store with no logs, no lock and no history beyond `manifest`.
    pub(crate) fn assemble(
        io: I,
        opts: OpenOptions,
        mode: Mode,
        manifest: Manifest,
        identity: Identity,
    ) -> Self {
        let seed = unix_ms(io.now()) ^ (u64::from(io.process_id()) << 32);
        let high_water = manifest.generation;
        Self {
            io,
            opts,
            mode,
            manifest,
            previous: None,
            high_water,
            identity,
            moved: AtomicBool::new(false),
            lock: None,
            logs: BTreeMap::new(),
            pending_blobs: BTreeSet::new(),
            verified_blobs: Arc::new(Mutex::new(BTreeSet::new())),
            poisoned: false,
            nonce: seed,
            trash_counter: 0,
            barriers: 0,
        }
    }

    /// What the store may do.
    pub fn mode(&self) -> Mode {
        self.mode
    }

    /// The generation of the manifest in force.
    pub fn generation(&self) -> u64 {
        self.manifest.generation
    }

    /// The manifest in force. In recovery mode this is a best-effort view:
    /// the current manifest if it parses, else the previous one, else an
    /// empty manifest.
    pub fn manifest(&self) -> &Manifest {
        &self.manifest
    }

    /// Whether an earlier `fsync` or barrier failed. A poisoned store
    /// refuses every write; reopen the project.
    pub fn is_poisoned(&self) -> bool {
        self.poisoned
    }

    /// Reads a named file, checking its size and SHA-256 against the
    /// manifest. If the bytes at its path do not match, the journal is
    /// tried.
    pub fn read_file(&self, path: &FilePath) -> Result<Vec<u8>, ReadError> {
        let entry = self.manifest.file(path).ok_or(ReadError::Missing)?;
        self.read_named(path, entry)
    }

    /// Reads a named file and decodes it as JSON. Duplicate keys and
    /// out-of-range numbers are refused.
    #[cfg(feature = "serde")]
    pub fn read_json<T: serde::de::DeserializeOwned>(
        &self,
        path: &FilePath,
    ) -> Result<T, ReadError> {
        let bytes = self.read_file(path)?;
        crate::canonical::from_slice_serde(&bytes).map_err(|e| ReadError::Decode(e.to_string()))
    }

    /// Closes the store: empties the lock record and releases the lock.
    /// Nothing is committed.
    ///
    /// Dropping the store does the same on a best-effort basis. Use
    /// `close` to see errors. Even on error the lock is released; the next
    /// open then reports this writer as having died.
    pub fn close(mut self) -> Result<(), CloseError> {
        self.release_lock().map_err(CloseError::Io)
    }

    // ───────────────────────── Internals ─────────────────────────

    /// The clock, in Unix milliseconds.
    pub(crate) fn now_ms(&self) -> u64 {
        unix_ms(self.io.now())
    }

    /// A fresh nonce for a temporary name (SplitMix64).
    pub(crate) fn next_nonce(&mut self) -> u64 {
        self.nonce = self.nonce.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.nonce;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// Reserves a generation higher than any ever seen here. A reserved
    /// generation is never handed out again, even if the commit fails.
    pub(crate) fn next_generation(&mut self) -> u64 {
        self.high_water = self
            .high_water
            .max(self.manifest.generation)
            .saturating_add(1);
        self.high_water
    }

    /// A temporary name beside `target`, carrying `generation`. The name
    /// may be in use; [`Store::create_temp`] and [`Store::link_temp`]
    /// skip names in use.
    pub(crate) fn temp_for(&mut self, target: &RawPath, generation: u64) -> RawPath {
        let nonce = self.next_nonce();
        layout::temp_beside(target, generation, nonce)
    }

    /// Creates a new, empty temporary beside `target`.
    ///
    /// A name already in use is skipped, and the file found there is left
    /// alone. It may be a stray from a crash whose generation no other name
    /// records, and only heal may remove it. Nonces repeat when a store
    /// reopens at the same clock reading with the same process id, so
    /// leftovers of a crashed run can carry exactly the names this run
    /// would choose.
    pub(crate) fn create_temp(
        &mut self,
        target: &RawPath,
        generation: u64,
    ) -> io::Result<(RawPath, I::File)> {
        for _ in 0..TEMP_TRIES {
            let t = self.temp_for(target, generation);
            if self.io.metadata(&t)?.is_some() {
                continue;
            }
            match self.io.create_new(&t) {
                Ok(f) => return Ok((t, f)),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e),
            }
        }
        Err(no_free_name())
    }

    /// Creates a temporary beside `target` holding `bytes`, and `fsync`s
    /// it. The temporary is pushed to `temps` as soon as it exists, and
    /// never before, so a clean-up never removes a file it did not make.
    pub(crate) fn write_temp(
        &mut self,
        target: &RawPath,
        generation: u64,
        bytes: &[u8],
        temps: &mut Vec<RawPath>,
    ) -> io::Result<RawPath> {
        let (t, mut f) = self.create_temp(target, generation)?;
        temps.push(t.clone());
        f.write_all_at(0, bytes)?;
        self.fsync_file(&mut f)?;
        Ok(t)
    }

    /// Hard-links `existing` to a fresh temporary beside `target`, skipping
    /// names in use as [`Store::create_temp`] does. The temporary is pushed
    /// to `temps` once it exists.
    pub(crate) fn link_temp(
        &mut self,
        existing: &RawPath,
        target: &RawPath,
        generation: u64,
        temps: &mut Vec<RawPath>,
    ) -> io::Result<RawPath> {
        for _ in 0..TEMP_TRIES {
            let t = self.temp_for(target, generation);
            if self.io.metadata(&t)?.is_some() {
                continue;
            }
            match self.io.link(existing, &t) {
                Ok(()) => {
                    temps.push(t.clone());
                    return Ok(t);
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e),
            }
        }
        Err(no_free_name())
    }

    /// Makes the journal entry `entry` a link to `source`.
    ///
    /// An entry that is already there is accepted when it is the right one
    /// (see [`JournalCheck`]). Anything else is removed and relinked:
    /// - it may be a link that survived a crash without its data;
    /// - it may be a log from an older inode.
    ///
    /// This is safe because `source` always holds the content the entry's
    /// name records. No manifest can rely on a damaged entry, since
    /// verification checks what an entry holds. A read error is returned,
    /// and nothing is removed.
    pub(crate) fn link_journal(
        &self,
        source: &RawPath,
        entry: &RawPath,
        check: JournalCheck<'_>,
    ) -> io::Result<()> {
        if let Some(meta) = self.io.metadata(entry)? {
            if !meta.is_dir && self.journal_entry_ok(source, entry, check)? {
                return Ok(());
            }
            match self.io.remove_file(entry) {
                Err(e) if !is_not_found(&e) => return Err(e),
                _ => {}
            }
        }
        match self.io.link(source, entry) {
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                if self.journal_entry_ok(source, entry, check)? {
                    Ok(())
                } else {
                    Err(e)
                }
            }
            r => r,
        }
    }

    /// Whether the existing journal entry `entry` may stand for `source`.
    fn journal_entry_ok(
        &self,
        source: &RawPath,
        entry: &RawPath,
        check: JournalCheck<'_>,
    ) -> io::Result<bool> {
        let same_inode = || -> io::Result<bool> {
            let a = self.io.metadata(source)?;
            let b = self.io.metadata(entry)?;
            Ok(matches!((a, b), (Some(a), Some(b)) if a.identity == b.identity))
        };
        match check {
            JournalCheck::Name => Ok(true),
            JournalCheck::Log => same_inode(),
            JournalCheck::File(e) => {
                if same_inode()? {
                    return Ok(true);
                }
                Ok(read_file_opt(&self.io, entry)?
                    .is_some_and(|b| b.len() as u64 == e.size && Sha256::of(&b) == e.sha256))
            }
        }
    }

    /// Refuses unless the store may write now. The checks are the mode,
    /// poisoning, the folder's identity, the volume and sync markers.
    pub(crate) fn check_writable(&self) -> Result<(), Refusal> {
        match self.mode {
            Mode::ReadOnly => return Err(Refusal::ReadOnly),
            Mode::Recovery => return Err(Refusal::Recovery),
            Mode::ReadWrite => {}
        }
        if self.poisoned {
            return Err(Refusal::Poisoned);
        }
        self.check_folder()
    }

    /// Refuses when the folder was moved or replaced, its volume is not
    /// allowed, or it is now inside a sync folder. A moved folder stays
    /// refused for the life of the store.
    pub(crate) fn check_folder(&self) -> Result<(), Refusal> {
        let found = self.io.root_identity_by_path().ok().flatten();
        if self.moved.load(Ordering::Relaxed) {
            return Err(Refusal::FolderMoved {
                expected: self.identity,
                found,
            });
        }
        let by_handle = match self.io.root_identity_by_handle() {
            Ok(id) => id,
            Err(_) => {
                self.moved.store(true, Ordering::Relaxed);
                return Err(Refusal::FolderMoved {
                    expected: self.identity,
                    found,
                });
            }
        };
        if let Err(r) = check_identity(self.identity, by_handle, found) {
            self.moved.store(true, Ordering::Relaxed);
            return Err(r);
        }
        let volume = self
            .io
            .volume()
            .map_err(|_| unqueryable("the volume could not be queried"))?;
        check_volume(&volume, &self.opts.volume_policy)?;
        let markers = self
            .io
            .sync_markers(&self.opts.extra_sync_markers)
            .map_err(|_| unqueryable("sync markers could not be checked"))?;
        check_sync(&markers)
    }

    /// Issues a barrier. A failure poisons the store.
    pub(crate) fn barrier(&mut self) -> io::Result<()> {
        match self.io.barrier() {
            Ok(()) => {
                self.barriers += 1;
                Ok(())
            }
            Err(e) => {
                self.poisoned = true;
                Err(e)
            }
        }
    }

    /// `fsync`s a folder. A failure poisons the store.
    pub(crate) fn fsync_dir(&mut self, dir: &RawPath) -> io::Result<()> {
        self.io.fsync_dir(dir).inspect_err(|_| self.poisoned = true)
    }

    /// `fsync`s a file. A failure poisons the store.
    pub(crate) fn fsync_file<F: IoFile>(&mut self, f: &mut F) -> io::Result<()> {
        f.fsync().inspect_err(|_| self.poisoned = true)
    }

    /// Creates any missing folder of the `.tapestry` skeleton and `fsync`s
    /// the parents of those it created. No barrier is issued.
    pub(crate) fn ensure_skeleton(&mut self) -> io::Result<()> {
        let mut dirty: Vec<RawPath> = Vec::new();
        for d in layout::SKELETON {
            let p = raw(d);
            if self.io.metadata(&p)?.is_some_and(|m| m.is_dir) {
                continue;
            }
            match self.io.create_dir(&p) {
                Ok(()) => dirty.push(p.parent().unwrap_or_default()),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e),
            }
        }
        dirty.sort();
        dirty.dedup();
        for d in &dirty {
            self.fsync_dir(d)?;
        }
        Ok(())
    }

    /// Creates the missing folders above `target`, outermost first.
    ///
    /// Returns the folders whose entries changed: the parent of each folder
    /// created. The caller must `fsync` them before its first barrier.
    pub(crate) fn ensure_parent_dirs(&self, target: &RawPath) -> io::Result<Vec<RawPath>> {
        let mut dirty = Vec::new();
        let comps: Vec<&[u8]> = target.components().collect();
        let Some((_, parents)) = comps.split_last() else {
            return Ok(dirty);
        };
        let mut cur = RawPath::root();
        for c in parents {
            let next = cur.join_bytes(c);
            match self.io.metadata(&next)? {
                Some(m) if m.is_dir => {}
                Some(_) => {
                    return Err(io::Error::new(
                        io::ErrorKind::NotADirectory,
                        "a file is in the way of a folder",
                    ));
                }
                None => match self.io.create_dir(&next) {
                    Ok(()) => dirty.push(cur.clone()),
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                    Err(e) => return Err(e),
                },
            }
            cur = next;
        }
        Ok(dirty)
    }

    /// Reads a named file at its path, or else in the journal, checking
    /// size and SHA-256.
    pub(crate) fn read_named(
        &self,
        path: &FilePath,
        entry: &FileEntry,
    ) -> Result<Vec<u8>, ReadError> {
        let mut first_err: Option<ReadError> = None;
        for p in [RawPath::from(path), layout::journal_file(&entry.sha256)] {
            match read_file_opt(&self.io, &p) {
                Ok(Some(bytes)) => {
                    let found = Sha256::of(&bytes);
                    if found == entry.sha256 && bytes.len() as u64 == entry.size {
                        return Ok(bytes);
                    }
                    if first_err.is_none() {
                        first_err = Some(ReadError::Corrupt {
                            expected: entry.sha256,
                            found,
                        });
                    }
                }
                Ok(None) => {}
                Err(e) => {
                    if first_err.is_none() {
                        first_err = Some(ReadError::Io(e));
                    }
                }
            }
        }
        Err(first_err.unwrap_or(ReadError::Missing))
    }

    /// Makes a trash entry holding a copy of `item`, with its origin
    /// record.
    ///
    /// Both files and both folders are `fsync`ed, but no barrier is issued:
    /// the caller's next barrier makes the entry durable.
    pub(crate) fn write_trash_entry(
        &mut self,
        origin: &Origin,
        item: &[u8],
    ) -> io::Result<TrashId> {
        let mut tries = 0u32;
        let id = loop {
            let id = TrashId::new(origin.at_ms, self.trash_counter);
            self.trash_counter = self.trash_counter.wrapping_add(1);
            match self.io.create_dir(&trash::entry_dir(&id)) {
                Ok(()) => break id,
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists && tries < 1000 => tries += 1,
                Err(e) => return Err(e),
            }
        };
        let mut f = self.io.create_new(&trash::origin_path(&id))?;
        f.write_all_at(0, &origin.to_bytes())?;
        self.fsync_file(&mut f)?;
        drop(f);
        let mut f = self.io.create_new(&trash::item_path(&id))?;
        f.write_all_at(0, item)?;
        self.fsync_file(&mut f)?;
        drop(f);
        self.fsync_dir(&trash::entry_dir(&id))?;
        self.fsync_dir(&raw(layout::TRASH))?;
        Ok(id)
    }

    /// Saves the bytes of `log` from `offset` to the end of the file into
    /// trash, then cuts the log at `offset`. The next append gets
    /// `from_seq`.
    ///
    /// The steps are:
    /// 1. Write the trash entry, `fsync` it.
    /// 2. Barrier.
    /// 3. Truncate the log, `fsync` it.
    /// 4. Barrier.
    ///
    /// So the cut never becomes durable without the saved copy. A crash
    /// between the barriers can leave the records both in trash and in the
    /// log, but never in neither.
    ///
    /// The caller guarantees `offset` is at a line start and after the
    /// committed prefix.
    pub(crate) fn save_tail_and_cut(
        &mut self,
        log: &LogName,
        offset: u64,
        from_seq: Seq,
    ) -> io::Result<TrashId> {
        let path = RawPath::from(log);
        let mut f = self.io.open_write(&path)?;
        let len = f.size()?;
        let bytes = f.read_range(offset, len.saturating_sub(offset))?;
        let origin = Origin {
            at_ms: self.now_ms(),
            kind: TrashKind::LogTail,
            path: path.as_bytes().to_vec(),
            sha256: Sha256::of(&bytes),
            size: bytes.len() as u64,
            log: Some(log.clone()),
            from_seq: Some(from_seq),
        };
        let id = self.write_trash_entry(&origin, &bytes)?;
        self.barrier()?;
        f.set_len(offset)?;
        self.fsync_file(&mut f)?;
        self.barrier()?;
        if let Some(state) = self.logs.get_mut(log) {
            state.cut_to(offset, from_seq);
        }
        Ok(id)
    }

    /// Empties the lock record and releases the lock. Does nothing if no
    /// lock is held.
    fn release_lock(&mut self) -> io::Result<()> {
        match self.lock.take() {
            Some(mut lock) => {
                lock.set_len(0)?;
                lock.fsync()
            }
            None => Ok(()),
        }
    }
}

impl<I: Io> Drop for Store<I> {
    fn drop(&mut self) {
        let _ = self.release_lock();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::options::AppInfo;
    use crate::sim::SimIo;

    fn lines(range: std::ops::RangeInclusive<u64>) -> Vec<u8> {
        range
            .flat_map(|s| logfmt::encode_line(Seq(s), b"x"))
            .collect()
    }

    #[test]
    fn log_state_load_and_cut() {
        let mut bytes = lines(1..=4);
        let two = logfmt::encode_line(Seq(1), b"x").len() * 2;
        let prefix = LogPrefix {
            first: Some(Seq(1)),
            last: Some(Seq(2)),
            bytes: two as u64,
            sha256: Sha256::of(&bytes[..two]),
        };
        let full = bytes.len() as u64;
        bytes.extend_from_slice(b"5 abc");
        let (mut st, end) =
            LogState::<()>::load(prefix, &bytes, true, Some(Seq(3)), RawPath::from("l"));
        assert_eq!(end, ScanEnd::Torn { offset: full });
        assert_eq!(st.committed_hasher.clone().finish(), prefix.sha256);
        assert_eq!(st.tail_lines.len(), 2);
        assert_eq!(st.end, full);
        assert_eq!(st.next_seq, Seq(5));
        assert_eq!(st.last_appended(), Some(Seq(4)));

        let start4 = st.tail_lines[1].start;
        st.cut_to(start4, Seq(4));
        assert_eq!(st.tail_lines.len(), 1);
        assert_eq!(st.end, start4);
        assert_eq!(st.tail.len() as u64, start4 - prefix.bytes);
        assert_eq!(st.last_appended(), Some(Seq(3)));
    }

    #[test]
    fn empty_log_expects_one() {
        let bytes = lines(2..=2);
        let (st, end) = LogState::<()>::load(
            LogPrefix::empty(),
            &bytes,
            true,
            Some(Seq(1)),
            RawPath::from("l"),
        );
        assert!(matches!(end, ScanEnd::Broken { offset: 0, .. }));
        assert_eq!(st.next_seq, Seq(1));
        assert_eq!(st.last_appended(), None);
    }

    #[test]
    fn unix_ms_before_epoch_is_zero() {
        assert_eq!(unix_ms(UNIX_EPOCH), 0);
        assert_eq!(unix_ms(UNIX_EPOCH + std::time::Duration::from_millis(5)), 5);
    }

    #[test]
    fn a_temporary_name_in_use_is_skipped_and_left_alone() {
        let io = SimIo::default();
        let mut s = Store::create(
            io.clone(),
            OpenOptions::read_write(AppInfo::new("test", "1.0")),
        )
        .unwrap();
        let target = RawPath::from("session.json");
        // Replay the nonce sequence, as a store reopening after a crash
        // at the same clock reading does.
        let seed = s.nonce;
        let (first, f) = s.create_temp(&target, 5).unwrap();
        drop(f);
        s.nonce = seed;
        let mut temps = Vec::new();
        let linked = s.link_temp(&first, &target, 5, &mut temps).unwrap();
        assert_ne!(first, linked);
        assert_eq!(temps, vec![linked.clone()]);
        s.nonce = seed;
        let mut temps = Vec::new();
        let written = s.write_temp(&target, 5, b"x", &mut temps).unwrap();
        assert!(written != first && written != linked);
        assert!(io.raw_exists(first.to_str().unwrap()), "never removed");
    }
}
