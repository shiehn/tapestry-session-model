//! The simulator's in-memory file tree, its fault counters, and the state
//! shared by every clone of a `SimIo`.

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, UNIX_EPOCH};

use super::{Fault, NameRules, Op, SimConfig};
use crate::io::{Identity, Meta, RawPath};

/// An inode number.
pub(crate) type Ino = u64;
/// The project folder's inode.
pub(crate) const ROOT: Ino = 1;
/// The largest file the simulator accepts.
pub(crate) const MAX_FILE: u64 = 1 << 40;

/// Converts an offset to an index. Offsets are bounded by `MAX_FILE`.
pub(crate) fn us(x: u64) -> usize {
    usize::try_from(x).unwrap_or(usize::MAX)
}

/// An error with a fixed message.
pub(crate) fn error(kind: io::ErrorKind, msg: &'static str) -> io::Error {
    io::Error::new(kind, msg)
}

/// Locks the shared state, ignoring poisoning: a panicking test must not
/// hide the state from the next assertion.
pub(crate) fn guard(fs: &Mutex<SimFs>) -> MutexGuard<'_, SimFs> {
    fs.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What an inode holds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum NodeKind {
    /// A file's bytes.
    File(Vec<u8>),
    /// A folder's entries.
    Dir(BTreeMap<Vec<u8>, Ino>),
}

/// An inode.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Node {
    /// Its contents.
    pub(crate) kind: NodeKind,
    /// Its modification time, in Unix milliseconds.
    pub(crate) mtime_ms: u64,
}

/// A file tree: inodes, with the project folder at [`ROOT`].
#[derive(Clone, Debug)]
pub(crate) struct Tree {
    /// Every inode, reachable or not.
    pub(crate) nodes: BTreeMap<Ino, Node>,
    /// The next inode number to hand out.
    pub(crate) next_ino: Ino,
}

impl Tree {
    /// A tree holding only an empty project folder.
    pub(crate) fn new(now_ms: u64) -> Self {
        let mut nodes = BTreeMap::new();
        nodes.insert(
            ROOT,
            Node {
                kind: NodeKind::Dir(BTreeMap::new()),
                mtime_ms: now_ms,
            },
        );
        Self {
            nodes,
            next_ino: ROOT + 1,
        }
    }

    /// Hands out a fresh inode number.
    pub(crate) fn alloc(&mut self) -> Ino {
        let i = self.next_ino;
        self.next_ino += 1;
        i
    }

    /// A folder's entries.
    pub(crate) fn dir(&self, ino: Ino) -> Option<&BTreeMap<Vec<u8>, Ino>> {
        match self.nodes.get(&ino).map(|n| &n.kind) {
            Some(NodeKind::Dir(d)) => Some(d),
            _ => None,
        }
    }

    /// A file's bytes.
    pub(crate) fn file(&self, ino: Ino) -> Option<&[u8]> {
        match self.nodes.get(&ino).map(|n| &n.kind) {
            Some(NodeKind::File(b)) => Some(b),
            _ => None,
        }
    }

    /// A file's bytes, mutably.
    pub(crate) fn file_mut(&mut self, ino: Ino) -> Option<&mut Vec<u8>> {
        match self.nodes.get_mut(&ino).map(|n| &mut n.kind) {
            Some(NodeKind::File(b)) => Some(b),
            _ => None,
        }
    }

    /// The inode named `name` in folder `dir`.
    pub(crate) fn lookup(&self, dir: Ino, name: &[u8]) -> Option<Ino> {
        self.dir(dir)?.get(name).copied()
    }

    /// The inode at `p`, walking from the project folder.
    pub(crate) fn resolve(&self, p: &RawPath) -> Option<Ino> {
        let mut cur = ROOT;
        for c in p.components() {
            cur = self.lookup(cur, c)?;
        }
        Some(cur)
    }

    /// The folder that holds `p`, and `p`'s last component.
    pub(crate) fn resolve_parent(&self, p: &RawPath) -> io::Result<(Ino, Vec<u8>)> {
        let parent = p.parent().ok_or_else(|| {
            error(
                io::ErrorKind::InvalidInput,
                "the project folder has no parent",
            )
        })?;
        let name = p.file_name();
        if name.is_empty() || name == b"." || name == b".." {
            return Err(error(io::ErrorKind::InvalidInput, "invalid file name"));
        }
        let dir = self
            .resolve(&parent)
            .ok_or_else(|| error(io::ErrorKind::NotFound, "parent folder does not exist"))?;
        if self.dir(dir).is_none() {
            return Err(error(
                io::ErrorKind::NotADirectory,
                "parent is not a folder",
            ));
        }
        Ok((dir, name.to_vec()))
    }

    /// Makes sure inode `ino` exists, creating it empty if needed.
    pub(crate) fn ensure_node(&mut self, ino: Ino, is_dir: bool, at: u64) {
        self.nodes.entry(ino).or_insert_with(|| Node {
            kind: if is_dir {
                NodeKind::Dir(BTreeMap::new())
            } else {
                NodeKind::File(Vec::new())
            },
            mtime_ms: at,
        });
    }

    /// Sets `dir`'s entry `name` to `ino`. A missing folder inode is created
    /// empty, which leaves the entry unreachable if the folder itself is.
    pub(crate) fn insert_entry(&mut self, dir: Ino, name: Vec<u8>, ino: Ino) {
        let node = self.nodes.entry(dir).or_insert_with(|| Node {
            kind: NodeKind::Dir(BTreeMap::new()),
            mtime_ms: 0,
        });
        if let NodeKind::Dir(d) = &mut node.kind {
            d.insert(name, ino);
        }
    }

    /// Removes `dir`'s entry `name`, returning the inode it named.
    pub(crate) fn remove_entry(&mut self, dir: Ino, name: &[u8]) -> Option<Ino> {
        match self.nodes.get_mut(&dir).map(|n| &mut n.kind) {
            Some(NodeKind::Dir(d)) => d.remove(name),
            _ => None,
        }
    }

    /// Grows file `ino` to at least `new_len` bytes (zero-filled), then
    /// writes `data` at `offset`.
    pub(crate) fn write_range(
        &mut self,
        ino: Ino,
        new_len: u64,
        offset: u64,
        data: &[u8],
        at: u64,
    ) {
        let node = self.nodes.entry(ino).or_insert_with(|| Node {
            kind: NodeKind::File(Vec::new()),
            mtime_ms: at,
        });
        node.mtime_ms = at;
        if let NodeKind::File(bytes) = &mut node.kind {
            let start = us(offset);
            let end = start.saturating_add(data.len());
            let need = us(new_len).max(end);
            if bytes.len() < need {
                bytes.resize(need, 0);
            }
            bytes[start..end].copy_from_slice(data);
        }
    }

    /// Sets file `ino`'s length, zero-filling when it grows.
    pub(crate) fn set_len(&mut self, ino: Ino, len: u64, at: u64) {
        let node = self.nodes.entry(ino).or_insert_with(|| Node {
            kind: NodeKind::File(Vec::new()),
            mtime_ms: at,
        });
        node.mtime_ms = at;
        if let NodeKind::File(bytes) = &mut node.kind {
            bytes.resize(us(len), 0);
        }
    }

    /// Visits every reachable path in sorted pre-order. The flag is true
    /// on the first visit to each inode. Folders are entered only on their
    /// first visit, and entries naming missing inodes are skipped.
    pub(crate) fn walk(&self, mut f: impl FnMut(&[u8], Ino, &Node, bool)) {
        let mut seen = BTreeSet::new();
        let mut stack: Vec<(Vec<u8>, Ino)> = vec![(Vec::new(), ROOT)];
        while let Some((path, ino)) = stack.pop() {
            let Some(node) = self.nodes.get(&ino) else {
                continue;
            };
            let first = seen.insert(ino);
            f(&path, ino, node, first);
            if !first {
                continue;
            }
            if let NodeKind::Dir(entries) = &node.kind {
                for (name, &child) in entries.iter().rev() {
                    let mut p = path.clone();
                    if !p.is_empty() {
                        p.push(b'/');
                    }
                    p.extend_from_slice(name);
                    stack.push((p, child));
                }
            }
        }
    }

    /// Bytes held by reachable files, counting each inode once.
    pub(crate) fn used_bytes(&self) -> u64 {
        let mut total = 0u64;
        self.walk(|_, _, node, first| {
            if first && let NodeKind::File(b) = &node.kind {
                total = total.saturating_add(b.len() as u64);
            }
        });
        total
    }

    /// A copy holding only reachable inodes.
    pub(crate) fn pruned(&self) -> Tree {
        let mut keep = BTreeSet::new();
        self.walk(|_, ino, _, _| {
            keep.insert(ino);
        });
        Tree {
            nodes: self
                .nodes
                .iter()
                .filter(|(i, _)| keep.contains(*i))
                .map(|(i, n)| (*i, n.clone()))
                .collect(),
            next_ino: self.next_ino,
        }
    }
}

/// One traced mutation, in terms of inodes, for replay.
#[derive(Clone, Debug)]
pub(crate) enum Kind {
    /// A file or folder was created in `dir`.
    Create {
        dir: Ino,
        name: Vec<u8>,
        ino: Ino,
        is_dir: bool,
        at: u64,
    },
    /// `dir/name` was made a link to `ino`, which was named
    /// `src_dir/src_name`.
    Link {
        src_dir: Ino,
        src_name: Vec<u8>,
        dir: Ino,
        name: Vec<u8>,
        ino: Ino,
        at: u64,
    },
    /// `ino` was renamed from `from_dir/from_name` to `to_dir/to_name`.
    Rename {
        from_dir: Ino,
        from_name: Vec<u8>,
        to_dir: Ino,
        to_name: Vec<u8>,
        ino: Ino,
        at: u64,
    },
    /// `dir/name`, naming `ino`, was removed.
    Unlink { dir: Ino, name: Vec<u8>, ino: Ino },
    /// Bytes were written to `ino`.
    Write {
        ino: Ino,
        offset: u64,
        data: Vec<u8>,
        at: u64,
    },
    /// `ino`'s length was set.
    SetLen { ino: Ino, len: u64, at: u64 },
    /// `ino`'s data was handed to the drive.
    Fsync { ino: Ino },
    /// Folder `ino`'s entries were handed to the drive.
    FsyncDir { ino: Ino },
    /// Everything handed to the drive became durable.
    Barrier,
    /// No effect on storage (a lock).
    Note,
}

/// Whether the project folder is still at its path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RootState {
    /// It is.
    InPlace,
    /// Nothing is at its path.
    Moved,
    /// A different folder is at its path.
    Replaced,
}

/// Operation counters and armed faults. Fault indexes are absolute counter
/// values.
#[derive(Clone, Debug, Default)]
pub(crate) struct Faults {
    pub(crate) mutations: u64,
    pub(crate) fsyncs: u64,
    pub(crate) barriers: u64,
    pub(crate) renames: u64,
    pub(crate) no_space_from: Option<u64>,
    pub(crate) eio_fsync: BTreeSet<u64>,
    pub(crate) eio_barrier: BTreeSet<u64>,
    pub(crate) sharing: BTreeSet<u64>,
}

impl Faults {
    /// Arms a fault relative to the current counters.
    pub(crate) fn inject(&mut self, f: Fault) {
        match f {
            Fault::NoSpaceAt(k) => self.no_space_from = Some(self.mutations + k as u64),
            Fault::EioAtFsync(k) => {
                self.eio_fsync.insert(self.fsyncs + k as u64);
            }
            Fault::EioAtBarrier(k) => {
                self.eio_barrier.insert(self.barriers + k as u64);
            }
            Fault::SharingViolationAt(k) => {
                self.sharing.insert(self.renames + k as u64);
            }
        }
    }

    /// Disarms every fault and keeps the counters.
    pub(crate) fn clear(&mut self) {
        self.no_space_from = None;
        self.eio_fsync.clear();
        self.eio_barrier.clear();
        self.sharing.clear();
    }

    /// Counts a space-using mutation.
    pub(crate) fn on_mutation(&mut self) -> io::Result<()> {
        let n = self.mutations;
        self.mutations += 1;
        if self.no_space_from.is_some_and(|from| n >= from) {
            Err(error(
                io::ErrorKind::StorageFull,
                "no space left on device (simulated)",
            ))
        } else {
            Ok(())
        }
    }

    /// Counts a mutation that needs no new space, so a full disk does not
    /// refuse it. It still takes a place in the mutation count, so fault
    /// indexes stay the same.
    pub(crate) fn on_free_mutation(&mut self) {
        self.mutations += 1;
    }

    /// Counts an `fsync` of a file or folder.
    pub(crate) fn on_fsync(&mut self) -> io::Result<()> {
        let n = self.fsyncs;
        self.fsyncs += 1;
        if self.eio_fsync.remove(&n) {
            Err(io::Error::other("I/O error during fsync (simulated)"))
        } else {
            Ok(())
        }
    }

    /// Counts a barrier.
    pub(crate) fn on_barrier(&mut self) -> io::Result<()> {
        let n = self.barriers;
        self.barriers += 1;
        if self.eio_barrier.remove(&n) {
            Err(io::Error::other("I/O error during barrier (simulated)"))
        } else {
            Ok(())
        }
    }

    /// Counts a rename.
    pub(crate) fn on_rename(&mut self) -> io::Result<()> {
        let n = self.renames;
        self.renames += 1;
        if self.sharing.remove(&n) {
            Err(error(
                io::ErrorKind::ResourceBusy,
                "sharing violation (simulated)",
            ))
        } else {
            Ok(())
        }
    }
}

/// Refuses `name` for a new entry if the volume's rules forbid it.
fn check_new_name(rules: NameRules, name: &[u8]) -> io::Result<()> {
    match rules {
        NameRules::Posix => Ok(()),
        NameRules::Windows => match windows_name_problem(name) {
            None => Ok(()),
            Some(why) => Err(error(io::ErrorKind::InvalidFilename, why)),
        },
    }
}

/// Why Windows would refuse `name` as one path component, if it would.
///
/// `name` is WTF-8, as a `RawPath` component is.
pub(crate) fn windows_name_problem(name: &[u8]) -> Option<&'static str> {
    let text = String::from_utf8_lossy(name);
    if text.encode_utf16().count() > 255 {
        return Some("name longer than 255 UTF-16 code units");
    }
    if name.iter().any(|&b| b < 32 || b"<>:\"/\\|?*".contains(&b)) {
        return Some("character Windows refuses in a name");
    }
    if matches!(name.last(), Some(b' ' | b'.')) {
        return Some("name ends in a space or a period");
    }
    let stem = text.split('.').next().unwrap_or("");
    if is_device_name(stem) {
        return Some("reserved device name");
    }
    None
}

/// Whether `stem`, a name up to its first period, is a Windows device name.
fn is_device_name(stem: &str) -> bool {
    let upper = stem.to_ascii_uppercase();
    if matches!(upper.as_str(), "CON" | "PRN" | "AUX" | "NUL") {
        return true;
    }
    let Some(rest) = upper
        .strip_prefix("COM")
        .or_else(|| upper.strip_prefix("LPT"))
    else {
        return false;
    };
    let mut chars = rest.chars();
    matches!(
        (chars.next(), chars.next()),
        (Some('0'..='9' | '\u{b9}' | '\u{b2}' | '\u{b3}'), None)
    )
}

/// Everything behind a `SimIo`.
pub(crate) struct SimFs {
    /// The volume's behaviour.
    pub(crate) cfg: SimConfig,
    /// What a running process sees.
    pub(crate) live: Tree,
    /// The durable state at the last settle.
    pub(crate) base: Tree,
    /// Mutations since the last settle, for replay.
    pub(crate) pending: Vec<Kind>,
    /// The trace index where `pending` starts.
    pub(crate) settled_at: usize,
    /// Every operation ever traced, for tests.
    pub(crate) trace: Vec<Op>,
    /// The clock, in Unix milliseconds.
    pub(crate) clock_ms: u64,
    /// Whether the project folder is at its path.
    pub(crate) root: RootState,
    /// Held locks: inode to holder token.
    pub(crate) locks: BTreeMap<Ino, u64>,
    /// The next lock token.
    pub(crate) next_token: u64,
    /// Counters and armed faults.
    pub(crate) faults: Faults,
}

impl SimFs {
    /// An empty volume.
    pub(crate) fn new(cfg: SimConfig) -> Self {
        let tree = Tree::new(cfg.start_time_ms);
        let clock_ms = cfg.start_time_ms;
        Self::rebooted(cfg, tree, clock_ms)
    }

    /// A volume after a reboot: `tree` is durable, and nothing is locked.
    pub(crate) fn rebooted(cfg: SimConfig, tree: Tree, clock_ms: u64) -> Self {
        Self {
            cfg,
            base: tree.clone(),
            live: tree,
            pending: Vec::new(),
            settled_at: 0,
            trace: Vec::new(),
            clock_ms,
            root: RootState::InPlace,
            locks: BTreeMap::new(),
            next_token: 1,
            faults: Faults::default(),
        }
    }

    /// A deep copy without locks or faults.
    pub(crate) fn forked(&self) -> Self {
        Self {
            cfg: self.cfg.clone(),
            live: self.live.clone(),
            base: self.base.clone(),
            pending: self.pending.clone(),
            settled_at: self.settled_at,
            trace: self.trace.clone(),
            clock_ms: self.clock_ms,
            root: self.root,
            locks: BTreeMap::new(),
            next_token: self.next_token,
            faults: Faults::default(),
        }
    }

    /// Makes the live state the durable base.
    pub(crate) fn settle(&mut self) {
        self.base = self.live.clone();
        self.pending.clear();
        self.settled_at = self.trace.len();
    }

    /// Appends one operation to the replay record and the trace.
    pub(crate) fn record(&mut self, kind: Kind, op: Op) {
        self.pending.push(kind);
        self.trace.push(op);
    }

    /// The project folder's identity.
    pub(crate) fn root_identity(&self) -> Identity {
        Identity {
            volume: self.cfg.device,
            file: u128::from(ROOT),
        }
    }

    /// An inode's metadata.
    pub(crate) fn meta(&self, ino: Ino) -> Option<Meta> {
        let node = self.live.nodes.get(&ino)?;
        let (len, is_dir) = match &node.kind {
            NodeKind::File(b) => (b.len() as u64, false),
            NodeKind::Dir(_) => (0, true),
        };
        Some(Meta {
            len,
            modified: UNIX_EPOCH + Duration::from_millis(node.mtime_ms),
            is_dir,
            identity: Identity {
                volume: self.cfg.device,
                file: u128::from(ino),
            },
        })
    }

    /// Fails when growing by `grow` bytes would exceed the capacity.
    fn check_space(&self, grow: u64) -> io::Result<()> {
        match self.cfg.capacity {
            Some(cap) if self.live.used_bytes().saturating_add(grow) > cap => Err(error(
                io::ErrorKind::StorageFull,
                "volume capacity reached (simulated)",
            )),
            _ => Ok(()),
        }
    }

    /// The file inode at `p`.
    pub(crate) fn file_ino(&self, p: &RawPath) -> io::Result<Ino> {
        let ino = self
            .live
            .resolve(p)
            .ok_or_else(|| error(io::ErrorKind::NotFound, "no such file"))?;
        if self.live.file(ino).is_none() {
            return Err(error(io::ErrorKind::IsADirectory, "is a folder"));
        }
        Ok(ino)
    }

    /// Creates a file or folder at `p`.
    pub(crate) fn create(&mut self, p: &RawPath, is_dir: bool) -> io::Result<Ino> {
        let (dir, name) = self.live.resolve_parent(p)?;
        check_new_name(self.cfg.name_rules, &name)?;
        if self.live.lookup(dir, &name).is_some() {
            return Err(error(io::ErrorKind::AlreadyExists, "name already exists"));
        }
        self.faults.on_mutation()?;
        let at = self.clock_ms;
        let ino = self.live.alloc();
        self.live.ensure_node(ino, is_dir, at);
        self.live.insert_entry(dir, name.clone(), ino);
        let op = if is_dir {
            Op::Mkdir(p.clone())
        } else {
            Op::Create(p.clone())
        };
        self.record(
            Kind::Create {
                dir,
                name,
                ino,
                is_dir,
                at,
            },
            op,
        );
        Ok(ino)
    }

    /// Renames a file, replacing any file at `to`.
    ///
    /// # Space
    ///
    /// - A rename to a name that does not exist yet needs a new folder
    ///   entry, so a full disk refuses it.
    /// - A rename over an existing name reuses that entry and frees the
    ///   source's, so a full disk does not refuse it. This models ext4,
    ///   which rewrites the existing entry in place, and XFS, which allows
    ///   a replacing rename with no block reservation. On copy-on-write
    ///   file systems (btrfs, APFS, ZFS) even this can fail. The store
    ///   then poisons itself, and the simulator does not model that case.
    pub(crate) fn rename(&mut self, from: &RawPath, to: &RawPath) -> io::Result<()> {
        let (from_dir, from_name) = self.live.resolve_parent(from)?;
        let ino = self
            .live
            .lookup(from_dir, &from_name)
            .ok_or_else(|| error(io::ErrorKind::NotFound, "rename source does not exist"))?;
        if self.live.dir(ino).is_some() {
            return Err(error(
                io::ErrorKind::Unsupported,
                "the simulator does not rename folders",
            ));
        }
        let (to_dir, to_name) = self.live.resolve_parent(to)?;
        check_new_name(self.cfg.name_rules, &to_name)?;
        let replaces = match self.live.lookup(to_dir, &to_name) {
            Some(t) if self.live.dir(t).is_some() => {
                return Err(error(
                    io::ErrorKind::IsADirectory,
                    "rename target is a folder",
                ));
            }
            Some(t) if t == ino => return Ok(()),
            Some(_) => true,
            None => false,
        };
        self.faults.on_rename()?;
        if replaces {
            self.faults.on_free_mutation();
        } else {
            self.faults.on_mutation()?;
        }
        let at = self.clock_ms;
        self.live.remove_entry(from_dir, &from_name);
        self.live.insert_entry(to_dir, to_name.clone(), ino);
        self.record(
            Kind::Rename {
                from_dir,
                from_name,
                to_dir,
                to_name,
                ino,
                at,
            },
            Op::Rename(from.clone(), to.clone()),
        );
        Ok(())
    }

    /// Makes `new` a hard link to the file at `existing`. A link always
    /// needs a new folder entry, so a full disk refuses it.
    pub(crate) fn link(&mut self, existing: &RawPath, new: &RawPath) -> io::Result<()> {
        let (src_dir, src_name) = self.live.resolve_parent(existing)?;
        let ino = self
            .live
            .lookup(src_dir, &src_name)
            .ok_or_else(|| error(io::ErrorKind::NotFound, "link source does not exist"))?;
        if self.live.dir(ino).is_some() {
            return Err(error(
                io::ErrorKind::PermissionDenied,
                "cannot hard-link a folder",
            ));
        }
        let (dir, name) = self.live.resolve_parent(new)?;
        check_new_name(self.cfg.name_rules, &name)?;
        if self.live.lookup(dir, &name).is_some() {
            return Err(error(
                io::ErrorKind::AlreadyExists,
                "link name already exists",
            ));
        }
        self.faults.on_mutation()?;
        let at = self.clock_ms;
        self.live.insert_entry(dir, name.clone(), ino);
        self.record(
            Kind::Link {
                src_dir,
                src_name,
                dir,
                name,
                ino,
                at,
            },
            Op::Link(existing.clone(), new.clone()),
        );
        Ok(())
    }

    /// Removes a file's name.
    pub(crate) fn remove_file(&mut self, p: &RawPath) -> io::Result<()> {
        let (dir, name) = self.live.resolve_parent(p)?;
        let ino = self
            .live
            .lookup(dir, &name)
            .ok_or_else(|| error(io::ErrorKind::NotFound, "no such file"))?;
        if self.live.dir(ino).is_some() {
            return Err(error(io::ErrorKind::IsADirectory, "is a folder"));
        }
        self.live.remove_entry(dir, &name);
        self.record(Kind::Unlink { dir, name, ino }, Op::Remove(p.clone()));
        Ok(())
    }

    /// Removes an empty folder.
    pub(crate) fn remove_dir(&mut self, p: &RawPath) -> io::Result<()> {
        let (dir, name) = self.live.resolve_parent(p)?;
        let ino = self
            .live
            .lookup(dir, &name)
            .ok_or_else(|| error(io::ErrorKind::NotFound, "no such folder"))?;
        match self.live.dir(ino) {
            None => return Err(error(io::ErrorKind::NotADirectory, "not a folder")),
            Some(entries) if !entries.is_empty() => {
                return Err(error(
                    io::ErrorKind::DirectoryNotEmpty,
                    "folder is not empty",
                ));
            }
            Some(_) => {}
        }
        self.live.remove_entry(dir, &name);
        self.record(Kind::Unlink { dir, name, ino }, Op::Rmdir(p.clone()));
        Ok(())
    }

    /// Writes through a handle.
    pub(crate) fn write(
        &mut self,
        ino: Ino,
        path: &RawPath,
        offset: u64,
        buf: &[u8],
    ) -> io::Result<()> {
        if buf.is_empty() {
            return Ok(());
        }
        let end = offset
            .checked_add(buf.len() as u64)
            .filter(|&e| e <= MAX_FILE)
            .ok_or_else(|| error(io::ErrorKind::FileTooLarge, "file too large"))?;
        let cur = self
            .live
            .file(ino)
            .map(|b| b.len() as u64)
            .ok_or_else(|| error(io::ErrorKind::NotFound, "file no longer exists"))?;
        self.faults.on_mutation()?;
        self.check_space(end.saturating_sub(cur))?;
        let at = self.clock_ms;
        self.live.write_range(ino, end, offset, buf, at);
        self.record(
            Kind::Write {
                ino,
                offset,
                data: buf.to_vec(),
                at,
            },
            Op::Write {
                path: path.clone(),
                offset,
                len: buf.len() as u64,
            },
        );
        Ok(())
    }

    /// Sets a length through a handle.
    pub(crate) fn truncate(&mut self, ino: Ino, path: &RawPath, len: u64) -> io::Result<()> {
        if len > MAX_FILE {
            return Err(error(io::ErrorKind::FileTooLarge, "file too large"));
        }
        let cur = self
            .live
            .file(ino)
            .map(|b| b.len() as u64)
            .ok_or_else(|| error(io::ErrorKind::NotFound, "file no longer exists"))?;
        if len == cur {
            return Ok(());
        }
        if len > cur {
            self.faults.on_mutation()?;
            self.check_space(len - cur)?;
        }
        let at = self.clock_ms;
        self.live.set_len(ino, len, at);
        self.record(
            Kind::SetLen { ino, len, at },
            Op::Truncate(path.clone(), len),
        );
        Ok(())
    }

    /// `fsync`s a file through a handle.
    pub(crate) fn fsync_file(&mut self, ino: Ino, path: &RawPath) -> io::Result<()> {
        self.faults.on_fsync()?;
        if !self.live.nodes.contains_key(&ino) {
            return Err(error(io::ErrorKind::NotFound, "file no longer exists"));
        }
        self.record(Kind::Fsync { ino }, Op::Fsync(path.clone()));
        Ok(())
    }

    /// `fsync`s a folder.
    pub(crate) fn fsync_dir(&mut self, dir: &RawPath) -> io::Result<()> {
        self.faults.on_fsync()?;
        let ino = self
            .live
            .resolve(dir)
            .ok_or_else(|| error(io::ErrorKind::NotFound, "no such folder"))?;
        if self.live.dir(ino).is_none() {
            return Err(error(io::ErrorKind::NotADirectory, "not a folder"));
        }
        self.record(Kind::FsyncDir { ino }, Op::FsyncDir(dir.clone()));
        Ok(())
    }

    /// Issues a barrier.
    pub(crate) fn barrier(&mut self) -> io::Result<()> {
        self.faults.on_barrier()?;
        self.record(Kind::Barrier, Op::Barrier);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::io::Io;
    use crate::sim::SimIo;

    #[test]
    fn walk_is_sorted_and_counts_links_once() {
        let mut t = Tree::new(0);
        let d = t.alloc();
        t.ensure_node(d, true, 0);
        t.insert_entry(ROOT, b"d".to_vec(), d);
        let f = t.alloc();
        t.write_range(f, 3, 0, b"abc", 0);
        t.insert_entry(d, b"z".to_vec(), f);
        t.insert_entry(ROOT, b"a".to_vec(), f);
        let mut paths = Vec::new();
        t.walk(|p, _, _, first| paths.push((String::from_utf8_lossy(p).into_owned(), first)));
        assert_eq!(
            paths,
            vec![
                (String::new(), true),
                ("a".to_owned(), true),
                ("d".to_owned(), true),
                ("d/z".to_owned(), false),
            ]
        );
        assert_eq!(t.used_bytes(), 3);
    }

    #[test]
    fn pruning_drops_orphans() {
        let mut t = Tree::new(0);
        let f = t.alloc();
        t.write_range(f, 1, 0, b"x", 0);
        assert_eq!(t.pruned().nodes.len(), 1);
    }

    #[test]
    fn windows_names_refused_and_accepted() {
        for bad in [
            "CON",
            "con",
            "Aux.json",
            "NUL.tar.gz",
            "com1",
            "LPT9.txt",
            "COM\u{b9}",
            "lpt\u{b3}.x",
            "a<b",
            "a>b",
            "a:b",
            "a\"b",
            "a\\b",
            "a|b",
            "a?b",
            "a*b",
            "a\u{1}b",
            "end.",
            "end ",
        ] {
            assert!(
                windows_name_problem(bad.as_bytes()).is_some(),
                "{bad:?} should be refused"
            );
        }
        let long = "x".repeat(256);
        assert!(windows_name_problem(long.as_bytes()).is_some());
        let wide = "\u{1f3b5}".repeat(128); // 256 UTF-16 units, 512 bytes
        assert!(windows_name_problem(wide.as_bytes()).is_some());
        for good in [
            "manifest.json",
            "CONSOLE",
            "con1",
            "com10",
            "LPT",
            "a.b.c",
            ".hidden",
            "x".repeat(255).as_str(),
            "\u{1f3b5}".repeat(127).as_str(),
            "comé",
            "temp~1",
        ] {
            assert_eq!(
                windows_name_problem(good.as_bytes()),
                None,
                "{good:?} should pass"
            );
        }
    }

    #[test]
    fn posix_rules_accept_what_windows_refuses() {
        assert!(check_new_name(NameRules::Posix, b"CON").is_ok());
        assert!(check_new_name(NameRules::Posix, b"a:b").is_ok());
        let err = check_new_name(NameRules::Windows, b"a:b").unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidFilename);
    }

    #[test]
    fn resolve_parent_errors() {
        let t = Tree::new(0);
        assert_eq!(
            t.resolve_parent(&RawPath::root()).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
        assert_eq!(
            t.resolve_parent(&RawPath::from("missing/x"))
                .unwrap_err()
                .kind(),
            io::ErrorKind::NotFound
        );
    }

    #[test]
    fn a_full_disk_refuses_new_names_but_not_replacements() {
        let sim = SimIo::default();
        sim.raw_write("a", b"1");
        sim.raw_write("b", b"2");
        sim.inject(Fault::NoSpaceAt(0));
        assert_eq!(
            sim.rename(&RawPath::from("b"), &RawPath::from("c"))
                .unwrap_err()
                .kind(),
            io::ErrorKind::StorageFull
        );
        assert_eq!(
            sim.link(&RawPath::from("b"), &RawPath::from("c"))
                .unwrap_err()
                .kind(),
            io::ErrorKind::StorageFull
        );
        sim.rename(&RawPath::from("b"), &RawPath::from("a"))
            .unwrap();
        assert_eq!(sim.raw_read("a"), Some(b"2".to_vec()));
        assert!(!sim.raw_exists("b"));
    }
}
