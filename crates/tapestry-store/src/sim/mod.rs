//! A simulated file system with a power-loss model, for crash testing.
//!
//! [`SimIo`] implements [`Io`] in memory. It builds on every target,
//! including `wasm32-unknown-unknown`, because it never reads the real
//! clock or process id. Clones of a `SimIo` share one file system, like
//! several handles in one process. [`SimIo::fork`] makes an independent
//! copy, like a disk image.
//!
//! # The power-loss model
//!
//! The simulator keeps a *durable base*: the state at the last
//! [`SimIo::settle`]. It also keeps a trace of every mutation since then. A
//! crash state is formed in three steps:
//!
//! 1. Choose a *cut*: the operations before it happened; the rest did not.
//! 2. For each operation before the cut, decide whether it survives.
//! 3. Replay the survivors, in order, onto the base.
//!
//! Each kind of operation follows its own survival rule:
//!
//! | Operation | Must survive when | Otherwise |
//! |---|---|---|
//! | A write or truncate | An `fsync` of the same file, followed by a barrier, both happen before the cut. | May be lost. A write that spans several pages may also survive torn: the file grows to the full new size, but only the first page, or only the last page, of the new bytes arrives, and the rest keeps its old bytes or zeros. |
//! | A create, `mkdir`, link, unlink or `rmdir` | An `fsync` of its parent folder, followed by a barrier, both happen before the cut. | May be lost, independently of every other operation. |
//! | A rename | An `fsync` of both its parent folders, followed by a barrier, both happen before the cut. | May be lost, independently of every other operation. |
//! | An `fsync` or barrier | Nothing to decide. | It only determines which operations must survive. |
//!
//! This is stricter than real file systems, which keep some ordering among
//! metadata operations.
//!
//! **Dependencies.** An optional rename or link whose source name did not
//! survive is dropped. A required one is applied anyway, because its inode
//! is reachable through the new name.
//!
//! **Reboot.** After a crash no lock is held and no fault is armed. The
//! surviving state is the new durable base.
//!
//! # Crash states
//!
//! [`SimIo::crash_states`] yields every distinct post-reboot state for
//! every cut after a mark. Within a cut, each optional operation is a
//! *choice*:
//! - a single-page write, a truncate or a folder operation is worth 1 bit;
//! - a multi-page write is worth 2 bits (lost, kept, first page, last
//!   page).
//!
//! A cut whose choices fit in [`CrashPolicy::max_optional`] bits is
//! enumerated exhaustively. A larger cut is sampled, using:
//! - nothing kept;
//! - everything kept;
//! - each choice flipped alone from both of those;
//! - [`CrashPolicy::samples`] seeded random choices.
//!
//! States are deduplicated across cuts.
//!
//! # Faults
//!
//! [`Fault`]s inject errors: a full disk, `EIO` from an `fsync` or a
//! barrier, and Windows-style sharing violations on rename.
//!
//! - A failed `fsync` or barrier is not recorded, so it guarantees nothing.
//! - A full disk stays full until [`SimIo::clear_faults`].

mod crash;
mod fs;

use std::fmt;
use std::fmt::Write as _;
use std::io;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use self::fs::{Ino, RootState, SimFs, error, guard};
use crate::io::{Entry, Identity, Io, IoFile, Meta, RawPath, SyncMarker, VolumeInfo};

pub use self::crash::CrashStates;

/// The process id a new [`SimIo`] reports.
const DEFAULT_PID: u32 = 4242;

/// How a simulated volume behaves.
#[derive(Clone, Debug)]
pub struct SimConfig {
    /// What the volume reports about itself.
    pub volume: VolumeInfo,
    /// The page size for torn writes, in bytes.
    pub page_size: u32,
    /// The most file bytes the volume holds, or `None` for no limit.
    pub capacity: Option<u64>,
    /// Sync markers reported for the project folder.
    pub markers: Vec<SyncMarker>,
    /// The clock at start, in Unix milliseconds.
    pub start_time_ms: u64,
    /// The host name reported for lock records.
    pub host_name: String,
    /// The device number used in identities.
    pub device: u64,
    /// Which names the volume accepts for new entries.
    pub name_rules: NameRules,
}

/// Which names a simulated volume accepts when an entry is created,
/// renamed to or linked.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum NameRules {
    /// Any name except an empty one, `.` and `..`, as on macOS and Linux.
    #[default]
    Posix,
    /// Also refuses what Windows refuses, as documented in Microsoft's
    /// "Naming Files, Paths, and Namespaces":
    /// - the characters `< > : " / \ | ? *` and the control characters
    ///   0 to 31;
    /// - the device names `CON`, `PRN`, `AUX`, `NUL`, `COM0` to `COM9`,
    ///   `LPT0` to `LPT9`, and `COM` or `LPT` followed by a superscript
    ///   digit, in any case, alone or followed by an extension;
    /// - a name ending in a space or a period;
    /// - a name longer than 255 UTF-16 code units.
    ///
    /// The refusal is `ErrorKind::InvalidFilename`, which is how Rust
    /// reports the Windows error `ERROR_INVALID_NAME` (123). Folders stay
    /// case-sensitive: only the names are checked.
    Windows,
}

impl Default for SimConfig {
    /// A local APFS volume with 4 KiB pages, no capacity limit, no sync
    /// markers, and the clock at 2023-11-14.
    fn default() -> Self {
        Self {
            volume: VolumeInfo::local("apfs"),
            page_size: 4096,
            capacity: None,
            markers: Vec::new(),
            start_time_ms: 1_700_000_000_000,
            host_name: "sim-host".to_owned(),
            device: 0x5157,
            name_rules: NameRules::Posix,
        }
    }
}

/// One traced operation, as seen by tests.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Op {
    /// A file was created.
    Create(RawPath),
    /// A folder was created.
    Mkdir(RawPath),
    /// Bytes were written to a file.
    Write {
        /// The path the file was opened by.
        path: RawPath,
        /// Where the write started.
        offset: u64,
        /// How many bytes were written.
        len: u64,
    },
    /// A file's length was set.
    Truncate(RawPath, u64),
    /// A file was `fsync`ed.
    Fsync(RawPath),
    /// A folder was `fsync`ed.
    FsyncDir(RawPath),
    /// A file was renamed from the first path to the second.
    Rename(RawPath, RawPath),
    /// The second path was made a hard link to the first.
    Link(RawPath, RawPath),
    /// A file was removed.
    Remove(RawPath),
    /// An empty folder was removed.
    Rmdir(RawPath),
    /// A drive-cache barrier.
    Barrier,
    /// The writer lock was taken on this file.
    Lock(RawPath),
}

/// A position in the trace. Crash points are numbered the same way: crash
/// point `n` means the operations before index `n` happened.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Mark(usize);

impl Mark {
    /// The trace index.
    pub fn index(self) -> usize {
        self.0
    }
}

/// An injected error. Indexes count from the moment of injection: 0 is the
/// next matching operation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fault {
    /// The n-th space-using mutation fails with `StorageFull`, and so does
    /// every later one until [`SimIo::clear_faults`].
    ///
    /// The space-using mutations are: create, `mkdir`, rename, link, a
    /// write, and a truncate that grows a file.
    NoSpaceAt(usize),
    /// The n-th `fsync`, of a file or a folder, fails once with an I/O
    /// error.
    EioAtFsync(usize),
    /// The n-th barrier fails once with an I/O error.
    EioAtBarrier(usize),
    /// The n-th rename fails once with `ResourceBusy`, as a Windows sharing
    /// violation does.
    SharingViolationAt(usize),
}

/// How many crash states to visit per crash point.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CrashPolicy {
    /// A crash point whose choices fit in this many bits is enumerated
    /// exhaustively. A single-page write, a truncate or a folder operation
    /// is one bit; a multi-page write is two.
    pub max_optional: u32,
    /// Random samples per crash point when it is too big to enumerate,
    /// beyond the boundary states.
    pub samples: u32,
    /// The seed for sampling.
    pub seed: u64,
}

impl Default for CrashPolicy {
    /// Exhaustive up to 16 bits; 256 samples above that.
    fn default() -> Self {
        Self {
            max_optional: 16,
            samples: 256,
            seed: 0x7a9e_5717_0000_0001,
        }
    }
}

impl CrashPolicy {
    /// Exhaustive up to `max_optional` bits, with the default sampling above
    /// that.
    pub fn exhaustive(max_optional: u32) -> Self {
        Self {
            max_optional,
            ..Self::default()
        }
    }

    /// Always sample, except at crash points with no choices.
    pub fn sampled(seed: u64, samples: u32) -> Self {
        Self {
            max_optional: 0,
            samples,
            seed,
        }
    }
}

/// What [`check_every_crash`] found.
#[derive(Clone, Debug, Default)]
pub struct CheckReport {
    /// Crash points visited.
    pub crash_points: usize,
    /// Distinct crash states opened.
    pub states: u64,
    /// States generated before deduplication.
    pub candidates: u64,
    /// Whether any crash point was sampled rather than enumerated.
    pub sampled: bool,
    /// The crash point and message of each state the oracle rejected.
    pub failures: Vec<(usize, String)>,
}

impl CheckReport {
    /// Panics with the first failures if there are any.
    #[track_caller]
    pub fn assert_ok(&self) {
        if self.failures.is_empty() {
            return;
        }
        let mut msg = format!(
            "{} of {} crash states failed:\n",
            self.failures.len(),
            self.states
        );
        for (cut, e) in self.failures.iter().take(20) {
            let _ = writeln!(msg, "  crash at {cut}: {e}");
        }
        panic!("{msg}");
    }
}

/// Runs `op` on a fork of `base`, then applies `oracle` to every distinct
/// crash state.
///
/// The fork is settled first, so whatever `base` holds counts as durable.
/// Crash points start where `op` begins, or at the last [`SimIo::settle`]
/// that `op` makes. A closure can therefore open a store, settle, and then
/// run the part under test.
pub fn check_every_crash<F, O>(
    base: &SimIo,
    policy: CrashPolicy,
    op: F,
    mut oracle: O,
) -> CheckReport
where
    F: FnOnce(&SimIo),
    O: FnMut(usize, &SimIo) -> Result<(), String>,
{
    let sim = base.fork();
    sim.settle();
    let mark = sim.mark();
    op(&sim);
    let mut states = sim.crash_states(mark, policy);
    let mut report = CheckReport::default();
    for (cut, state) in states.by_ref() {
        report.states += 1;
        if let Err(e) = oracle(cut, &state) {
            report.failures.push((cut, e));
        }
    }
    report.crash_points = states.crash_points();
    report.candidates = states.candidates();
    report.sampled = states.sampled();
    report
}

/// An [`Io`] with a power-loss model. Clones share one file system; use
/// [`SimIo::fork`] for an independent copy.
#[derive(Clone)]
pub struct SimIo {
    fs: Arc<Mutex<SimFs>>,
    pid: u32,
}

impl fmt::Debug for SimIo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SimIo")
            .field("pid", &self.pid)
            .finish_non_exhaustive()
    }
}

impl Default for SimIo {
    fn default() -> Self {
        Self::new(SimConfig::default())
    }
}

impl SimIo {
    /// An empty volume. The project folder exists and is empty.
    pub fn new(cfg: SimConfig) -> Self {
        Self {
            fs: Arc::new(Mutex::new(SimFs::new(cfg))),
            pid: DEFAULT_PID,
        }
    }

    fn state(&self) -> MutexGuard<'_, SimFs> {
        guard(&self.fs)
    }

    fn handle(&self, ino: Ino, path: &RawPath, writable: bool) -> SimFile {
        SimFile {
            fs: Arc::clone(&self.fs),
            ino,
            path: path.clone(),
            writable,
        }
    }

    /// An independent deep copy, including the durable base and the trace,
    /// so crash states can still be taken from it. Locks and faults are not
    /// copied.
    pub fn fork(&self) -> Self {
        Self {
            fs: Arc::new(Mutex::new(self.state().forked())),
            pid: self.pid,
        }
    }

    /// A handle on the same file system that reports another process id,
    /// as a second process on the same machine would.
    pub fn with_process_id(&self, pid: u32) -> Self {
        Self {
            fs: Arc::clone(&self.fs),
            pid,
        }
    }

    /// Treats everything done so far as durable, as an orderly shutdown
    /// would, and starts a new crash window.
    pub fn settle(&self) {
        self.state().settle();
    }

    /// The current trace position.
    pub fn mark(&self) -> Mark {
        Mark(self.state().trace.len())
    }

    /// The operations traced since `m`.
    pub fn trace_since(&self, m: Mark) -> Vec<Op> {
        let s = self.state();
        s.trace.get(m.0..).map(<[Op]>::to_vec).unwrap_or_default()
    }

    /// Arms a fault.
    pub fn inject(&self, f: Fault) {
        self.state().faults.inject(f);
    }

    /// Disarms every fault, including a full disk.
    pub fn clear_faults(&self) {
        self.state().faults.clear();
    }

    /// How many space-using mutations have been attempted so far, failed or
    /// not.
    pub fn mutations(&self) -> u64 {
        self.state().faults.mutations
    }

    /// Moves the clock forward.
    pub fn advance_clock(&self, ms: u64) {
        let mut s = self.state();
        s.clock_ms = s.clock_ms.saturating_add(ms);
    }

    /// The clock, in Unix milliseconds.
    pub fn now_ms(&self) -> u64 {
        self.state().clock_ms
    }

    /// Simulates the project folder being moved away: nothing is at its
    /// path any more. Handle-relative operations keep working, as they do
    /// on a real system.
    pub fn move_root(&self) {
        self.state().root = RootState::Moved;
    }

    /// Simulates the project folder being replaced: a different folder is
    /// now at its path.
    pub fn replace_root(&self) {
        self.state().root = RootState::Replaced;
    }

    /// Puts the project folder back at its path.
    pub fn restore_root(&self) {
        self.state().root = RootState::InPlace;
    }

    /// Reports a sync marker from now on.
    pub fn add_marker(&self, m: SyncMarker) {
        self.state().cfg.markers.push(m);
    }

    /// Stops reporting sync markers.
    pub fn clear_markers(&self) {
        self.state().cfg.markers.clear();
    }

    /// Changes what the volume reports about itself.
    pub fn set_volume(&self, v: VolumeInfo) {
        self.state().cfg.volume = v;
    }

    /// Releases every lock, as the OS does when the writer's process dies.
    /// File contents are unaffected, because the page cache survives a
    /// process crash.
    pub fn kill_process(&self) {
        self.state().locks.clear();
    }

    /// Whether the writer lock on `path` is held.
    pub fn is_locked(&self, path: &str) -> bool {
        let s = self.state();
        s.live
            .resolve(&RawPath::from(path))
            .is_some_and(|ino| s.locks.contains_key(&ino))
    }

    /// Every distinct post-reboot state reachable by crashing at or after
    /// `since` (and no earlier than the last settle), with its crash point.
    pub fn crash_states(&self, since: Mark, policy: CrashPolicy) -> CrashStates {
        CrashStates::new(&self.state(), since.0, policy, self.pid)
    }

    /// The bytes of the file at `path`, read without tracing.
    pub fn raw_read(&self, path: &str) -> Option<Vec<u8>> {
        let s = self.state();
        let ino = s.live.resolve(&RawPath::from(path))?;
        s.live.file(ino).map(<[u8]>::to_vec)
    }

    /// Whether anything is at `path`.
    pub fn raw_exists(&self, path: &str) -> bool {
        self.state().live.resolve(&RawPath::from(path)).is_some()
    }

    /// Every file path in the volume, sorted. A file with several hard
    /// links appears once per path.
    pub fn raw_files(&self) -> Vec<String> {
        let s = self.state();
        let mut out = Vec::new();
        s.live.walk(|path, _, node, _| {
            if matches!(node.kind, fs::NodeKind::File(_)) {
                out.push(String::from_utf8_lossy(path).into_owned());
            }
        });
        out.sort();
        out
    }

    /// Puts a new file with `bytes` at `path`, as an outside program saving
    /// a new file would.
    ///
    /// Missing folders are created. Any earlier file at `path` is unlinked,
    /// not changed, so its other hard links keep their bytes. This is not
    /// traced, and the volume is then settled.
    pub fn raw_write(&self, path: &str, bytes: &[u8]) {
        let mut s = self.state();
        let p = RawPath::from(path);
        let comps: Vec<Vec<u8>> = p.components().map(<[u8]>::to_vec).collect();
        let Some((last, parents)) = comps.split_last() else {
            return;
        };
        let at = s.clock_ms;
        let mut dir = fs::ROOT;
        for c in parents {
            dir = match s.live.lookup(dir, c) {
                Some(i) if s.live.dir(i).is_some() => i,
                _ => {
                    let i = s.live.alloc();
                    s.live.ensure_node(i, true, at);
                    s.live.insert_entry(dir, c.clone(), i);
                    i
                }
            };
        }
        let ino = s.live.alloc();
        s.live.write_range(ino, bytes.len() as u64, 0, bytes, at);
        s.live.insert_entry(dir, last.clone(), ino);
        s.settle();
    }

    /// Flips the low bit of the byte at `offset` in place, as bit rot
    /// would. Every hard link to the file sees the change. Returns whether
    /// the byte exists. This is not traced, and the volume is then settled.
    pub fn raw_corrupt(&self, path: &str, offset: u64) -> bool {
        let mut s = self.state();
        let Some(ino) = s.live.resolve(&RawPath::from(path)) else {
            return false;
        };
        let flipped = match s.live.file_mut(ino) {
            Some(bytes) => match bytes.get_mut(fs::us(offset)) {
                Some(b) => {
                    *b ^= 1;
                    true
                }
                None => false,
            },
            None => false,
        };
        s.settle();
        flipped
    }

    /// Sets the length of the file at `path` in place. Returns whether the
    /// file exists. This is not traced, and the volume is then settled.
    pub fn raw_truncate(&self, path: &str, len: u64) -> bool {
        let mut s = self.state();
        let Some(ino) = s.live.resolve(&RawPath::from(path)) else {
            return false;
        };
        if s.live.file(ino).is_none() {
            return false;
        }
        let at = s.clock_ms;
        s.live.set_len(ino, len, at);
        s.settle();
        true
    }

    /// Removes the name at `path`, file or folder. Returns whether it
    /// existed. This is not traced, and the volume is then settled.
    pub fn raw_remove(&self, path: &str) -> bool {
        let mut s = self.state();
        let Ok((dir, name)) = s.live.resolve_parent(&RawPath::from(path)) else {
            return false;
        };
        let removed = s.live.remove_entry(dir, &name).is_some();
        s.settle();
        removed
    }
}

impl Io for SimIo {
    type File = SimFile;
    type Lock = SimLock;

    fn root_identity_by_handle(&self) -> io::Result<Identity> {
        Ok(self.state().root_identity())
    }

    fn root_identity_by_path(&self) -> io::Result<Option<Identity>> {
        let s = self.state();
        Ok(match s.root {
            RootState::InPlace => Some(s.root_identity()),
            RootState::Moved => None,
            RootState::Replaced => Some(Identity {
                volume: s.cfg.device,
                file: u128::from(u64::MAX),
            }),
        })
    }

    fn volume(&self) -> io::Result<VolumeInfo> {
        Ok(self.state().cfg.volume.clone())
    }

    fn sync_markers(&self, extra: &[String]) -> io::Result<Vec<SyncMarker>> {
        let s = self.state();
        let mut out = s.cfg.markers.clone();
        for name in extra {
            if s.live.lookup(fs::ROOT, name.as_bytes()).is_some() {
                out.push(SyncMarker::Entry(name.clone()));
            }
        }
        Ok(out)
    }

    fn now(&self) -> SystemTime {
        UNIX_EPOCH + Duration::from_millis(self.state().clock_ms)
    }

    fn host_name(&self) -> String {
        self.state().cfg.host_name.clone()
    }

    fn process_id(&self) -> u32 {
        self.pid
    }

    fn metadata(&self, p: &RawPath) -> io::Result<Option<Meta>> {
        let s = self.state();
        Ok(s.live.resolve(p).and_then(|ino| s.meta(ino)))
    }

    fn list(&self, dir: &RawPath) -> io::Result<Vec<Entry>> {
        let s = self.state();
        let ino = s
            .live
            .resolve(dir)
            .ok_or_else(|| error(io::ErrorKind::NotFound, "folder does not exist"))?;
        let entries = s
            .live
            .dir(ino)
            .ok_or_else(|| error(io::ErrorKind::NotADirectory, "not a folder"))?;
        Ok(entries
            .iter()
            .filter_map(|(name, &child)| {
                Some(Entry {
                    name: RawPath::new(name.clone()),
                    meta: s.meta(child)?,
                })
            })
            .collect())
    }

    fn open_read(&self, p: &RawPath) -> io::Result<SimFile> {
        let ino = self.state().file_ino(p)?;
        Ok(self.handle(ino, p, false))
    }

    fn create_new(&self, p: &RawPath) -> io::Result<SimFile> {
        let ino = self.state().create(p, false)?;
        Ok(self.handle(ino, p, true))
    }

    fn open_write(&self, p: &RawPath) -> io::Result<SimFile> {
        let ino = self.state().file_ino(p)?;
        Ok(self.handle(ino, p, true))
    }

    fn create_dir(&self, p: &RawPath) -> io::Result<()> {
        self.state().create(p, true).map(|_| ())
    }

    fn rename(&self, from: &RawPath, to: &RawPath) -> io::Result<()> {
        self.state().rename(from, to)
    }

    fn link(&self, existing: &RawPath, new: &RawPath) -> io::Result<()> {
        self.state().link(existing, new)
    }

    fn remove_file(&self, p: &RawPath) -> io::Result<()> {
        self.state().remove_file(p)
    }

    fn remove_dir(&self, p: &RawPath) -> io::Result<()> {
        self.state().remove_dir(p)
    }

    fn fsync_dir(&self, dir: &RawPath) -> io::Result<()> {
        self.state().fsync_dir(dir)
    }

    fn barrier(&self) -> io::Result<()> {
        self.state().barrier()
    }

    fn try_lock(&self, p: &RawPath) -> io::Result<Option<SimLock>> {
        let mut s = self.state();
        let ino = match s.live.resolve(p) {
            Some(_) => s.file_ino(p)?,
            None => s.create(p, false)?,
        };
        if s.locks.contains_key(&ino) {
            return Ok(None);
        }
        let token = s.next_token;
        s.next_token += 1;
        s.locks.insert(ino, token);
        s.record(fs::Kind::Note, Op::Lock(p.clone()));
        drop(s);
        Ok(Some(SimLock {
            file: self.handle(ino, p, true),
            token,
        }))
    }
}

/// An open file on a [`SimIo`]. It refers to an inode, so it keeps working
/// after the file is renamed or unlinked.
pub struct SimFile {
    fs: Arc<Mutex<SimFs>>,
    ino: Ino,
    path: RawPath,
    writable: bool,
}

impl fmt::Debug for SimFile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SimFile")
            .field("path", &self.path)
            .field("writable", &self.writable)
            .finish_non_exhaustive()
    }
}

fn read_only() -> io::Error {
    error(io::ErrorKind::PermissionDenied, "file is open read-only")
}

impl IoFile for SimFile {
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        let s = guard(&self.fs);
        let data = s
            .live
            .file(self.ino)
            .ok_or_else(|| error(io::ErrorKind::NotFound, "file no longer exists"))?;
        let start = fs::us(offset).min(data.len());
        let n = buf.len().min(data.len() - start);
        buf[..n].copy_from_slice(&data[start..start + n]);
        Ok(n)
    }

    fn write_all_at(&mut self, offset: u64, buf: &[u8]) -> io::Result<()> {
        if !self.writable {
            return Err(read_only());
        }
        guard(&self.fs).write(self.ino, &self.path, offset, buf)
    }

    fn set_len(&mut self, len: u64) -> io::Result<()> {
        if !self.writable {
            return Err(read_only());
        }
        guard(&self.fs).truncate(self.ino, &self.path, len)
    }

    fn fsync(&mut self) -> io::Result<()> {
        guard(&self.fs).fsync_file(self.ino, &self.path)
    }

    fn size(&mut self) -> io::Result<u64> {
        let s = guard(&self.fs);
        s.live
            .file(self.ino)
            .map(|b| b.len() as u64)
            .ok_or_else(|| error(io::ErrorKind::NotFound, "file no longer exists"))
    }
}

/// The writer lock on a [`SimIo`]: a writable handle on the lock file that
/// releases the lock when dropped.
pub struct SimLock {
    file: SimFile,
    token: u64,
}

impl fmt::Debug for SimLock {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SimLock")
            .field("path", &self.file.path)
            .finish_non_exhaustive()
    }
}

impl IoFile for SimLock {
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        self.file.read_at(offset, buf)
    }

    fn write_all_at(&mut self, offset: u64, buf: &[u8]) -> io::Result<()> {
        self.file.write_all_at(offset, buf)
    }

    fn set_len(&mut self, len: u64) -> io::Result<()> {
        self.file.set_len(len)
    }

    fn fsync(&mut self) -> io::Result<()> {
        self.file.fsync()
    }

    fn size(&mut self) -> io::Result<u64> {
        self.file.size()
    }
}

impl Drop for SimLock {
    fn drop(&mut self) {
        let mut s = guard(&self.file.fs);
        if s.locks.get(&self.file.ino) == Some(&self.token) {
            s.locks.remove(&self.file.ino);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn put(io: &SimIo, path: &str, bytes: &[u8], sync: bool) {
        let mut f = io.create_new(&RawPath::from(path)).unwrap();
        f.write_all_at(0, bytes).unwrap();
        if sync {
            f.fsync().unwrap();
        }
    }

    fn contents(io: &SimIo, since: Mark, path: &str) -> Vec<Option<Vec<u8>>> {
        let mut seen: Vec<Option<Vec<u8>>> = io
            .crash_states(since, CrashPolicy::default())
            .map(|(_, s)| s.raw_read(path))
            .collect();
        seen.sort();
        seen.dedup();
        seen
    }

    #[test]
    fn unsynced_file_may_vanish_or_be_empty() {
        let io = SimIo::default();
        let m = io.mark();
        put(&io, "a", b"x", false);
        assert_eq!(
            contents(&io, m, "a"),
            vec![None, Some(Vec::new()), Some(b"x".to_vec())]
        );
    }

    #[test]
    fn fsync_dir_fsync_and_barrier_make_a_file_durable() {
        let io = SimIo::default();
        put(&io, "a", b"x", true);
        io.fsync_dir(&RawPath::root()).unwrap();
        io.barrier().unwrap();
        let m = io.mark();
        let states: Vec<_> = io.crash_states(m, CrashPolicy::default()).collect();
        assert_eq!(states.len(), 1);
        assert_eq!(states[0].1.raw_read("a"), Some(b"x".to_vec()));
    }

    #[test]
    fn fsync_without_barrier_is_not_enough() {
        let io = SimIo::default();
        put(&io, "a", b"x", true);
        io.fsync_dir(&RawPath::root()).unwrap();
        let m = io.mark();
        assert_eq!(contents(&io, m, "a").len(), 3);
    }

    #[test]
    fn rename_needs_a_folder_fsync() {
        let io = SimIo::default();
        put(&io, "a", b"x", true);
        io.fsync_dir(&RawPath::root()).unwrap();
        io.barrier().unwrap();
        io.rename(&RawPath::from("a"), &RawPath::from("b")).unwrap();
        io.barrier().unwrap();
        let m = io.mark();
        let mut names: Vec<(bool, bool)> = io
            .crash_states(m, CrashPolicy::default())
            .map(|(_, s)| (s.raw_exists("a"), s.raw_exists("b")))
            .collect();
        names.sort();
        assert_eq!(names, vec![(false, true), (true, false)]);

        io.fsync_dir(&RawPath::root()).unwrap();
        io.barrier().unwrap();
        let m = io.mark();
        let after: Vec<_> = io.crash_states(m, CrashPolicy::default()).collect();
        assert_eq!(after.len(), 1);
        assert!(after[0].1.raw_exists("b") && !after[0].1.raw_exists("a"));
    }

    #[test]
    fn multi_page_writes_can_tear() {
        let io = SimIo::new(SimConfig {
            page_size: 4,
            ..SimConfig::default()
        });
        put(&io, "a", b"", false);
        io.fsync_dir(&RawPath::root()).unwrap();
        io.barrier().unwrap();
        let m = io.mark();
        let mut f = io.open_write(&RawPath::from("a")).unwrap();
        f.write_all_at(0, b"abcdefghij").unwrap();
        let seen = contents(&io, m, "a");
        assert!(seen.contains(&Some(Vec::new())));
        assert!(seen.contains(&Some(b"abcdefghij".to_vec())));
        assert!(seen.contains(&Some(b"abcd\0\0\0\0\0\0".to_vec())));
        assert!(seen.contains(&Some(b"\0\0\0\0\0\0\0\0ij".to_vec())));
        assert_eq!(seen.len(), 4);
    }

    #[test]
    fn hard_links_share_bytes() {
        let io = SimIo::default();
        put(&io, "a", b"one", false);
        io.link(&RawPath::from("a"), &RawPath::from("b")).unwrap();
        let mut f = io.open_write(&RawPath::from("a")).unwrap();
        f.write_all_at(0, b"two").unwrap();
        assert_eq!(io.raw_read("b"), Some(b"two".to_vec()));
        let err = io
            .link(&RawPath::from("a"), &RawPath::from("b"))
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
    }

    #[test]
    fn large_crash_points_are_sampled() {
        let io = SimIo::default();
        let m = io.mark();
        for i in 0..20 {
            put(&io, &format!("f{i}"), b"x", false);
        }
        let mut states = io.crash_states(m, CrashPolicy::exhaustive(4));
        let n = states.by_ref().count();
        assert!(states.sampled());
        assert!(n > 0);
        assert_eq!(states.crash_points(), 41);
    }

    #[test]
    fn locks_are_exclusive_and_released() {
        let io = SimIo::default();
        let p = RawPath::from("lock");
        let first = io.try_lock(&p).unwrap();
        assert!(first.is_some());
        let other = io.with_process_id(7);
        assert_eq!(other.process_id(), 7);
        assert!(other.try_lock(&p).unwrap().is_none());
        drop(first);
        let again = other.try_lock(&p).unwrap();
        assert!(again.is_some());
        assert!(io.is_locked("lock"));
        io.kill_process();
        assert!(!io.is_locked("lock"));
        let taken = io.try_lock(&p).unwrap();
        assert!(taken.is_some());
        drop(again);
        assert!(
            io.is_locked("lock"),
            "a stale handle does not release a new lock"
        );
    }

    #[test]
    fn forks_are_independent_and_unlocked() {
        let io = SimIo::default();
        let _lock = io.try_lock(&RawPath::from("lock")).unwrap().unwrap();
        put(&io, "a", b"1", false);
        let fork = io.fork();
        assert!(fork.try_lock(&RawPath::from("lock")).unwrap().is_some());
        put(&fork, "b", b"2", false);
        assert!(!io.raw_exists("b"));
        assert_eq!(fork.raw_read("a"), Some(b"1".to_vec()));
    }

    #[test]
    fn faults() {
        let io = SimIo::default();
        io.inject(Fault::NoSpaceAt(1));
        put(&io, "a", b"", false);
        let e = io.create_new(&RawPath::from("b")).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::StorageFull);
        assert!(
            io.create_dir(&RawPath::from("d")).is_err(),
            "the disk stays full"
        );
        io.clear_faults();
        put(&io, "b", b"y", false);

        io.inject(Fault::EioAtFsync(0));
        let m = io.mark();
        assert!(io.fsync_dir(&RawPath::root()).is_err());
        assert!(
            io.trace_since(m).is_empty(),
            "a failed fsync is not recorded"
        );
        assert!(io.fsync_dir(&RawPath::root()).is_ok());

        io.inject(Fault::EioAtBarrier(0));
        assert!(io.barrier().is_err());
        assert!(io.barrier().is_ok());

        io.inject(Fault::SharingViolationAt(0));
        let e = io
            .rename(&RawPath::from("b"), &RawPath::from("c"))
            .unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::ResourceBusy);
        assert!(io.rename(&RawPath::from("b"), &RawPath::from("c")).is_ok());
    }

    #[test]
    fn windows_rules_refuse_bad_names_on_create_rename_link_and_mkdir() {
        let io = SimIo::new(SimConfig {
            name_rules: NameRules::Windows,
            ..SimConfig::default()
        });
        let bad = io::ErrorKind::InvalidFilename;
        assert_eq!(
            io.create_new(&RawPath::from("CON")).err().map(|e| e.kind()),
            Some(bad)
        );
        assert_eq!(
            io.create_dir(&RawPath::from("dir.")).unwrap_err().kind(),
            bad
        );
        drop(io.create_new(&RawPath::from("a")).unwrap());
        assert_eq!(
            io.rename(&RawPath::from("a"), &RawPath::from("a:b"))
                .unwrap_err()
                .kind(),
            bad
        );
        assert_eq!(
            io.link(&RawPath::from("a"), &RawPath::from("nul.txt"))
                .unwrap_err()
                .kind(),
            bad
        );
        io.rename(&RawPath::from("a"), &RawPath::from("b.json"))
            .unwrap();

        let posix = SimIo::default();
        drop(posix.create_new(&RawPath::from("CON")).unwrap());
        posix
            .rename(&RawPath::from("CON"), &RawPath::from("a:b"))
            .unwrap();
    }

    #[test]
    fn capacity_limit() {
        let io = SimIo::new(SimConfig {
            capacity: Some(4),
            ..SimConfig::default()
        });
        let mut f = io.create_new(&RawPath::from("a")).unwrap();
        f.write_all_at(0, b"1234").unwrap();
        let e = f.write_all_at(4, b"5").unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::StorageFull);
    }

    #[test]
    fn root_identity_changes() {
        let io = SimIo::default();
        let id = io.root_identity_by_handle().unwrap();
        assert_eq!(io.root_identity_by_path().unwrap(), Some(id));
        io.move_root();
        assert_eq!(io.root_identity_by_path().unwrap(), None);
        io.replace_root();
        assert_ne!(io.root_identity_by_path().unwrap(), Some(id));
        io.restore_root();
        assert_eq!(io.root_identity_by_path().unwrap(), Some(id));
    }

    #[test]
    fn raw_helpers() {
        let io = SimIo::default();
        io.raw_write("a/b/c.txt", b"hello");
        assert_eq!(io.raw_files(), vec!["a/b/c.txt".to_owned()]);
        assert!(io.raw_corrupt("a/b/c.txt", 0));
        assert_eq!(io.raw_read("a/b/c.txt"), Some(b"iello".to_vec()));
        assert!(io.raw_truncate("a/b/c.txt", 2));
        assert_eq!(io.raw_read("a/b/c.txt"), Some(b"ie".to_vec()));
        assert!(io.raw_remove("a/b/c.txt"));
        assert!(!io.raw_exists("a/b/c.txt"));
        let m = io.mark();
        assert_eq!(io.crash_states(m, CrashPolicy::default()).count(), 1);
    }

    #[test]
    fn check_every_crash_reports_failures() {
        let base = SimIo::default();
        let report = check_every_crash(
            &base,
            CrashPolicy::default(),
            |io| put(io, "a", b"x", false),
            |_, s| match s.raw_read("a") {
                Some(b) if b == b"x" => Err("new".into()),
                _ => Ok(()),
            },
        );
        assert_eq!(report.failures.len(), 1);
        assert_eq!(report.crash_points, 3);
        assert!(!report.sampled);
    }
}
