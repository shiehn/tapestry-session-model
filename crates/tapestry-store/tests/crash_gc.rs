//! Crash tests over garbage collection. At every crash point each file is
//! in place, or in trash with its origin record. Neither manifest changes,
//! so the project opens as the same version.

mod common;

use common::*;
use tapestry_store::sim::SimIo;
use tapestry_store::{BlobId, GcOptions, Store};

struct GcBase {
    io: SimIo,
    /// Unlisted, older than the grace period: GC trashes it.
    orphan: BlobId,
    /// In trash, referenced again: GC restores it.
    comes_back: BlobId,
}

/// Builds the GC base project:
/// - a listed blob and `clips/keep.json`, both listed;
/// - one blob already in trash;
/// - an unlisted blob and `clips/stray.json`, both older than the grace
///   period.
fn gc_base() -> GcBase {
    let io = SimIo::default();
    let mut s = create(&io);
    let listed = s.put_blob(&audio(), &wav(), b"listed").unwrap();
    let comes_back = s.put_blob(&audio(), &wav(), b"comes back").unwrap();
    commit(&mut s, |c| {
        c.write_file(fp("clips/keep.json"), b"keep".to_vec())
            .add_blob(listed.clone());
    });
    s.close().unwrap();

    io.advance_clock(DAY_PLUS_MS);
    let mut s = open(&io);
    let r = s.gc(&(), &GcOptions::default()).unwrap();
    assert_eq!(r.trashed.len(), 1, "only the unlisted blob is old enough");
    let orphan = s.put_blob(&audio(), &wav(), b"orphan").unwrap();
    s.close().unwrap();
    io.raw_write("clips/stray.json", b"stray");

    io.advance_clock(DAY_PLUS_MS);
    GcBase {
        io,
        orphan,
        comes_back,
    }
}

fn trash_readable(s: &Store<SimIo>) -> Result<(), String> {
    s.trash().map(|_| ()).map_err(|e| format!("trash: {e}"))
}

#[test]
fn gc_moves_and_restores_without_losing_a_file() {
    let b = gc_base();
    let refs: Vec<BlobId> = vec![b.comes_back.clone()];
    let watched: Vec<(String, Vec<u8>)> = vec![
        (b.orphan.path(), b"orphan".to_vec()),
        ("clips/stray.json".to_owned(), b"stray".to_vec()),
        (b.comes_back.path(), b"comes back".to_vec()),
    ];
    let run = |io: &SimIo| {
        let mut s = open(io);
        io.settle();
        s.gc(&refs, &GcOptions::default()).unwrap();
    };
    let raw = |state: &SimIo| -> Result<(), String> {
        for (path, bytes) in &watched {
            if !kept_somewhere(state, path, bytes) {
                return Err(format!("{path} is neither in place nor in trash"));
            }
        }
        Ok(())
    };
    let checked = crash_check_with(&b.io, sampled_policy(), &run, &raw, &trash_readable);
    assert_eq!(checked.old, checked.new, "GC never changes the manifest");

    let after = b.io.fork();
    let mut s = open(&after);
    let r = s.gc(&refs, &GcOptions::default()).unwrap();
    assert_eq!(r.trashed.len(), 2);
    assert_eq!(r.restored, vec![b.comes_back.clone()]);
    assert_eq!(r.deleted, 1, "the restored entry is past its grace period");
    assert!(!r.over_cap);
    assert!(!after.raw_exists(&b.orphan.path()));
    assert!(!after.raw_exists("clips/stray.json"));
    assert_eq!(
        after.raw_read(&b.comes_back.path()),
        Some(b"comes back".to_vec())
    );
    assert_eq!(after.raw_read("clips/keep.json"), Some(b"keep".to_vec()));
}

#[test]
fn a_crash_during_trash_cleanup_leaves_a_readable_trash() {
    let io = SimIo::default();
    let mut s = create(&io);
    s.put_blob(&audio(), &wav(), b"gone soon").unwrap();
    s.close().unwrap();
    io.advance_clock(DAY_PLUS_MS);
    let mut s = open(&io);
    assert_eq!(s.gc(&(), &GcOptions::default()).unwrap().trashed.len(), 1);
    s.close().unwrap();
    io.advance_clock(DAY_PLUS_MS);

    let run = |io: &SimIo| {
        let mut s = open(io);
        io.settle();
        s.gc(&(), &GcOptions::default()).unwrap();
    };
    let checked = crash_check_with(&io, sampled_policy(), &run, &no_raw_check, &trash_readable);
    assert_eq!(checked.old, checked.new);

    let after = io.fork();
    let mut s = open(&after);
    let r = s.gc(&(), &GcOptions::default()).unwrap();
    assert_eq!(r.deleted, 1);
    assert_eq!(r.trash_bytes, 0);
    assert!(s.trash().unwrap().is_empty());
}
