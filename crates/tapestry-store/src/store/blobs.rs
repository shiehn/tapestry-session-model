//! Blobs: content-addressed files written once, at once, with no barrier.
//!
//! A blob is written to a temporary while it is hashed. The temporary is
//! `fsync`ed, renamed to `<store>/<sha256>.<ext>`, and its folder is
//! `fsync`ed. The next commit's first barrier makes the blob durable
//! before any manifest names it.
//!
//! A blob already present with the same size and hash is not rewritten.
//! Commits only list blobs, so media is never copied on save.

use std::collections::BTreeSet;
use std::fmt;
use std::io::{self, Read, Seek, SeekFrom, Write};
#[cfg(all(feature = "real-io", any(unix, windows)))]
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use super::Store;
use crate::error::{ReadError, WriteError};
use crate::hash::{Hasher, Sha256};
use crate::io::{Io, IoFile, RawPath, is_not_found, read_file_opt};
use crate::layout::{self, raw};
use crate::names::{BlobExt, BlobId, BlobStore, TrashId};
use crate::trash::{self, Origin, TrashKind};

/// The read size for hashing and copying.
const CHUNK: usize = 1 << 20;

/// Hashes a file in chunks. Returns its length and SHA-256.
pub(crate) fn hash_file<I: Io>(io: &I, p: &RawPath) -> io::Result<(u64, Sha256)> {
    let mut f = io.open_read(p)?;
    let mut h = Hasher::new();
    let mut buf = vec![0u8; CHUNK];
    let mut off = 0u64;
    loop {
        let n = match f.read_at(off, &mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        h.update(&buf[..n]);
        off += n as u64;
    }
    Ok((off, h.finish()))
}

fn verified_set(set: &Mutex<BTreeSet<BlobId>>) -> MutexGuard<'_, BTreeSet<BlobId>> {
    set.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Reads a blob.
///
/// The bytes are checked against the blob's SHA-256 when they are read
/// sequentially from the start to the end. A mismatch makes the final read
/// fail with `ErrorKind::InvalidData`. A seek away from the hashed position
/// stops the check; use [`BlobReader::read_to_end_verified`] for a checked
/// whole read.
pub struct BlobReader<I: Io> {
    file: I::File,
    id: BlobId,
    size: u64,
    pos: u64,
    hashed: u64,
    hasher: Option<Hasher>,
    at_path: bool,
    verified: Arc<Mutex<BTreeSet<BlobId>>>,
}

impl<I: Io> fmt::Debug for BlobReader<I> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BlobReader")
            .field("id", &self.id)
            .field("size", &self.size)
            .field("pos", &self.pos)
            .finish_non_exhaustive()
    }
}

impl<I: Io> BlobReader<I> {
    /// The blob being read.
    pub fn id(&self) -> &BlobId {
        &self.id
    }

    /// The blob's size in bytes, as found when it was opened.
    pub fn size(&self) -> u64 {
        self.size
    }

    /// Reads the whole blob and checks its SHA-256.
    pub fn read_to_end_verified(mut self) -> Result<Vec<u8>, ReadError> {
        let bytes = self.file.read_range(0, self.size)?;
        let found = Sha256::of(&bytes);
        if found != self.id.hash {
            return Err(ReadError::Corrupt {
                expected: self.id.hash,
                found,
            });
        }
        if self.at_path {
            verified_set(&self.verified).insert(self.id.clone());
        }
        Ok(bytes)
    }
}

impl<I: Io> Read for BlobReader<I> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let n = self.file.read_at(self.pos, buf)?;
        if let Some(h) = self.hasher.as_mut()
            && self.pos == self.hashed
        {
            h.update(&buf[..n]);
            self.hashed += n as u64;
        }
        self.pos += n as u64;
        if n == 0
            && self.pos == self.hashed
            && let Some(h) = self.hasher.take()
        {
            let found = h.finish();
            if found != self.id.hash {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("blob {} is corrupt: its bytes hash to {found}", self.id),
                ));
            }
            if self.at_path {
                verified_set(&self.verified).insert(self.id.clone());
            }
        }
        Ok(n)
    }
}

impl<I: Io> Seek for BlobReader<I> {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        let new = match pos {
            SeekFrom::Start(n) => Some(n),
            SeekFrom::End(d) => self.size.checked_add_signed(d),
            SeekFrom::Current(d) => self.pos.checked_add_signed(d),
        }
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "seek out of range"))?;
        if new != self.hashed {
            self.hasher = None;
        }
        self.pos = new;
        Ok(new)
    }
}

/// Writes a blob whose bytes are not all in memory.
///
/// Bytes go to a temporary in the blob store's folder while they are
/// hashed. [`BlobWriter::finish`] names the blob by its hash. Dropping the
/// writer without finishing removes the temporary.
pub struct BlobWriter<'a, I: Io> {
    store: &'a mut Store<I>,
    file: Option<I::File>,
    temp: RawPath,
    blob_store: BlobStore,
    ext: BlobExt,
    hasher: Hasher,
    len: u64,
}

impl<I: Io> fmt::Debug for BlobWriter<'_, I> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BlobWriter")
            .field("store", &self.blob_store)
            .field("ext", &self.ext)
            .field("written", &self.len)
            .finish_non_exhaustive()
    }
}

impl<I: Io> BlobWriter<'_, I> {
    /// How many bytes have been written so far.
    pub fn written(&self) -> u64 {
        self.len
    }

    /// `fsync`s the bytes and names the blob by its SHA-256.
    ///
    /// If an equal blob is already present, the temporary is removed and
    /// nothing is renamed.
    pub fn finish(mut self) -> Result<BlobId, WriteError> {
        let Some(mut file) = self.file.take() else {
            return Err(WriteError::Io(io::Error::other(
                "the blob writer is already finished",
            )));
        };
        let synced = self.store.fsync_file(&mut file);
        drop(file);
        if let Err(e) = synced {
            let _ = self.store.io.remove_file(&self.temp);
            return Err(e.into());
        }
        let hash = std::mem::take(&mut self.hasher).finish();
        let id = BlobId::new(self.blob_store.clone(), hash, self.ext.clone());
        match self.store.finish_temp_blob(&self.temp, &id, self.len) {
            Ok(()) => Ok(id),
            Err(e) => {
                let _ = self.store.io.remove_file(&self.temp);
                Err(e.into())
            }
        }
    }

    /// Discards the bytes written so far.
    pub fn abort(mut self) {
        if self.file.take().is_some() {
            let _ = self.store.io.remove_file(&self.temp);
        }
    }
}

impl<I: Io> Write for BlobWriter<'_, I> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let f = self
            .file
            .as_mut()
            .ok_or_else(|| io::Error::other("the blob writer is finished"))?;
        f.write_all_at(self.len, buf)?;
        self.hasher.update(buf);
        self.len += buf.len() as u64;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl<I: Io> Drop for BlobWriter<'_, I> {
    fn drop(&mut self) {
        if self.file.take().is_some() {
            let _ = self.store.io.remove_file(&self.temp);
        }
    }
}

impl<I: Io> Store<I> {
    /// Writes a blob at once and returns its id.
    ///
    /// The blob is `fsync`ed and renamed into place without a barrier. It
    /// is listed in the manifest only by a commit; see
    /// [`Commit::add_blob`] and [`Commit::add_pending_blobs`]. A blob that
    /// is already present with equal bytes is not rewritten.
    ///
    /// [`Commit::add_blob`]: crate::Commit::add_blob
    /// [`Commit::add_pending_blobs`]: crate::Commit::add_pending_blobs
    pub fn put_blob(
        &mut self,
        store: &BlobStore,
        ext: &BlobExt,
        bytes: &[u8],
    ) -> Result<BlobId, WriteError> {
        self.check_writable()?;
        let id = BlobId::new(store.clone(), Sha256::of(bytes), ext.clone());
        let path = RawPath::from(id.path());
        if self.blob_present_ok(&id, bytes.len() as u64)? {
            self.adopt_existing(&id)?;
            return Ok(id);
        }
        let temp = self.blob_temp(&path)?;
        match self.write_new_blob(&temp, bytes, &id) {
            Ok(()) => Ok(id),
            Err(e) => {
                let _ = self.io.remove_file(&temp);
                Err(e.into())
            }
        }
    }

    /// Starts a streaming blob write. See [`BlobWriter`].
    pub fn blob_writer(
        &mut self,
        store: &BlobStore,
        ext: &BlobExt,
    ) -> Result<BlobWriter<'_, I>, WriteError> {
        self.check_writable()?;
        let target = raw(store.as_str()).join("incoming");
        let temp = self.blob_temp(&target)?;
        let file = self.io.create_new(&temp)?;
        Ok(BlobWriter {
            store: self,
            file: Some(file),
            temp,
            blob_store: store.clone(),
            ext: ext.clone(),
            hasher: Hasher::new(),
            len: 0,
        })
    }

    /// Opens a blob for reading.
    ///
    /// Where the bytes come from:
    /// - The blob's path, when a file is there and, if the manifest lists
    ///   the blob, has the listed size.
    /// - Otherwise a verified copy in trash, read where it is. Moving it
    ///   back is done by a commit that lists the blob, or by GC.
    ///
    /// The bytes are hashed as they are read; see [`BlobReader`].
    pub fn open_blob(&self, id: &BlobId) -> Result<BlobReader<I>, ReadError> {
        let path = RawPath::from(id.path());
        let listed = self.manifest.blob_size(id);
        let usable = match self.io.metadata(&path)? {
            Some(m) if !m.is_dir => listed.is_none_or(|s| s == m.len),
            _ => false,
        };
        let (src, at_path, check) = if usable {
            (path, true, !self.is_verified(id))
        } else {
            match self.find_trashed_blob(id)? {
                Some((tid, _)) => (trash::item_path(&tid), false, false),
                None => return Err(ReadError::Missing),
            }
        };
        let mut file = self.io.open_read(&src)?;
        let size = file.size()?;
        Ok(BlobReader {
            file,
            id: id.clone(),
            size,
            pos: 0,
            hashed: 0,
            hasher: check.then(Hasher::new),
            at_path,
            verified: Arc::clone(&self.verified_blobs),
        })
    }

    /// Blobs written since open that no commit has listed yet.
    pub fn pending_blobs(&self) -> impl Iterator<Item = &BlobId> {
        self.pending_blobs.iter()
    }

    // ───────────────────────── Internals ─────────────────────────

    /// Records that a blob's bytes at its path hash to its name.
    pub(crate) fn mark_verified(&self, id: &BlobId) {
        verified_set(&self.verified_blobs).insert(id.clone());
    }

    fn is_verified(&self, id: &BlobId) -> bool {
        verified_set(&self.verified_blobs).contains(id)
    }

    /// Whether the blob has already been handed to the drive: this store
    /// wrote it, or a commit listed it.
    fn blob_is_synced(&self, id: &BlobId) -> bool {
        self.pending_blobs.contains(id) || self.manifest.blob_size(id).is_some()
    }

    fn note_pending(&mut self, id: &BlobId) {
        if self.manifest.blob_size(id).is_none() {
            self.pending_blobs.insert(id.clone());
        }
    }

    /// Whether a file with `size` bytes that hash to the blob's name is at
    /// its path.
    fn blob_present_ok(&self, id: &BlobId, size: u64) -> io::Result<bool> {
        let path = RawPath::from(id.path());
        match self.io.metadata(&path)? {
            Some(m) if !m.is_dir && m.len == size => {}
            _ => return Ok(false),
        }
        if self.is_verified(id) {
            return Ok(true);
        }
        let (len, h) = hash_file(&self.io, &path)?;
        let ok = len == size && h == id.hash;
        if ok {
            self.mark_verified(id);
        }
        Ok(ok)
    }

    /// Takes over a blob already present at its path: hands it to the
    /// drive if no one has, and records it as pending.
    fn adopt_existing(&mut self, id: &BlobId) -> io::Result<()> {
        if !self.blob_is_synced(id) {
            self.sync_existing_blob(&RawPath::from(id.path()))?;
        }
        self.note_pending(id);
        Ok(())
    }

    /// `fsync`s an existing file and its folder.
    ///
    /// Falls back to a read handle when the file cannot be opened for
    /// writing, for example because it is read-only.
    pub(crate) fn sync_existing_blob(&mut self, path: &RawPath) -> io::Result<()> {
        let mut f = match self.io.open_write(path) {
            Ok(f) => f,
            Err(e) if is_not_found(&e) => return Err(e),
            Err(_) => self.io.open_read(path)?,
        };
        self.fsync_file(&mut f)?;
        drop(f);
        self.fsync_dir(&path.parent().unwrap_or_default())
    }

    /// Creates the folders above `target`, `fsync`s their parents, and
    /// names a temporary beside `target`.
    ///
    /// The temporary carries the current manifest's generation, so a stray
    /// one never forces a regeneration at the next open.
    fn blob_temp(&mut self, target: &RawPath) -> io::Result<RawPath> {
        for d in self.ensure_parent_dirs(target)? {
            self.fsync_dir(&d)?;
        }
        let g = self.manifest.generation;
        Ok(self.temp_for(target, g))
    }

    fn write_new_blob(&mut self, temp: &RawPath, bytes: &[u8], id: &BlobId) -> io::Result<()> {
        let mut f = self.io.create_new(temp)?;
        f.write_all_at(0, bytes)?;
        self.fsync_file(&mut f)?;
        drop(f);
        self.install_temp_blob(temp, id)
    }

    /// Renames an `fsync`ed temporary to the blob's path and `fsync`s the
    /// folder.
    fn install_temp_blob(&mut self, temp: &RawPath, id: &BlobId) -> io::Result<()> {
        let path = RawPath::from(id.path());
        self.rename_retry(temp, &path)?;
        self.fsync_dir(&path.parent().unwrap_or_default())?;
        self.mark_verified(id);
        self.note_pending(id);
        Ok(())
    }

    /// Finishes a blob whose bytes are in an `fsync`ed temporary. If an
    /// equal blob is already present, the temporary is removed instead.
    fn finish_temp_blob(&mut self, temp: &RawPath, id: &BlobId, size: u64) -> io::Result<()> {
        if self.blob_present_ok(id, size)? {
            let _ = self.io.remove_file(temp);
            return self.adopt_existing(id);
        }
        self.install_temp_blob(temp, id)
    }

    /// Finds the newest trash entry holding this blob whose bytes still
    /// hash to its name.
    ///
    /// GC records trashed blobs with kind `blob` and their path as
    /// `BlobId::path()`.
    pub(crate) fn find_trashed_blob(&self, id: &BlobId) -> io::Result<Option<(TrashId, Origin)>> {
        let entries = match self.io.list(&raw(layout::TRASH)) {
            Ok(e) => e,
            Err(e) if is_not_found(&e) => return Ok(None),
            Err(e) => return Err(e),
        };
        let want = id.path();
        let mut ids: Vec<TrashId> = entries
            .iter()
            .filter(|e| e.meta.is_dir)
            .filter_map(|e| e.name.to_str().and_then(TrashId::parse))
            .collect();
        ids.sort();
        for tid in ids.into_iter().rev() {
            let Ok(Some(bytes)) = read_file_opt(&self.io, &trash::origin_path(&tid)) else {
                continue;
            };
            let Some(origin) = Origin::from_bytes(&bytes) else {
                continue;
            };
            if origin.kind != TrashKind::Blob
                || origin.path != want.as_bytes()
                || origin.sha256 != id.hash
            {
                continue;
            }
            match hash_file(&self.io, &trash::item_path(&tid)) {
                Ok((size, h)) if h == id.hash && size == origin.size => {
                    return Ok(Some((tid, origin)));
                }
                _ => continue,
            }
        }
        Ok(None)
    }
}

#[cfg(all(feature = "real-io", any(unix, windows)))]
impl Store<crate::io::RealIo> {
    /// Copies a file from outside the project in as a blob.
    ///
    /// It uses copy-on-write cloning where the volume supports it (APFS,
    /// btrfs, XFS with reflink), and copies otherwise. It never hard-links:
    /// a user editing the original in place would silently change the
    /// blob.
    pub fn import_blob(
        &mut self,
        store: &BlobStore,
        ext: &BlobExt,
        source: &Path,
    ) -> Result<BlobId, WriteError> {
        self.check_writable()?;
        let target = raw(store.as_str()).join("incoming");
        let temp = self.blob_temp(&target)?;
        let (size, hash) = match self.import_into(&temp, source) {
            Ok(r) => r,
            Err(e) => {
                let _ = self.io.remove_file(&temp);
                return Err(e.into());
            }
        };
        let id = BlobId::new(store.clone(), hash, ext.clone());
        match self.finish_temp_blob(&temp, &id, size) {
            Ok(()) => Ok(id),
            Err(e) => {
                let _ = self.io.remove_file(&temp);
                Err(e.into())
            }
        }
    }

    /// Clones or copies `source` to `temp`, `fsync`s it, and hashes it.
    fn import_into(&mut self, temp: &RawPath, source: &Path) -> io::Result<(u64, Sha256)> {
        if !self.io.clone_from_external(source, temp)? {
            let mut src = std::fs::File::open(source)?;
            let mut dst = self.io.create_new(temp)?;
            let mut buf = vec![0u8; CHUNK];
            let mut off = 0u64;
            loop {
                let n = match src.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => n,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) => return Err(e),
                };
                dst.write_all_at(off, &buf[..n])?;
                off += n as u64;
            }
            self.fsync_file(&mut dst)?;
        }
        hash_file(&self.io, temp)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::{CommitError, Refusal};
    use crate::options::{AppInfo, OpenOptions};
    use crate::sim::SimIo;
    use crate::store::{Commit, CommitOutcome};

    fn rw() -> OpenOptions {
        OpenOptions::read_write(AppInfo::new("test", "1.0"))
    }

    fn audio() -> BlobStore {
        BlobStore::new("audio").unwrap()
    }

    fn wav() -> BlobExt {
        BlobExt::new("wav").unwrap()
    }

    #[test]
    fn put_dedupes_and_lists() {
        let io = SimIo::default();
        let mut s = Store::create(io.clone(), rw()).unwrap();
        let id = s.put_blob(&audio(), &wav(), b"RIFF").unwrap();
        assert_eq!(id.hash, Sha256::of(b"RIFF"));
        assert!(io.raw_exists(&id.path()));
        let m = io.mark();
        assert_eq!(s.put_blob(&audio(), &wav(), b"RIFF").unwrap(), id);
        assert!(
            io.trace_since(m).is_empty(),
            "an equal blob is not rewritten"
        );
        assert_eq!(
            s.pending_blobs().cloned().collect::<Vec<_>>(),
            vec![id.clone()]
        );

        let mut c = Commit::new();
        c.add_pending_blobs(&s);
        s.commit(c).unwrap();
        assert_eq!(s.manifest().blob_size(&id), Some(4));
        assert_eq!(s.pending_blobs().count(), 0);

        let mut c = Commit::new();
        c.unlist_blob(id.clone());
        s.commit(c).unwrap();
        assert_eq!(s.manifest().blob_size(&id), None);
        assert!(
            io.raw_exists(&id.path()),
            "GC removes files, commits do not"
        );
    }

    #[test]
    fn reader_verifies() {
        let io = SimIo::default();
        let mut s = Store::create(io.clone(), rw()).unwrap();
        let id = s.put_blob(&audio(), &wav(), b"sample bytes").unwrap();
        let r = s.open_blob(&id).unwrap();
        assert_eq!(r.size(), 12);
        assert_eq!(r.read_to_end_verified().unwrap(), b"sample bytes");
        drop(s);

        io.raw_corrupt(&id.path(), 0);
        let (s, _) = Store::open(io, rw()).unwrap();
        let mut r = s.open_blob(&id).unwrap();
        let mut buf = Vec::new();
        let e = r.read_to_end(&mut buf).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidData);
        let r = s.open_blob(&id).unwrap();
        assert!(matches!(
            r.read_to_end_verified(),
            Err(ReadError::Corrupt { .. })
        ));
    }

    #[test]
    fn streaming_writer() {
        let io = SimIo::default();
        let mut s = Store::create(io.clone(), rw()).unwrap();
        let mut w = s.blob_writer(&audio(), &wav()).unwrap();
        w.write_all(b"hello ").unwrap();
        w.write_all(b"world").unwrap();
        assert_eq!(w.written(), 11);
        let id = w.finish().unwrap();
        assert_eq!(id.hash, Sha256::of(b"hello world"));
        assert_eq!(io.raw_read(&id.path()).unwrap(), b"hello world");

        let mut w = s.blob_writer(&audio(), &wav()).unwrap();
        w.write_all(b"discard me").unwrap();
        w.abort();
        drop(s.blob_writer(&audio(), &wav()).unwrap());
        assert!(io.raw_files().iter().all(|p| !p.contains(".~tps.")));
    }

    #[test]
    fn add_blob_restores_from_trash_or_refuses() {
        let io = SimIo::default();
        let mut s = Store::create(io.clone(), rw()).unwrap();
        let gone = BlobId::new(audio(), Sha256::of(b"gone"), wav());
        let mut c = Commit::new();
        c.add_blob(gone.clone());
        assert!(matches!(
            s.commit(c.clone()),
            Err(CommitError::Refused(Refusal::BlobMissing(_)))
        ));

        let origin = Origin {
            at_ms: 1,
            kind: TrashKind::Blob,
            path: gone.path().into_bytes(),
            sha256: gone.hash,
            size: 4,
            log: None,
            from_seq: None,
        };
        let entry = ".tapestry/trash/0000000000001-0000000000";
        io.raw_write(&format!("{entry}/origin.json"), &origin.to_bytes());
        io.raw_write(&format!("{entry}/item"), b"gone");
        assert_eq!(
            s.open_blob(&gone).unwrap().read_to_end_verified().unwrap(),
            b"gone",
            "open_blob reads a trashed copy in place"
        );
        match s.commit(c).unwrap() {
            CommitOutcome::Committed { plan, .. } => {
                assert_eq!(plan.blobs_restored, 1);
                assert_eq!(plan.blobs_listed, 1);
            }
            o => panic!("expected a commit, got {o:?}"),
        }
        assert_eq!(io.raw_read(&gone.path()).unwrap(), b"gone");
        assert!(!io.raw_exists(&format!("{entry}/item")));
    }
}
