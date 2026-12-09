//! Refusals. Each refused operation writes nothing and says why. Refused is
//! a different error from failed (see `failure.rs`). A commit that changes
//! nothing writes nothing.

mod common;

use std::collections::BTreeMap;
use std::io::Read;

use common::*;
use tapestry_store::io::{SyncMarker, VolumeInfo};
use tapestry_store::sim::{SimConfig, SimIo};
use tapestry_store::{
    AppendError, BlobId, Commit, CommitError, CommitOutcome, GcError, GcOptions, LogOpError, Mode,
    NameError, OpenError, Refusal, Seq, Sha256, Store, WriteError,
};

const LOG: &str = "logs/edits.log";
const LOCK: &str = ".tapestry/lock";

/// Every file in the folder and its bytes, except the lock file, which
/// opens and closes rewrite.
fn image(io: &SimIo) -> BTreeMap<String, Vec<u8>> {
    io.raw_files()
        .into_iter()
        .filter(|p| p.as_str() != LOCK)
        .filter_map(|p| io.raw_read(&p).map(|b| (p, b)))
        .collect()
}

/// The base project:
/// - `session.json` and `clips/a.json`;
/// - a listed blob in `audio`;
/// - a log with records 1 to 6, committed through 4.
fn project() -> (SimIo, BlobId) {
    let io = SimIo::default();
    let mut s = create(&io);
    let log = ln(LOG);
    let id = s.put_blob(&audio(), &wav(), b"RIFF").unwrap();
    commit(&mut s, |c| {
        c.write_file(fp("session.json"), b"S1".to_vec())
            .write_file(fp("clips/a.json"), b"A".to_vec())
            .add_blob(id.clone())
            .create_log(log.clone());
    });
    for i in 1..=6 {
        s.append(&log, format!("rec{i}").as_bytes()).unwrap();
    }
    commit(&mut s, |c| {
        c.commit_log(log.clone(), Seq(4));
    });
    s.close().unwrap();
    (io, id)
}

/// Checks that `validate` and `commit` both refuse `c` for the expected
/// reason, and that nothing at all was written.
fn assert_refused(
    io: &SimIo,
    s: &mut Store<SimIo>,
    c: Commit,
    what: &str,
    expect: impl Fn(&Refusal) -> bool,
) {
    let before = image(io);
    let mark = io.mark();
    match s.validate(&c) {
        Err(r) if expect(&r) => {}
        other => panic!("{what}: validate gave {other:?}"),
    }
    match s.commit(c) {
        Err(CommitError::Refused(r)) if expect(&r) => {}
        other => panic!("{what}: commit gave {other:?}"),
    }
    let trace = io.trace_since(mark);
    assert!(trace.is_empty(), "{what}: a refused commit wrote {trace:?}");
    assert_eq!(image(io), before, "{what}: the folder changed");
    assert!(
        !s.is_poisoned(),
        "{what}: a refusal must not poison the store"
    );
}

#[test]
fn a_commit_that_changes_nothing_writes_nothing() {
    let (io, id) = project();
    let mut s = open(&io);
    io.settle();
    let before = image(&io);
    let mark = io.mark();
    let generation = s.generation();

    assert!(matches!(
        s.commit(Commit::new()),
        Ok(CommitOutcome::Unchanged)
    ));

    // Identical bytes, a log committed through its current end, and a blob
    // already listed are not changes either.
    let mut c = s.begin();
    c.write_file(fp("session.json"), b"S1".to_vec())
        .commit_log(ln(LOG), Seq(4))
        .add_blob(id);
    assert!(matches!(s.commit(c), Ok(CommitOutcome::Unchanged)));

    assert!(io.trace_since(mark).is_empty());
    assert_eq!(image(&io), before);
    assert_eq!(s.generation(), generation);
}

#[test]
fn invalid_log_sequence_numbers_are_refused() {
    let (io, _) = project();
    let mut s = open(&io);
    let log = ln(LOG);

    let mut c = s.begin();
    c.commit_log(log.clone(), Seq(7));
    assert_refused(&io, &mut s, c, "past the last append", |r| {
        matches!(
            r,
            Refusal::LogSeq {
                requested: Seq(7),
                committed: Some(Seq(4)),
                appended: Some(Seq(6)),
                ..
            }
        )
    });

    let mut c = s.begin();
    c.commit_log(log.clone(), Seq(3));
    assert_refused(&io, &mut s, c, "behind the committed prefix", |r| {
        matches!(
            r,
            Refusal::LogSeq {
                requested: Seq(3),
                ..
            }
        )
    });

    let mut c = s.begin();
    c.commit_log(ln("logs/none.log"), Seq(1));
    assert_refused(&io, &mut s, c, "an unknown log", |r| {
        matches!(r, Refusal::UnknownLog(_))
    });
}

#[test]
fn compactions_out_of_range_are_refused() {
    let (io, _) = project();
    let mut s = open(&io);
    let log = ln(LOG);

    let mut c = s.begin();
    c.compact_log(log.clone(), Seq(5));
    assert_refused(&io, &mut s, c, "past the committed prefix", |r| {
        matches!(
            r,
            Refusal::Compaction {
                drop_through: Seq(5),
                ..
            }
        )
    });

    let mut c = s.begin();
    c.compact_log(log.clone(), Seq(4));
    assert_refused(&io, &mut s, c, "dropping the newest committed line", |r| {
        matches!(
            r,
            Refusal::Compaction {
                drop_through: Seq(4),
                ..
            }
        )
    });
}

#[test]
fn contradictions_and_unknown_items_are_refused() {
    let (io, _) = project();
    let mut s = open(&io);

    let mut c = s.begin();
    c.remove_file(fp("nope.json"));
    assert_refused(
        &io,
        &mut s,
        c,
        "removing an unknown file",
        |r| matches!(r, Refusal::UnknownFile(p) if p.as_str() == "nope.json"),
    );

    let mut c = s.begin();
    c.write_file(fp("clips/a.json"), b"A2".to_vec())
        .remove_file(fp("clips/a.json"));
    assert_refused(&io, &mut s, c, "writing and removing one path", |r| {
        matches!(r, Refusal::Conflict { .. })
    });

    let mut c = s.begin();
    c.create_log(ln(LOG));
    assert_refused(&io, &mut s, c, "creating an existing log", |r| {
        matches!(r, Refusal::LogExists(_))
    });

    let mut c = s.begin();
    c.add_blob(BlobId::new(audio(), Sha256::of(b"never written"), wav()));
    assert_refused(&io, &mut s, c, "listing a missing blob", |r| {
        matches!(r, Refusal::BlobMissing(_))
    });
}

#[test]
fn names_that_cannot_coexist_are_refused() {
    let (io, _) = project();
    let mut s = open(&io);

    let mut c = s.begin();
    c.write_file(fp("Clips/b.json"), b"B".to_vec());
    assert_refused(&io, &mut s, c, "a case collision", |r| {
        matches!(r, Refusal::Name(NameError::CaseCollision { .. }))
    });

    let mut c = s.begin();
    c.write_file(fp("clips"), b"C".to_vec());
    assert_refused(&io, &mut s, c, "a file over a folder", |r| {
        matches!(r, Refusal::Name(NameError::FileDirConflict(_)))
    });

    let mut c = s.begin();
    c.write_file(fp("audio/notes.json"), b"N".to_vec());
    assert_refused(&io, &mut s, c, "a file inside a blob store", |r| {
        matches!(r, Refusal::Name(NameError::InsideBlobStore(_)))
    });

    let mut c = s.begin();
    c.write_file(fp(LOG), b"L".to_vec());
    assert_refused(&io, &mut s, c, "a named file over a log", |r| {
        matches!(r, Refusal::Conflict { .. } | Refusal::Name(_))
    });
}

#[test]
fn a_read_only_store_refuses_every_write_and_writes_nothing() {
    let (io, id) = project();
    let mark = io.mark();
    let before = image(&io);
    let (mut s, _) = Store::open(io.clone(), ro()).unwrap();
    assert_eq!(s.mode(), Mode::ReadOnly);

    let mut c = s.begin();
    c.write_file(fp("session.json"), b"S2".to_vec());
    assert!(matches!(s.validate(&c), Err(Refusal::ReadOnly)));
    assert!(matches!(
        s.commit(c),
        Err(CommitError::Refused(Refusal::ReadOnly))
    ));
    assert!(matches!(
        s.append(&ln(LOG), b"x"),
        Err(AppendError::Refused(Refusal::ReadOnly))
    ));
    assert!(matches!(
        s.put_blob(&audio(), &wav(), b"new"),
        Err(WriteError::Refused(Refusal::ReadOnly))
    ));
    assert!(matches!(
        s.set_aside(&ln(LOG), Seq(5)),
        Err(LogOpError::Refused(Refusal::ReadOnly))
    ));
    assert!(matches!(
        s.gc(&(), &GcOptions::default()),
        Err(GcError::Refused(Refusal::ReadOnly))
    ));

    // Reading works, including hashing a blob on first read.
    assert_eq!(s.read_file(&fp("session.json")).unwrap(), b"S1");
    let mut blob = Vec::new();
    s.open_blob(&id).unwrap().read_to_end(&mut blob).unwrap();
    assert_eq!(blob, b"RIFF");
    drop(s);

    let trace = io.trace_since(mark);
    assert!(trace.is_empty(), "a read-only store wrote {trace:?}");
    assert_eq!(image(&io), before);
}

#[test]
fn a_sync_folder_is_refused_at_every_commit_and_at_open() {
    let (io, _) = project();
    let mut s = open(&io);
    io.add_marker(SyncMarker::Entry(".dropbox".to_owned()));

    let mut c = s.begin();
    c.write_file(fp("session.json"), b"S2".to_vec());
    assert_refused(
        &io,
        &mut s,
        c,
        "a marker that appeared while open",
        |r| matches!(r, Refusal::SyncFolder(SyncMarker::Entry(e)) if e == ".dropbox"),
    );
    drop(s);

    let before = image(&io);
    match Store::open(io.clone(), rw()) {
        Err(OpenError::Refused(Refusal::SyncFolder(_))) => {}
        other => panic!("read-write open in a sync folder: {other:?}"),
    }
    assert_eq!(image(&io), before);

    let (s, _) = Store::open(io.clone(), ro()).expect("read-only opens work anywhere");
    assert_eq!(s.mode(), Mode::ReadOnly);
    assert_eq!(s.read_file(&fp("session.json")).unwrap(), b"S1");
}

#[test]
fn a_volume_off_the_allowlist_is_refused_but_read_only_works() {
    let exfat = SimIo::new(SimConfig {
        volume: VolumeInfo::local("exfat"),
        ..SimConfig::default()
    });
    match Store::create(exfat.clone(), rw()) {
        Err(OpenError::Refused(Refusal::VolumeNotAllowed { .. })) => {}
        other => panic!("create on exFAT: {other:?}"),
    }
    assert!(exfat.raw_files().is_empty(), "a refused create wrote files");

    // A project copied onto the volume, for example on a USB stick.
    let (io, _) = project();
    for (path, bytes) in image(&io) {
        exfat.raw_write(&path, &bytes);
    }
    let before = image(&exfat);
    match Store::open(exfat.clone(), rw()) {
        Err(OpenError::Refused(Refusal::VolumeNotAllowed { volume, .. })) => {
            assert_eq!(volume.fs_type, "exfat");
        }
        other => panic!("read-write open on exFAT: {other:?}"),
    }
    let (s, _) = Store::open(exfat.clone(), ro()).expect("read-only open on exFAT");
    assert_eq!(s.mode(), Mode::ReadOnly);
    assert_eq!(s.read_file(&fp("clips/a.json")).unwrap(), b"A");
    drop(s);
    assert_eq!(image(&exfat), before);
}
