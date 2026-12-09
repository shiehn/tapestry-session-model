//! Garbage collection and trash.
//!
//! # Candidates
//!
//! A file is a candidate when it lies in one of two kinds of folder:
//!
//! - **A blob store:** any top-level folder whose name is a valid
//!   [`BlobStore`] name and which holds no named file or log of either
//!   manifest. Only files named exactly `<sha256>.<ext>` count.
//! - **A named-file folder:** a folder, other than the project folder
//!   itself, that holds a named file in either manifest. Only its direct
//!   files count.
//!
//! and nothing references it:
//!
//! - neither manifest lists it, and it is not a log;
//! - it is not a blob written since open and not yet listed;
//! - the app's [`References`] do not name it, its path or its hash;
//! - with [`GcOptions::scan_logs_for_hashes`], no log line contains its
//!   hash.
//!
//! Temporaries are never candidates; opening removes them.
//!
//! # Both manifests count
//!
//! The previous manifest is the fallback an open uses when the current one
//! does not verify. Anything it lists must therefore stay where it is.
//!
//! A blob unlisted by a commit is still listed by the previous manifest. It
//! becomes a candidate only after the next commit that changes something
//! replaces the previous manifest. An empty commit writes nothing, so it
//! replaces nothing. The grace period is measured from the file's
//! modification time, so an old blob can be trashed by the first GC after
//! that commit.
//!
//! # One pass
//!
//! 1. **Restore.** Trashed blobs and named files that are referenced again
//!    and missing from their paths are moved back, but only if their bytes
//!    still hash to their recorded SHA-256.
//! 2. **Record.** Each candidate at least the grace period old gets a trash
//!    entry holding its `origin.json`, which is `fsync`ed.
//! 3. **Barrier,** if anything was restored or recorded.
//! 4. **Move.** Each candidate is renamed into its entry.
//! 5. **Clean up.** Trash entries at least the grace period old are deleted.
//!    The byte cap never deletes a younger entry;
//!    [`GcReport::over_cap`] says when trash stays over it.
//!
//! A crash at any point leaves each file either in place, or in trash with
//! its origin record. Neither manifest changes, so the project opens as the
//! same version.

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::sync::PoisonError;
use std::time::{Duration, UNIX_EPOCH};

use super::blobs::hash_file;
use super::{Store, unix_ms};
use crate::error::{GcError, ReadError};
use crate::hash::Sha256;
use crate::io::{Io, IoFile, Meta, RawPath, is_not_found, read_file_opt};
use crate::layout::{self, raw};
use crate::logfmt::find_hashes;
use crate::names::{BlobId, BlobStore, FilePath, META_DIR, TrashId};
use crate::options::GcOptions;
use crate::report::{GcReport, TrashEntry};
use crate::trash::{self, Origin, TrashKind, plan_cleanup};

/// One thing the app's open document references.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ref<'a> {
    /// A blob, by id.
    Blob(&'a BlobId),
    /// A named file, by path.
    File(&'a FilePath),
    /// Any blob or named file whose bytes have this SHA-256.
    Hash(Sha256),
}

/// The app describes what its open document references, so GC keeps it.
///
/// Anything the manifests list is kept anyway; this covers what the open
/// document needs beyond them, such as blobs recorded in uncommitted log
/// records.
pub trait References {
    /// Calls `f` once for each reference.
    fn visit(&self, f: &mut dyn FnMut(Ref<'_>));
}

/// References nothing.
impl References for () {
    fn visit(&self, _f: &mut dyn FnMut(Ref<'_>)) {}
}

/// References each blob in the list.
impl References for Vec<BlobId> {
    fn visit(&self, f: &mut dyn FnMut(Ref<'_>)) {
        for b in self {
            f(Ref::Blob(b));
        }
    }
}

/// References each blob in the set.
impl References for BTreeSet<BlobId> {
    fn visit(&self, f: &mut dyn FnMut(Ref<'_>)) {
        for b in self {
            f(Ref::Blob(b));
        }
    }
}

/// References whatever `T` references.
impl<T: References + ?Sized> References for &T {
    fn visit(&self, f: &mut dyn FnMut(Ref<'_>)) {
        (**self).visit(f);
    }
}

/// Everything GC must keep.
#[derive(Debug, Default)]
struct Keep {
    blobs: BTreeSet<BlobId>,
    /// Named-file and log paths, as raw bytes.
    files: BTreeSet<Vec<u8>>,
    hashes: BTreeSet<Sha256>,
}

impl Keep {
    fn blob(&self, id: &BlobId) -> bool {
        self.blobs.contains(id) || self.hashes.contains(&id.hash)
    }
}

/// A file GC will move to trash.
#[derive(Debug)]
struct Candidate {
    path: RawPath,
    kind: TrashKind,
    blob: Option<BlobId>,
}

fn parent(p: &RawPath) -> RawPath {
    p.parent().unwrap_or_default()
}

/// Parses a trash origin path as a blob path: `<store>/<sha256>.<ext>`.
fn blob_id_of(path: &[u8]) -> Option<BlobId> {
    let s = std::str::from_utf8(path).ok()?;
    let (store, name) = s.split_once('/')?;
    let store = BlobStore::new(store).ok()?;
    BlobId::parse_file_name(&store, name).filter(|id| id.file_name() == name)
}

/// Whether a trash origin path is a valid named-file path.
fn is_file_path(path: &[u8]) -> bool {
    std::str::from_utf8(path).is_ok_and(|s| FilePath::new(s).is_ok())
}

impl<I: Io> Store<I> {
    /// Collects unreferenced files into trash, restores referenced ones,
    /// and cleans up old trash. See the module docs above for the rules.
    ///
    /// Anything either manifest lists is kept. A blob unlisted by a commit
    /// is therefore kept until a later commit that changes something
    /// replaces the previous manifest.
    ///
    /// GC is refused in read-only and recovery mode, on a poisoned store,
    /// and when the folder was moved, is on a refused volume, or is in a
    /// sync folder.
    pub fn gc(&mut self, refs: &dyn References, opts: &GcOptions) -> Result<GcReport, GcError> {
        self.check_writable()?;
        let now = self.now_ms();
        let grace_ms = u64::try_from(opts.grace.as_millis()).unwrap_or(u64::MAX);
        let mut report = GcReport::default();

        let keep = self.collect_keep(refs, opts)?;
        let mut dirs: BTreeSet<RawPath> = BTreeSet::new();
        self.restore_referenced(&keep, &mut dirs, &mut report)?;
        let candidates = self.candidates(&keep, grace_ms, now)?;
        let staged = self.record_candidates(candidates, now)?;

        if !dirs.is_empty() || !staged.is_empty() {
            if !staged.is_empty() {
                dirs.insert(raw(layout::TRASH));
            }
            for d in &dirs {
                self.fsync_dir(d)?;
            }
            self.barrier()?;
        }

        let mut moved: BTreeSet<RawPath> = BTreeSet::new();
        for (tid, c) in staged {
            match self.rename_retry(&c.path, &trash::item_path(&tid)) {
                Ok(()) => {}
                // Removed by someone else since it was listed. The entry
                // keeps only its origin until cleanup deletes it.
                Err(e) if is_not_found(&e) => continue,
                Err(e) => return Err(e.into()),
            }
            moved.insert(trash::entry_dir(&tid));
            moved.insert(parent(&c.path));
            if let Some(id) = &c.blob {
                self.verified_blobs
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .remove(id);
            }
            report.trashed.push(tid);
        }
        for d in &moved {
            self.fsync_dir(d)?;
        }

        self.clean_trash(now, grace_ms, opts.trash_cap_bytes, &mut report)?;
        Ok(report)
    }

    /// Every trash entry that still holds its item, oldest first.
    ///
    /// Works in every mode. Entries whose origin record cannot be read are
    /// left out.
    pub fn trash(&self) -> Result<Vec<TrashEntry>, ReadError> {
        let mut out = Vec::new();
        for (id, o) in self.trash_origins()? {
            if !self
                .io
                .metadata(&trash::item_path(&id))?
                .is_some_and(|m| !m.is_dir)
            {
                continue;
            }
            out.push(TrashEntry {
                id,
                kind: o.kind.as_str().to_owned(),
                origin: o.path,
                size: o.size,
                sha256: o.sha256,
                at: UNIX_EPOCH + Duration::from_millis(o.at_ms),
                log: o.log,
                from_seq: o.from_seq,
            });
        }
        Ok(out)
    }

    // ───────────────────────── Internals ─────────────────────────

    /// Every trash entry with a readable origin record, oldest first.
    fn trash_origins(&self) -> io::Result<Vec<(TrashId, Origin)>> {
        let entries = match self.io.list(&raw(layout::TRASH)) {
            Ok(e) => e,
            Err(e) if is_not_found(&e) => return Ok(Vec::new()),
            Err(e) => return Err(e),
        };
        let mut ids: Vec<TrashId> = entries
            .iter()
            .filter(|e| e.meta.is_dir)
            .filter_map(|e| e.name.to_str().and_then(TrashId::parse))
            .collect();
        ids.sort();
        let mut out = Vec::new();
        for id in ids {
            let Some(bytes) = read_file_opt(&self.io, &trash::origin_path(&id))? else {
                continue;
            };
            if let Some(origin) = Origin::from_bytes(&bytes) {
                out.push((id, origin));
            }
        }
        Ok(out)
    }

    /// Everything GC must keep. Both manifests count: the previous one is
    /// the fallback an open uses when the current one does not verify.
    fn collect_keep(&self, refs: &dyn References, opts: &GcOptions) -> io::Result<Keep> {
        let mut k = Keep::default();
        for m in std::iter::once(&self.manifest).chain(self.previous.as_ref()) {
            k.blobs.extend(m.blobs.keys().cloned());
            k.files
                .extend(m.files.keys().map(|p| p.as_str().as_bytes().to_vec()));
            k.files
                .extend(m.logs.keys().map(|l| l.as_str().as_bytes().to_vec()));
        }
        k.blobs.extend(self.pending_blobs.iter().cloned());
        refs.visit(&mut |r| match r {
            Ref::Blob(b) => {
                k.blobs.insert(b.clone());
            }
            Ref::File(p) => {
                k.files.insert(p.as_str().as_bytes().to_vec());
            }
            Ref::Hash(h) => {
                k.hashes.insert(h);
            }
        });
        if opts.scan_logs_for_hashes {
            for st in self.logs.values() {
                if !st.exists {
                    continue;
                }
                if let Some(bytes) = read_file_opt(&self.io, &st.read_path)? {
                    k.hashes.extend(find_hashes(&bytes));
                }
            }
        }
        Ok(k)
    }

    /// Moves referenced items back from trash, newest entry first. The
    /// folders whose entries changed are added to `dirs`.
    fn restore_referenced(
        &mut self,
        keep: &Keep,
        dirs: &mut BTreeSet<RawPath>,
        report: &mut GcReport,
    ) -> io::Result<()> {
        let mut entries = self.trash_origins()?;
        entries.reverse();
        for (tid, origin) in entries {
            let blob = match origin.kind {
                TrashKind::Blob => match blob_id_of(&origin.path) {
                    Some(id) => Some(id),
                    None => continue,
                },
                TrashKind::File if is_file_path(&origin.path) => None,
                _ => continue,
            };
            let wanted = match &blob {
                Some(id) => keep.blob(id) && id.hash == origin.sha256,
                None => keep.files.contains(&origin.path) || keep.hashes.contains(&origin.sha256),
            };
            if !wanted {
                continue;
            }
            let path = RawPath::new(origin.path.clone());
            if path.starts_with(&raw(META_DIR)) || self.io.metadata(&path)?.is_some() {
                continue;
            }
            let item = trash::item_path(&tid);
            let (size, h) = match hash_file(&self.io, &item) {
                Ok(r) => r,
                Err(e) if is_not_found(&e) => continue,
                Err(e) => return Err(e),
            };
            if h != origin.sha256 || size != origin.size {
                continue;
            }
            dirs.extend(self.ensure_parent_dirs(&path)?);
            self.rename_retry(&item, &path)?;
            dirs.insert(parent(&path));
            dirs.insert(trash::entry_dir(&tid));
            if let Some(id) = blob {
                self.mark_verified(&id);
                report.restored.push(id);
            }
        }
        Ok(())
    }

    /// Lists the unreferenced files at least `grace_ms` old.
    fn candidates(&self, keep: &Keep, grace_ms: u64, now: u64) -> io::Result<Vec<Candidate>> {
        let old_enough = |m: &Meta| {
            let t = unix_ms(m.modified);
            now >= t && now - t >= grace_ms
        };
        let mut tops: BTreeSet<String> = BTreeSet::new();
        let mut folders: BTreeSet<String> = BTreeSet::new();
        for m in std::iter::once(&self.manifest).chain(self.previous.as_ref()) {
            for p in m.files.keys() {
                tops.insert(p.first_component().to_ascii_lowercase());
                if let Some(par) = p.parent() {
                    folders.insert(par.to_owned());
                }
            }
            for l in m.logs.keys() {
                tops.insert(l.as_path().first_component().to_ascii_lowercase());
            }
        }

        let mut out = Vec::new();
        for e in self.io.list(&RawPath::root())? {
            if !e.meta.is_dir {
                continue;
            }
            let Some(name) = e.name.to_str() else {
                continue;
            };
            let Ok(store) = BlobStore::new(name) else {
                continue;
            };
            if tops.contains(&name.to_ascii_lowercase()) {
                continue;
            }
            let dir = raw(name);
            for f in self.io.list(&dir)? {
                if f.meta.is_dir || layout::is_temp(f.name.as_bytes()) || !old_enough(&f.meta) {
                    continue;
                }
                let Some(fname) = f.name.to_str() else {
                    continue;
                };
                let Some(id) =
                    BlobId::parse_file_name(&store, fname).filter(|id| id.file_name() == fname)
                else {
                    continue;
                };
                if keep.blob(&id) {
                    continue;
                }
                out.push(Candidate {
                    path: dir.join(fname),
                    kind: TrashKind::Blob,
                    blob: Some(id),
                });
            }
        }

        for folder in &folders {
            let dir = raw(folder);
            let listed = match self.io.list(&dir) {
                Ok(l) => l,
                Err(e) if is_not_found(&e) => continue,
                Err(e) => return Err(e),
            };
            for f in listed {
                if f.meta.is_dir || layout::is_temp(f.name.as_bytes()) || !old_enough(&f.meta) {
                    continue;
                }
                let path = dir.join_bytes(f.name.as_bytes());
                if keep.files.contains(path.as_bytes()) {
                    continue;
                }
                if !keep.hashes.is_empty() {
                    match hash_file(&self.io, &path) {
                        Ok((_, h)) if keep.hashes.contains(&h) => continue,
                        Ok(_) => {}
                        Err(e) if is_not_found(&e) => continue,
                        Err(e) => return Err(e),
                    }
                }
                out.push(Candidate {
                    path,
                    kind: TrashKind::File,
                    blob: None,
                });
            }
        }
        Ok(out)
    }

    /// Makes a trash folder named for `now`.
    fn new_trash_dir(&mut self, now: u64) -> io::Result<TrashId> {
        let mut tries = 0u32;
        loop {
            let id = TrashId::new(now, self.trash_counter);
            self.trash_counter = self.trash_counter.wrapping_add(1);
            match self.io.create_dir(&trash::entry_dir(&id)) {
                Ok(()) => return Ok(id),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists && tries < 1000 => tries += 1,
                Err(e) => return Err(e),
            }
        }
    }

    /// Gives each candidate a trash entry holding its `fsync`ed origin
    /// record. The items are moved in after the barrier.
    fn record_candidates(
        &mut self,
        candidates: Vec<Candidate>,
        now: u64,
    ) -> io::Result<Vec<(TrashId, Candidate)>> {
        let mut staged = Vec::new();
        for c in candidates {
            let (size, sha256) = match hash_file(&self.io, &c.path) {
                Ok(r) => r,
                Err(e) if is_not_found(&e) => continue,
                Err(e) => return Err(e),
            };
            let origin = Origin {
                at_ms: now,
                kind: c.kind,
                path: c.path.as_bytes().to_vec(),
                sha256,
                size,
                log: None,
                from_seq: None,
            };
            let tid = self.new_trash_dir(now)?;
            let mut f = self.io.create_new(&trash::origin_path(&tid))?;
            f.write_all_at(0, &origin.to_bytes())?;
            self.fsync_file(&mut f)?;
            drop(f);
            self.fsync_dir(&trash::entry_dir(&tid))?;
            staged.push((tid, c));
        }
        Ok(staged)
    }

    /// Deletes old trash entries and reports the bytes left.
    fn clean_trash(
        &mut self,
        now: u64,
        grace_ms: u64,
        cap: u64,
        report: &mut GcReport,
    ) -> io::Result<()> {
        let trash_dir = raw(layout::TRASH);
        let listed = match self.io.list(&trash_dir) {
            Ok(l) => l,
            Err(e) if is_not_found(&e) => return Ok(()),
            Err(e) => return Err(e),
        };
        let mut entries: Vec<(TrashId, u64)> = Vec::new();
        for e in listed {
            if !e.meta.is_dir {
                continue;
            }
            let Some(tid) = e.name.to_str().and_then(TrashId::parse) else {
                continue;
            };
            // Entries without an item (restored, or interrupted) count as
            // empty.
            let size = self
                .io
                .metadata(&trash::item_path(&tid))?
                .filter(|m| !m.is_dir)
                .map_or(0, |m| m.len);
            entries.push((tid, size));
        }
        let plan = plan_cleanup(&entries, now, grace_ms, cap);
        let mut deleted = 0usize;
        for tid in &plan.delete {
            if self.delete_trash_entry(tid)? {
                deleted += 1;
            }
        }
        if deleted > 0 {
            self.fsync_dir(&trash_dir)?;
        }
        report.deleted = deleted;
        report.trash_bytes = plan.kept_bytes;
        report.over_cap = plan.over_cap;
        Ok(())
    }

    /// Deletes one trash entry: its item first, its origin last, then the
    /// folder. Returns whether the folder is gone.
    fn delete_trash_entry(&self, tid: &TrashId) -> io::Result<bool> {
        let dir = trash::entry_dir(tid);
        let mut children: BTreeMap<RawPath, bool> = BTreeMap::new();
        match self.io.list(&dir) {
            Ok(list) => {
                for e in list {
                    children.insert(e.name, e.meta.is_dir);
                }
            }
            Err(e) if is_not_found(&e) => return Ok(true),
            Err(e) => return Err(e),
        }
        // "item" sorts before "origin.json".
        for (name, is_dir) in &children {
            if *is_dir {
                continue;
            }
            match self.io.remove_file(&dir.join_bytes(name.as_bytes())) {
                Ok(()) => {}
                Err(e) if is_not_found(&e) => {}
                Err(e) => return Err(e),
            }
        }
        match self.io.remove_dir(&dir) {
            Ok(()) => Ok(true),
            Err(e) if is_not_found(&e) => Ok(true),
            Err(e) if e.kind() == io::ErrorKind::DirectoryNotEmpty => Ok(false),
            Err(e) => Err(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::names::BlobExt;
    use crate::options::{AppInfo, OpenOptions};
    use crate::sim::SimIo;
    use crate::store::Commit;

    const DAY_PLUS: u64 = 25 * 3600 * 1000;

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
    fn trash_restore_and_cleanup() {
        let io = SimIo::default();
        let mut s = Store::create(io.clone(), rw()).unwrap();
        let orphan = s.put_blob(&audio(), &wav(), b"orphan").unwrap();
        let listed = s.put_blob(&audio(), &wav(), b"listed").unwrap();
        let mut c = Commit::new();
        c.add_blob(listed.clone());
        s.commit(c).unwrap();
        let r = s.gc(&(), &GcOptions::default()).unwrap();
        assert!(r.trashed.is_empty(), "pending blobs are kept");
        s.close().unwrap();

        io.advance_clock(DAY_PLUS);
        let (mut s, _) = Store::open(io.clone(), rw()).unwrap();
        let r = s.gc(&(), &GcOptions::default()).unwrap();
        assert_eq!(r.trashed.len(), 1);
        assert!(!io.raw_exists(&orphan.path()));
        assert!(io.raw_exists(&listed.path()), "listed blobs stay");
        let entries = s.trash().unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].kind, "blob");
        assert_eq!(entries[0].origin, orphan.path().into_bytes());

        let refs = vec![orphan.clone()];
        let r = s.gc(&refs, &GcOptions::default()).unwrap();
        assert_eq!(r.restored, vec![orphan.clone()]);
        assert_eq!(io.raw_read(&orphan.path()), Some(b"orphan".to_vec()));
        assert!(
            s.trash().unwrap().is_empty(),
            "a restored entry has no item"
        );

        io.advance_clock(DAY_PLUS);
        let r = s.gc(&refs, &GcOptions::default()).unwrap();
        assert_eq!(r.deleted, 1);
        assert!(r.trashed.is_empty());
        assert!(!r.over_cap);
    }

    #[test]
    fn an_unlisted_blob_is_kept_while_the_previous_manifest_lists_it() {
        let io = SimIo::default();
        let mut s = Store::create(io.clone(), rw()).unwrap();
        let id = s.put_blob(&audio(), &wav(), b"take").unwrap();
        let mut c = Commit::new();
        c.add_blob(id.clone());
        s.commit(c).unwrap();
        let mut c = Commit::new();
        c.unlist_blob(id.clone());
        s.commit(c).unwrap();
        s.close().unwrap();

        io.advance_clock(DAY_PLUS);
        let (mut s, _) = Store::open(io.clone(), rw()).unwrap();
        let r = s.gc(&(), &GcOptions::default()).unwrap();
        assert!(r.trashed.is_empty(), "the previous manifest lists it");
        assert!(io.raw_exists(&id.path()));

        let mut c = Commit::new();
        c.write_file(FilePath::new("session.json").unwrap(), b"s".to_vec());
        s.commit(c).unwrap();
        s.close().unwrap();

        let (mut s, _) = Store::open(io.clone(), rw()).unwrap();
        let r = s.gc(&(), &GcOptions::default()).unwrap();
        assert_eq!(r.trashed.len(), 1, "no manifest lists it any more");
        assert!(!io.raw_exists(&id.path()));
    }

    #[test]
    fn corrupt_trash_copy_is_not_restored() {
        let io = SimIo::default();
        let mut s = Store::create(io.clone(), rw()).unwrap();
        let id = s.put_blob(&audio(), &wav(), b"bytes").unwrap();
        s.close().unwrap();
        io.advance_clock(DAY_PLUS);
        let (mut s, _) = Store::open(io.clone(), rw()).unwrap();
        let r = s.gc(&(), &GcOptions::default()).unwrap();
        let tid = r.trashed[0].clone();
        io.raw_corrupt(trash::item_path(&tid).to_str().unwrap(), 0);
        let r = s.gc(&vec![id.clone()], &GcOptions::default()).unwrap();
        assert!(r.restored.is_empty());
        assert!(!io.raw_exists(&id.path()));
    }

    #[test]
    fn gc_refused_read_only() {
        let io = SimIo::default();
        drop(Store::create(io.clone(), rw()).unwrap());
        let (mut s, _) = Store::open(io, OpenOptions::read_only(AppInfo::new("t", "1"))).unwrap();
        assert!(matches!(
            s.gc(&(), &GcOptions::default()),
            Err(GcError::Refused(crate::error::Refusal::ReadOnly))
        ));
    }
}
