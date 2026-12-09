//! Tests for the review answers that change behaviour:
//! - 6: missing media never means recovery mode.
//! - 11: the trash cap never deletes a young entry.
//! - 13: set-aside numbers are used again.
//! - 14: logs and files are removed and created by commits.
//! - 17: the app supplies references.
//!
//! Also tested:
//! - 5: a broken line between the two prefixes is cut, and the lost
//!   records are reported.
//! - 12: blobs are listed and unlisted explicitly.

mod common;

use std::io::Read;

use common::*;
use tapestry_store::sim::SimIo;
use tapestry_store::{
    AppendError, BlobId, FilePath, GcOptions, LogCut, ManifestChoice, Mode, ReadError, Ref,
    References, Refusal, Seq, Sha256, Store,
};

const LOG: &str = "logs/edits.log";

#[test]
fn answer_6_missing_media_is_reported_and_never_means_recovery() {
    let io = SimIo::default();
    let mut s = create(&io);
    let gone = s.put_blob(&audio(), &wav(), b"recording").unwrap();
    let short = s
        .put_blob(&audio(), &wav(), b"sample, full length")
        .unwrap();
    let rotted = s.put_blob(&audio(), &wav(), b"fine").unwrap();
    commit(&mut s, |c| {
        c.write_file(fp("session.json"), b"S".to_vec())
            .add_blob(gone.clone())
            .add_blob(short.clone())
            .add_blob(rotted.clone());
    });
    s.close().unwrap();

    assert!(io.raw_remove(&gone.path()));
    io.raw_write(&short.path(), b"sample");
    assert!(io.raw_corrupt(&rotted.path(), 0));

    let (mut s, r) = Store::open(io.clone(), rw()).unwrap();
    assert_eq!(s.mode(), Mode::ReadWrite);
    assert_eq!(r.used, Some(ManifestChoice::Current));
    let mut missing = r.missing_media.clone();
    missing.sort();
    let mut expected = vec![gone.clone(), short.clone()];
    expected.sort();
    assert_eq!(
        missing, expected,
        "same-size rot is found on read, not at open"
    );

    assert!(matches!(s.open_blob(&gone), Err(ReadError::Missing)));
    match s.open_blob(&rotted) {
        Err(ReadError::Corrupt { .. }) => {}
        Ok(mut reader) => {
            let mut buf = Vec::new();
            assert!(
                reader.read_to_end(&mut buf).is_err(),
                "a hash mismatch is an error"
            );
        }
        Err(e) => panic!("open_blob: {e}"),
    }

    // Still writable, and the manifest still lists the media, so it can
    // come back.
    commit(&mut s, |c| {
        c.write_file(fp("session.json"), b"S2".to_vec());
    });
    assert_eq!(s.manifest().blob_size(&gone), Some(9));
    assert_eq!(s.put_blob(&audio(), &wav(), b"recording").unwrap(), gone);
    s.close().unwrap();

    let (_s, r) = Store::open(io.clone(), rw()).unwrap();
    assert_eq!(r.missing_media, vec![short]);
}

#[test]
fn answer_11_the_trash_cap_never_deletes_a_young_entry() {
    let io = SimIo::default();
    let mut s = create(&io);
    s.put_blob(&audio(), &wav(), b"small").unwrap();
    s.close().unwrap();
    let opts = GcOptions {
        trash_cap_bytes: 64,
        ..GcOptions::default()
    };

    io.advance_clock(DAY_PLUS_MS);
    let mut s = open(&io);
    let r = s.gc(&(), &opts).unwrap();
    assert_eq!(r.trashed.len(), 1);
    assert!(!r.over_cap);
    s.put_blob(&audio(), &wav(), &[7u8; 1000]).unwrap();
    s.close().unwrap();

    io.advance_clock(DAY_PLUS_MS);
    let mut s = open(&io);
    let r = s.gc(&(), &opts).unwrap();
    assert_eq!(r.trashed.len(), 1, "the big blob is old enough to trash");
    assert_eq!(r.deleted, 1, "only the entry past its grace period");
    assert!(r.over_cap, "a young 1000-byte entry over a 64-byte cap");
    assert!(r.trash_bytes >= 1000);

    let r = s.gc(&(), &opts).unwrap();
    assert_eq!(r.deleted, 0, "the cap alone never deletes");
    assert!(r.over_cap);
    let entries = s.trash().unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].size, 1000);
    s.close().unwrap();

    io.advance_clock(DAY_PLUS_MS);
    let mut s = open(&io);
    let r = s.gc(&(), &opts).unwrap();
    assert_eq!(r.deleted, 1);
    assert!(!r.over_cap);
    assert_eq!(r.trash_bytes, 0);
}

#[test]
fn answer_13_set_aside_numbers_are_used_again() {
    let io = SimIo::default();
    let mut s = create(&io);
    let log = ln(LOG);
    commit(&mut s, |c| {
        c.create_log(log.clone());
    });
    for i in 1..=5 {
        s.append(&log, format!("old{i}").as_bytes()).unwrap();
    }
    commit(&mut s, |c| {
        c.commit_log(log.clone(), Seq(2));
    });

    let id = s.set_aside(&log, Seq(4)).unwrap();
    assert_eq!(s.last_appended(&log), Some(Seq(3)));
    assert_eq!(s.append(&log, b"new4").unwrap(), Seq(4));
    commit(&mut s, |c| {
        c.commit_log(log.clone(), Seq(4));
    });
    s.close().unwrap();

    let s = open(&io);
    assert_eq!(
        committed_records(&s, &log).unwrap(),
        vec![
            (1, b"old1".to_vec()),
            (2, b"old2".to_vec()),
            (3, b"old3".to_vec()),
            (4, b"new4".to_vec()),
        ]
    );
    let entry = s.trash().unwrap().into_iter().find(|e| e.id == id).unwrap();
    assert_eq!(entry.kind, "log-tail");
    assert_eq!(entry.from_seq, Some(Seq(4)));
    let kept = trash_items(&io).into_iter().any(|(dir, bytes)| {
        dir == id.as_str()
            && bytes.windows(4).any(|w| w == b"old4")
            && bytes.windows(4).any(|w| w == b"old5")
    });
    assert!(kept, "the set-aside lines are in trash");
}

#[test]
fn answer_14_logs_and_files_are_removed_and_created_by_commits() {
    let io = SimIo::default();
    let mut s = create(&io);
    let a = ln("logs/a.log");
    let b = ln("logs/b.log");
    let c_log = ln("logs/c.log");
    commit(&mut s, |c| {
        c.create_log(a.clone())
            .create_log(b.clone())
            .write_file(fp("notes.txt"), b"notes".to_vec());
    });
    for i in 1..=2 {
        s.append(&a, format!("rec{i}").as_bytes()).unwrap();
    }
    commit(&mut s, |c| {
        c.commit_log(a.clone(), Seq(2));
    });

    commit(&mut s, |c| {
        c.remove_log(a.clone())
            .remove_file(fp("notes.txt"))
            .create_log(c_log.clone());
    });
    let check = |s: &Store<SimIo>| {
        assert!(s.manifest().log(&a).is_none());
        assert_eq!(s.manifest().log(&c_log).map(|p| p.count()), Some(0));
        assert!(s.manifest().file(&fp("notes.txt")).is_none());
        assert!(matches!(
            s.read_file(&fp("notes.txt")),
            Err(ReadError::Missing)
        ));
        let names: Vec<&str> = s.log_names().map(|l| l.as_str()).collect();
        assert_eq!(names, vec!["logs/b.log", "logs/c.log"]);
    };
    check(&s);
    assert!(matches!(
        s.append(&a, b"x"),
        Err(AppendError::Refused(Refusal::UnknownLog(_)))
    ));
    let mut again = s.begin();
    again.remove_log(a.clone());
    assert!(matches!(s.validate(&again), Err(Refusal::UnknownLog(_))));
    let mut again = s.begin();
    again.remove_file(fp("notes.txt"));
    assert!(matches!(s.validate(&again), Err(Refusal::UnknownFile(_))));
    s.close().unwrap();

    check(&open(&io));
}

/// What the app's open document references.
struct AppRefs {
    blobs: Vec<BlobId>,
    files: Vec<FilePath>,
    hashes: Vec<Sha256>,
}

impl References for AppRefs {
    fn visit(&self, f: &mut dyn FnMut(Ref<'_>)) {
        for b in &self.blobs {
            f(Ref::Blob(b));
        }
        for p in &self.files {
            f(Ref::File(p));
        }
        for h in &self.hashes {
            f(Ref::Hash(*h));
        }
    }
}

#[test]
fn answer_17_the_app_supplies_references_and_log_scanning_is_opt_in() {
    let io = SimIo::default();
    let mut s = create(&io);
    let log = ln(LOG);
    let by_blob = s.put_blob(&audio(), &wav(), b"kept by Ref::Blob").unwrap();
    let by_hash = s.put_blob(&audio(), &wav(), b"kept by Ref::Hash").unwrap();
    let in_log = s
        .put_blob(&audio(), &wav(), b"named only in a log")
        .unwrap();
    let dropped = s.put_blob(&audio(), &wav(), b"unreferenced").unwrap();
    commit(&mut s, |c| {
        c.create_log(log.clone())
            .write_file(fp("clips/listed.json"), b"listed".to_vec());
    });
    s.append(&log, format!("{{\"blob\":\"{}\"}}", in_log.hash).as_bytes())
        .unwrap();
    commit(&mut s, |c| {
        c.commit_log(log.clone(), Seq(1));
    });
    s.close().unwrap();
    io.raw_write("clips/kept.json", b"kept");
    io.raw_write("clips/dropped.json", b"dropped");
    io.advance_clock(DAY_PLUS_MS);

    let refs = AppRefs {
        blobs: vec![by_blob.clone()],
        files: vec![fp("clips/kept.json")],
        hashes: vec![by_hash.hash],
    };
    let scanning = io.fork();

    let mut s = open(&io);
    let r = s.gc(&refs, &GcOptions::default()).unwrap();
    assert_eq!(r.trashed.len(), 3, "{r:?}");
    for kept in [by_blob.path(), by_hash.path(), "clips/kept.json".to_owned()] {
        assert!(io.raw_exists(&kept), "{kept} was referenced");
    }
    for gone in [
        in_log.path(),
        dropped.path(),
        "clips/dropped.json".to_owned(),
    ] {
        assert!(!io.raw_exists(&gone), "{gone} was not referenced");
    }
    assert!(io.raw_exists("clips/listed.json"));

    let mut s = open(&scanning);
    let opts = GcOptions {
        scan_logs_for_hashes: true,
        ..GcOptions::default()
    };
    let r = s.gc(&refs, &opts).unwrap();
    assert_eq!(r.trashed.len(), 2, "{r:?}");
    assert!(scanning.raw_exists(&in_log.path()), "the log line names it");
    assert!(!scanning.raw_exists(&dropped.path()));
}

#[test]
fn answer_5_a_broken_line_between_the_prefixes_is_cut_and_reported() {
    let io = SimIo::default();
    let mut s = create(&io);
    let log = ln(LOG);
    commit(&mut s, |c| {
        c.create_log(log.clone());
    });
    for i in 1..=3 {
        s.append(&log, format!("rec{i}").as_bytes()).unwrap();
    }
    // The current manifest commits 1 and 2. The previous one commits
    // nothing.
    commit(&mut s, |c| {
        c.commit_log(log.clone(), Seq(2));
    });
    s.close().unwrap();
    for p in io.raw_files() {
        if p.starts_with(".tapestry/journal/l/") {
            let _ = io.raw_remove(&p);
        }
    }
    assert!(io.raw_corrupt(LOG, 2));

    let (mut s, r) = Store::open(io.clone(), rw()).unwrap();
    assert_eq!(s.mode(), Mode::ReadWrite, "cut and stay writable");
    assert_eq!(r.used, Some(ManifestChoice::Previous));
    assert!(
        matches!(
            r.log_cuts.as_slice(),
            [LogCut::Broken {
                at: Seq(1),
                lost_committed: Some((Seq(1), Seq(2))),
                ..
            }]
        ),
        "{:?}",
        r.log_cuts
    );
    assert!(
        s.trash()
            .unwrap()
            .iter()
            .any(|e| e.kind == "log-tail" && e.from_seq == Some(Seq(1)))
    );
    assert_eq!(s.last_committed(&log), None);
    assert_eq!(s.append(&log, b"again").unwrap(), Seq(1));
}

/// Unlisting takes the blob out of the current manifest only. The previous
/// manifest is the fallback an open uses, so GC keeps what it lists. The
/// blob becomes a candidate once the next commit that changes something
/// replaces the previous manifest.
#[test]
fn answer_12_blobs_are_listed_and_unlisted_explicitly() {
    let io = SimIo::default();
    let mut s = create(&io);
    let id = s.put_blob(&audio(), &wav(), b"take").unwrap();
    assert_eq!(
        s.pending_blobs().cloned().collect::<Vec<_>>(),
        vec![id.clone()]
    );
    assert_eq!(s.manifest().blob_size(&id), None, "put does not list");

    let mut c = s.begin();
    c.add_pending_blobs(&s);
    s.commit(c).unwrap();
    assert_eq!(s.manifest().blob_size(&id), Some(4));
    assert_eq!(s.pending_blobs().count(), 0);

    commit(&mut s, |c| {
        c.unlist_blob(id.clone());
    });
    assert_eq!(s.manifest().blob_size(&id), None);
    assert!(io.raw_exists(&id.path()), "unlisting deletes nothing");
    s.close().unwrap();

    // The previous manifest still lists the blob, so GC keeps it.
    io.advance_clock(DAY_PLUS_MS);
    let mut s = open(&io);
    let r = s.gc(&(), &GcOptions::default()).unwrap();
    assert!(
        r.trashed.is_empty(),
        "the previous manifest still lists the blob: {r:?}"
    );
    assert!(io.raw_exists(&id.path()));

    // One more commit that changes something replaces the previous
    // manifest; now no manifest lists the blob.
    commit(&mut s, |c| {
        c.write_file(fp("session.json"), b"S".to_vec());
    });
    s.close().unwrap();

    let mut s = open(&io);
    let r = s.gc(&(), &GcOptions::default()).unwrap();
    assert_eq!(r.trashed.len(), 1, "{r:?}");
    assert!(!io.raw_exists(&id.path()));
}
