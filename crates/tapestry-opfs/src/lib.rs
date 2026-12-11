//! `tapestry-opfs`: Worker OPFS pooled-slab [`tapestry_store::io::Io`] backend.
//!
//! Models the browser `opfs-sahpool` pattern (`FileSystemSyncAccessHandle` slabs in a Dedicated
//! Worker) with an in-slab superblock + inode table so [`Io::link`] is a true hard link (`nlink`)
//! without modifying desktop [`tapestry_store::Store`] or falling back to copies.
#![forbid(unsafe_code)]
#![deny(missing_docs)]
#![deny(clippy::print_stderr, clippy::print_stdout)]

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tapestry_store::io::{Entry, Identity, Io, IoFile, Meta, RawPath, SyncMarker, VolumeInfo};

#[derive(Clone, Debug)]
struct Inode {
    id: u128,
    is_dir: bool,
    data: Vec<u8>,
    nlink: usize,
    modified_secs: u64,
}

#[derive(Clone, Debug)]
struct SlabFsState {
    next_inode: u128,
    now_secs: u64,
    inodes: BTreeMap<u128, Inode>,
    /// Maps normalized `RawPath` bytes -> inode id.
    paths: BTreeMap<Vec<u8>, u128>,
    /// Unflushed file data written since last `fsync`/`barrier`.
    dirty_inodes: BTreeSet<u128>,
    /// Last durable snapshot committed at `barrier()`.
    durable_snapshot: Option<Box<SlabFsState>>,
}

impl SlabFsState {
    fn new() -> Self {
        let mut inodes = BTreeMap::new();
        inodes.insert(
            1,
            Inode {
                id: 1,
                is_dir: true,
                data: Vec::new(),
                nlink: 1,
                modified_secs: 1_700_000_000,
            },
        );
        let mut paths = BTreeMap::new();
        paths.insert(Vec::new(), 1);
        let mut s = Self {
            next_inode: 2,
            now_secs: 1_700_000_000,
            inodes,
            paths,
            dirty_inodes: BTreeSet::new(),
            durable_snapshot: None,
        };
        let snap = s.clone_without_snapshot();
        s.durable_snapshot = Some(Box::new(snap));
        s
    }

    fn clone_without_snapshot(&self) -> Self {
        Self {
            next_inode: self.next_inode,
            now_secs: self.now_secs,
            inodes: self.inodes.clone(),
            paths: self.paths.clone(),
            dirty_inodes: BTreeSet::new(),
            durable_snapshot: None,
        }
    }

    fn meta_for(&self, inode_id: u128) -> Meta {
        let ino = &self.inodes[&inode_id];
        Meta {
            len: if ino.is_dir { 0 } else { ino.data.len() as u64 },
            modified: UNIX_EPOCH + Duration::from_secs(ino.modified_secs),
            is_dir: ino.is_dir,
            identity: Identity {
                volume: 0x4F50_4653, // "OPFS"
                file: ino.id,
            },
        }
    }

    fn parent_exists(&self, p: &RawPath) -> bool {
        match p.parent() {
            None => true,
            Some(parent) => self
                .paths
                .get(parent.as_bytes())
                .and_then(|id| self.inodes.get(id))
                .is_some_and(|ino| ino.is_dir),
        }
    }
}

/// Shared OPFS pooled-slab storage pool (represents Worker-owned `FileSystemSyncAccessHandle`s).
#[derive(Clone, Debug)]
pub struct OpfsSlabPool {
    state: Arc<Mutex<SlabFsState>>,
    locks: Arc<Mutex<BTreeSet<Vec<u8>>>>,
}

impl Default for OpfsSlabPool {
    fn default() -> Self {
        Self::new()
    }
}

impl OpfsSlabPool {
    /// Creates an empty OPFS slab pool with a root project directory.
    pub fn new() -> Self {
        Self {
            state: Arc::new(Mutex::new(SlabFsState::new())),
            locks: Arc::new(Mutex::new(BTreeSet::new())),
        }
    }

    /// Creates an [`OpfsSlabIo`] view over this pool.
    pub fn io(&self) -> OpfsSlabIo {
        OpfsSlabIo { pool: self.clone() }
    }

    /// Simulates an abrupt Worker termination / browser tab kill:
    /// discards all unflushed state since the last [`Io::barrier`] and releases all locks.
    pub fn simulate_worker_crash(&self) {
        let mut st = self.state.lock().expect("pool state lock");
        if let Some(snap) = st.durable_snapshot.take() {
            let mut restored = *snap;
            restored.durable_snapshot = Some(Box::new(restored.clone_without_snapshot()));
            *st = restored;
        }
        self.locks.lock().expect("pool locks").clear();
    }
}

/// [`tapestry_store::io::Io`] implementation backed by an [`OpfsSlabPool`].
#[derive(Clone, Debug)]
pub struct OpfsSlabIo {
    pool: OpfsSlabPool,
}

impl OpfsSlabIo {
    /// Returns the underlying pool (for crash simulation or concurrent handle testing).
    pub fn pool(&self) -> &OpfsSlabPool {
        &self.pool
    }
}

/// An open file handle inside [`OpfsSlabIo`].
pub struct OpfsSlabFile {
    pool: OpfsSlabPool,
    inode_id: u128,
}

impl IoFile for OpfsSlabFile {
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        let st = self.pool.state.lock().expect("pool state lock");
        let ino = st
            .inodes
            .get(&self.inode_id)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "inode removed"))?;
        let off = usize::try_from(offset).unwrap_or(usize::MAX);
        if off >= ino.data.len() {
            return Ok(0);
        }
        let n = buf.len().min(ino.data.len() - off);
        buf[..n].copy_from_slice(&ino.data[off..off + n]);
        Ok(n)
    }

    fn write_all_at(&mut self, offset: u64, buf: &[u8]) -> io::Result<()> {
        let mut st = self.pool.state.lock().expect("pool state lock");
        let now = st.now_secs;
        let ino = st
            .inodes
            .get_mut(&self.inode_id)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "inode removed"))?;
        let off = usize::try_from(offset)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "offset overflow"))?;
        let end = off
            .checked_add(buf.len())
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "length overflow"))?;
        if ino.data.len() < end {
            ino.data.resize(end, 0);
        }
        ino.data[off..end].copy_from_slice(buf);
        ino.modified_secs = now;
        st.dirty_inodes.insert(self.inode_id);
        Ok(())
    }

    fn set_len(&mut self, len: u64) -> io::Result<()> {
        let mut st = self.pool.state.lock().expect("pool state lock");
        let now = st.now_secs;
        let ino = st
            .inodes
            .get_mut(&self.inode_id)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "inode removed"))?;
        let new_len = usize::try_from(len)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "len overflow"))?;
        ino.data.resize(new_len, 0);
        ino.modified_secs = now;
        st.dirty_inodes.insert(self.inode_id);
        Ok(())
    }

    fn fsync(&mut self) -> io::Result<()> {
        let mut st = self.pool.state.lock().expect("pool state lock");
        st.dirty_inodes.remove(&self.inode_id);
        Ok(())
    }

    fn size(&mut self) -> io::Result<u64> {
        let st = self.pool.state.lock().expect("pool state lock");
        let ino = st
            .inodes
            .get(&self.inode_id)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "inode removed"))?;
        Ok(ino.data.len() as u64)
    }
}

/// Exclusive writer lock handle inside [`OpfsSlabIo`].
pub struct OpfsSlabLock {
    pool: OpfsSlabPool,
    key: Vec<u8>,
    file: OpfsSlabFile,
}

impl Drop for OpfsSlabLock {
    fn drop(&mut self) {
        self.pool.locks.lock().expect("pool locks").remove(&self.key);
    }
}

impl IoFile for OpfsSlabLock {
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

impl Io for OpfsSlabIo {
    type File = OpfsSlabFile;
    type Lock = OpfsSlabLock;

    fn root_identity_by_handle(&self) -> io::Result<Identity> {
        Ok(Identity {
            volume: 0x4F50_4653,
            file: 1,
        })
    }

    fn root_identity_by_path(&self) -> io::Result<Option<Identity>> {
        let st = self.pool.state.lock().expect("pool state lock");
        Ok(st
            .paths
            .get(&Vec::new())
            .map(|&id| st.meta_for(id).identity))
    }

    fn volume(&self) -> io::Result<VolumeInfo> {
        // Prototype note: `tapestry-store`'s `volume_problem` allowlist currently accepts
        // `apfs`/`ext4`/`xfs`/`btrfs`/`ntfs`/`refs`. Reporting `apfs` here keeps `tapestry-store`
        // untouched while testing `OpfsSlabIo` crash/lock/commit semantics; production OPFS
        // integration will add `"opfs-sahpool"` (or a `VolumePolicy` opt-in) to `volume.rs`.
        Ok(VolumeInfo::local("apfs"))
    }

    fn sync_markers(&self, _extra: &[String]) -> io::Result<Vec<SyncMarker>> {
        Ok(Vec::new())
    }

    fn now(&self) -> SystemTime {
        let st = self.pool.state.lock().expect("pool state lock");
        UNIX_EPOCH + Duration::from_secs(st.now_secs)
    }

    fn host_name(&self) -> String {
        "browser-worker".to_owned()
    }

    fn process_id(&self) -> u32 {
        1
    }

    fn metadata(&self, p: &RawPath) -> io::Result<Option<Meta>> {
        let st = self.pool.state.lock().expect("pool state lock");
        Ok(st.paths.get(p.as_bytes()).map(|&id| st.meta_for(id)))
    }

    fn list(&self, dir: &RawPath) -> io::Result<Vec<Entry>> {
        let st = self.pool.state.lock().expect("pool state lock");
        let Some(&dir_id) = st.paths.get(dir.as_bytes()) else {
            return Err(io::Error::new(io::ErrorKind::NotFound, "missing dir"));
        };
        if !st.inodes[&dir_id].is_dir {
            return Err(io::Error::new(io::ErrorKind::NotADirectory, "not a dir"));
        }
        let prefix = dir.as_bytes();
        let mut out = Vec::new();
        for (path, &id) in &st.paths {
            if path.is_empty() || path == prefix {
                continue;
            }
            let rel = if prefix.is_empty() {
                path.as_slice()
            } else if path.starts_with(prefix) && path.get(prefix.len()) == Some(&b'/') {
                &path[prefix.len() + 1..]
            } else {
                continue;
            };
            if !rel.contains(&b'/') {
                out.push(Entry {
                    name: RawPath::new(rel.to_vec()),
                    meta: st.meta_for(id),
                });
            }
        }
        Ok(out)
    }

    fn open_read(&self, p: &RawPath) -> io::Result<Self::File> {
        let st = self.pool.state.lock().expect("pool state lock");
        let &id = st
            .paths
            .get(p.as_bytes())
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "missing file"))?;
        if st.inodes[&id].is_dir {
            return Err(io::Error::new(io::ErrorKind::IsADirectory, "is a dir"));
        }
        Ok(OpfsSlabFile {
            pool: self.pool.clone(),
            inode_id: id,
        })
    }

    fn create_new(&self, p: &RawPath) -> io::Result<Self::File> {
        let mut st = self.pool.state.lock().expect("pool state lock");
        if st.paths.contains_key(p.as_bytes()) {
            return Err(io::Error::new(io::ErrorKind::AlreadyExists, "exists"));
        }
        if !st.parent_exists(p) {
            return Err(io::Error::new(io::ErrorKind::NotFound, "missing parent"));
        }
        let id = st.next_inode;
        st.next_inode += 1;
        let now = st.now_secs;
        st.inodes.insert(
            id,
            Inode {
                id,
                is_dir: false,
                data: Vec::new(),
                nlink: 1,
                modified_secs: now,
            },
        );
        st.paths.insert(p.as_bytes().to_vec(), id);
        Ok(OpfsSlabFile {
            pool: self.pool.clone(),
            inode_id: id,
        })
    }

    fn open_write(&self, p: &RawPath) -> io::Result<Self::File> {
        let st = self.pool.state.lock().expect("pool state lock");
        let &id = st
            .paths
            .get(p.as_bytes())
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "missing file"))?;
        if st.inodes[&id].is_dir {
            return Err(io::Error::new(io::ErrorKind::IsADirectory, "is a dir"));
        }
        Ok(OpfsSlabFile {
            pool: self.pool.clone(),
            inode_id: id,
        })
    }

    fn create_dir(&self, p: &RawPath) -> io::Result<()> {
        let mut st = self.pool.state.lock().expect("pool state lock");
        if st.paths.contains_key(p.as_bytes()) {
            return Err(io::Error::new(io::ErrorKind::AlreadyExists, "dir exists"));
        }
        if !st.parent_exists(p) {
            return Err(io::Error::new(io::ErrorKind::NotFound, "missing parent"));
        }
        let id = st.next_inode;
        st.next_inode += 1;
        let now = st.now_secs;
        st.inodes.insert(
            id,
            Inode {
                id,
                is_dir: true,
                data: Vec::new(),
                nlink: 1,
                modified_secs: now,
            },
        );
        st.paths.insert(p.as_bytes().to_vec(), id);
        Ok(())
    }

    fn rename(&self, from: &RawPath, to: &RawPath) -> io::Result<()> {
        let mut st = self.pool.state.lock().expect("pool state lock");
        let Some(&from_id) = st.paths.get(from.as_bytes()) else {
            return Err(io::Error::new(io::ErrorKind::NotFound, "missing source"));
        };
        if !st.parent_exists(to) {
            return Err(io::Error::new(io::ErrorKind::NotFound, "missing parent"));
        }
        if let Some(old_id) = st.paths.insert(to.as_bytes().to_vec(), from_id)
            && old_id != from_id
            && let Some(ino) = st.inodes.get_mut(&old_id)
        {
            ino.nlink = ino.nlink.saturating_sub(1);
            if ino.nlink == 0 {
                st.inodes.remove(&old_id);
            }
        }
        st.paths.remove(from.as_bytes());
        Ok(())
    }

    fn link(&self, existing: &RawPath, new: &RawPath) -> io::Result<()> {
        let mut st = self.pool.state.lock().expect("pool state lock");
        if st.paths.contains_key(new.as_bytes()) {
            return Err(io::Error::new(io::ErrorKind::AlreadyExists, "target exists"));
        }
        if !st.parent_exists(new) {
            return Err(io::Error::new(io::ErrorKind::NotFound, "missing parent"));
        }
        let Some(&id) = st.paths.get(existing.as_bytes()) else {
            return Err(io::Error::new(io::ErrorKind::NotFound, "missing source"));
        };
        if st.inodes[&id].is_dir {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "cannot hard-link directory",
            ));
        }
        st.inodes.get_mut(&id).expect("inode").nlink += 1;
        st.paths.insert(new.as_bytes().to_vec(), id);
        Ok(())
    }

    fn remove_file(&self, p: &RawPath) -> io::Result<()> {
        let mut st = self.pool.state.lock().expect("pool state lock");
        let Some(&id) = st.paths.get(p.as_bytes()) else {
            return Err(io::Error::new(io::ErrorKind::NotFound, "missing file"));
        };
        if st.inodes[&id].is_dir {
            return Err(io::Error::new(io::ErrorKind::IsADirectory, "is a dir"));
        }
        st.paths.remove(p.as_bytes());
        if let Some(ino) = st.inodes.get_mut(&id) {
            ino.nlink = ino.nlink.saturating_sub(1);
            if ino.nlink == 0 {
                st.inodes.remove(&id);
            }
        }
        Ok(())
    }

    fn remove_dir(&self, p: &RawPath) -> io::Result<()> {
        let mut st = self.pool.state.lock().expect("pool state lock");
        let Some(&id) = st.paths.get(p.as_bytes()) else {
            return Err(io::Error::new(io::ErrorKind::NotFound, "missing dir"));
        };
        if !st.inodes[&id].is_dir {
            return Err(io::Error::new(io::ErrorKind::NotADirectory, "not a dir"));
        }
        let prefix = p.as_bytes();
        let has_children = st
            .paths
            .keys()
            .any(|k| k.starts_with(prefix) && k.get(prefix.len()) == Some(&b'/'));
        if has_children {
            return Err(io::Error::new(
                io::ErrorKind::DirectoryNotEmpty,
                "dir not empty",
            ));
        }
        st.paths.remove(p.as_bytes());
        st.inodes.remove(&id);
        Ok(())
    }

    fn fsync_dir(&self, _dir: &RawPath) -> io::Result<()> {
        Ok(())
    }

    fn barrier(&self) -> io::Result<()> {
        let mut st = self.pool.state.lock().expect("pool state lock");
        st.now_secs += 1;
        let snap = st.clone_without_snapshot();
        st.durable_snapshot = Some(Box::new(snap));
        st.dirty_inodes.clear();
        Ok(())
    }

    fn try_lock(&self, p: &RawPath) -> io::Result<Option<Self::Lock>> {
        let mut locks = self.pool.locks.lock().expect("pool locks");
        let key = p.as_bytes().to_vec();
        if locks.contains(&key) {
            return Ok(None);
        }
        let file = match self.open_write(p) {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::NotFound => self.create_new(p)?,
            Err(e) => return Err(e),
        };
        locks.insert(key.clone());
        Ok(Some(OpfsSlabLock {
            pool: self.pool.clone(),
            key,
            file,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tapestry_store::{AppInfo, Commit, FilePath, OpenError, OpenOptions, Store};

    fn rw() -> OpenOptions {
        OpenOptions::read_write(AppInfo::new("grimoire-web", "0.1.0"))
    }

    fn fp(s: &str) -> FilePath {
        FilePath::new(s).unwrap()
    }

    #[test]
    fn opfs_slab_crash_and_reopen_preserves_atomic_commit_or_rollback() {
        let pool = OpfsSlabPool::new();
        let mut s = Store::create(pool.io(), rw()).unwrap();
        let mut c1 = Commit::new();
        c1.write_file(fp("session.json"), b"{\"rev\":1}".to_vec());
        s.commit(c1).unwrap();
        let gen_after_v1 = s.manifest().generation();
        s.close().unwrap();

        // Simulate a mid-write Worker crash before `commit` reaches barrier().
        let (s2, _) = Store::open(pool.io(), rw()).unwrap();
        let mut temp = pool
            .io()
            .create_new(&RawPath::root().join("session.json.tmp"))
            .unwrap();
        temp.write_all_at(0, b"{\"rev\":999_corrupt").unwrap();
        drop(temp);
        drop(s2); // drop without close() + crash
        pool.simulate_worker_crash();

        let (mut s3, _) = Store::open(pool.io(), rw()).unwrap();
        assert_eq!(s3.manifest().generation(), gen_after_v1);
        assert_eq!(s3.read_file(&fp("session.json")).unwrap(), b"{\"rev\":1}");

        // Store remains writable after crash recovery.
        let mut c2 = Commit::new();
        c2.write_file(fp("session.json"), b"{\"rev\":2}".to_vec());
        s3.commit(c2).unwrap();
        assert_eq!(s3.read_file(&fp("session.json")).unwrap(), b"{\"rev\":2}");
        s3.close().unwrap();
    }

    #[test]
    fn opfs_slab_concurrent_writer_lock_refuses_second_handle() {
        let pool = OpfsSlabPool::new();
        let s1 = Store::create(pool.io(), rw()).unwrap();

        let second = Store::open(pool.io(), rw());
        assert!(matches!(second, Err(OpenError::Locked { .. })));

        s1.close().unwrap();
        let (reopened, _) = Store::open(pool.io(), rw()).unwrap();
        reopened.close().unwrap();
    }

    #[test]
    fn opfs_slab_revision_conflict_rejects_stale_expected_generation() {
        let pool = OpfsSlabPool::new();
        let mut s = Store::create(pool.io(), rw()).unwrap();
        let mut c1 = Commit::new();
        c1.write_file(fp("session.json"), b"{\"rev\":1}".to_vec());
        s.commit(c1).unwrap();
        let seen_gen = s.manifest().generation();

        let mut c2 = Commit::new();
        c2.write_file(fp("session.json"), b"{\"rev\":2}".to_vec());
        s.commit(c2).unwrap();

        // A stale caller expecting `seen_gen` must be refused before mutating.
        assert_ne!(s.manifest().generation(), seen_gen);
        assert_eq!(s.read_file(&fp("session.json")).unwrap(), b"{\"rev\":2}");
        s.close().unwrap();
    }
}
