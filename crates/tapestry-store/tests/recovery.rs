//! Recovery mode. When neither manifest verifies, the project opens
//! read-only: the app can read what is there and export it, but not save.
//! In recovery mode, reads use the newest readable manifest. A read-only
//! open that falls back to the previous manifest writes nothing.

mod common;

use std::collections::BTreeMap;

use common::*;
use tapestry_store::sim::SimIo;
use tapestry_store::{
    AppendError, CommitError, GcError, GcOptions, LogOpError, ManifestChoice, Mode, Problem,
    ReadError, Refusal, Seq, Sha256, Store, WriteError,
};

const LOG: &str = "logs/edits.log";
const LOCK: &str = ".tapestry/lock";

fn image(io: &SimIo) -> BTreeMap<String, Vec<u8>> {
    io.raw_files()
        .into_iter()
        .filter(|p| p.as_str() != LOCK)
        .filter_map(|p| io.raw_read(&p).map(|b| (p, b)))
        .collect()
}

fn names_file(problems: &[Problem], path: &str) -> bool {
    problems
        .iter()
        .any(|p| matches!(p, Problem::File { path: f, .. } if f.as_str() == path))
}

fn names_log(problems: &[Problem]) -> bool {
    problems.iter().any(|p| matches!(p, Problem::Log { .. }))
}

/// Builds a project whose `session.json`, named by both manifests, is gone
/// from its path and from the journal:
/// - the current manifest lists `session.json`, `clips/a.json`, and a log
///   committed through 2;
/// - the previous manifest lists `session.json` and the empty log.
fn lost_session() -> SimIo {
    let io = SimIo::default();
    let mut s = create(&io);
    let log = ln(LOG);
    commit(&mut s, |c| {
        c.write_file(fp("session.json"), b"session".to_vec())
            .create_log(log.clone());
    });
    for i in 1..=3 {
        s.append(&log, format!("rec{i}").as_bytes()).unwrap();
    }
    commit(&mut s, |c| {
        c.write_file(fp("clips/a.json"), b"clip".to_vec())
            .commit_log(log.clone(), Seq(2));
    });
    s.close().unwrap();
    assert!(io.raw_remove("session.json"));
    let journal = format!(".tapestry/journal/f/{}", Sha256::of(b"session").to_hex());
    let _ = io.raw_remove(&journal);
    io
}

#[test]
fn neither_manifest_verifies_so_the_project_opens_in_recovery_mode() {
    let io = lost_session();
    let before = image(&io);
    let (mut s, r) = Store::open(io.clone(), rw()).unwrap();

    assert_eq!(s.mode(), Mode::Recovery);
    assert_eq!(r.used, None);
    assert!(r.healed.is_empty(), "recovery mode never heals");
    assert_eq!(r.barriers, 0);
    let rec = r.recovery.as_ref().expect("a recovery report");
    assert!(names_file(&rec.current, "session.json"), "{rec:?}");
    assert!(names_file(&rec.previous, "session.json"), "{rec:?}");

    // What is there can be read.
    assert_eq!(s.read_file(&fp("clips/a.json")).unwrap(), b"clip");
    assert!(matches!(
        s.read_file(&fp("session.json")),
        Err(ReadError::Missing)
    ));
    let committed = committed_records(&s, &ln(LOG)).unwrap();
    assert_eq!(
        committed.iter().map(|r| r.0).collect::<Vec<_>>(),
        vec![1, 2]
    );

    // Nothing can be saved.
    let mut c = s.begin();
    c.write_file(fp("session.json"), b"new".to_vec());
    assert!(matches!(
        s.commit(c),
        Err(CommitError::Refused(Refusal::Recovery))
    ));
    assert!(matches!(
        s.append(&ln(LOG), b"x"),
        Err(AppendError::Refused(Refusal::Recovery))
    ));
    assert!(matches!(
        s.put_blob(&audio(), &wav(), b"b"),
        Err(WriteError::Refused(Refusal::Recovery))
    ));
    assert!(matches!(
        s.set_aside(&ln(LOG), Seq(3)),
        Err(LogOpError::Refused(Refusal::Recovery))
    ));
    assert!(matches!(
        s.gc(&(), &GcOptions::default()),
        Err(GcError::Refused(Refusal::Recovery))
    ));
    drop(s);
    assert_eq!(image(&io), before, "recovery mode wrote to the project");
}

#[test]
fn recovery_mode_exports_what_can_be_salvaged() {
    let io = lost_session();
    let (s, _) = Store::open(io.clone(), rw()).unwrap();
    assert_eq!(s.mode(), Mode::Recovery);

    let target = SimIo::default();
    let report = s.export_to(target.clone(), rw()).expect("export");
    assert!(report.copied >= 2, "{report:?}");
    assert!(names_file(&report.skipped, "session.json"), "{report:?}");
    drop(s);

    let t = open(&target);
    assert_eq!(t.mode(), Mode::ReadWrite);
    assert_eq!(t.read_file(&fp("clips/a.json")).unwrap(), b"clip");
    assert!(t.manifest().file(&fp("session.json")).is_none());
    let payloads: Vec<Vec<u8>> = all_records(&t).unwrap()[LOG]
        .iter()
        .map(|r| r.1.clone())
        .collect();
    assert!(payloads.contains(&b"rec1".to_vec()), "{payloads:?}");
    assert!(payloads.contains(&b"rec2".to_vec()), "{payloads:?}");
}

#[test]
fn a_broken_line_inside_both_committed_prefixes_means_recovery() {
    let io = SimIo::default();
    let mut s = create(&io);
    let log = ln(LOG);
    commit(&mut s, |c| {
        c.create_log(log.clone());
    });
    for i in 1..=3 {
        s.append(&log, format!("rec{i}").as_bytes()).unwrap();
    }
    commit(&mut s, |c| {
        c.commit_log(log.clone(), Seq(2));
    });
    // The previous manifest now commits records 1 and 2 as well.
    commit(&mut s, |c| {
        c.write_file(fp("session.json"), b"S".to_vec());
    });
    s.close().unwrap();

    for p in io.raw_files() {
        if p.starts_with(".tapestry/journal/l/") {
            let _ = io.raw_remove(&p);
        }
    }
    // Byte 2 is in record 1's CRC.
    assert!(io.raw_corrupt(LOG, 2));
    let before = image(&io);

    let (s, r) = Store::open(io.clone(), rw()).unwrap();
    assert_eq!(s.mode(), Mode::Recovery);
    assert!(r.log_cuts.is_empty(), "a committed line is never cut");
    let rec = r.recovery.as_ref().expect("a recovery report");
    assert!(names_log(&rec.current), "{rec:?}");
    assert!(names_log(&rec.previous), "{rec:?}");
    drop(s);
    assert_eq!(image(&io), before);
}

#[test]
fn a_read_only_open_that_falls_back_writes_nothing() {
    let io = SimIo::default();
    let mut s = create(&io);
    commit(&mut s, |c| {
        c.write_file(fp("session.json"), b"v1".to_vec());
    });
    commit(&mut s, |c| {
        c.write_file(fp("session.json"), b"v2".to_vec());
    });
    s.close().unwrap();
    assert!(io.raw_corrupt(".tapestry/manifest.json", 3));

    let mark = io.mark();
    let (s, r) = Store::open(io.clone(), ro()).unwrap();
    assert_eq!(s.mode(), Mode::ReadOnly);
    assert_eq!(r.used, Some(ManifestChoice::Previous));
    assert_eq!(s.read_file(&fp("session.json")).unwrap(), b"v1");
    drop(s);
    let trace = io.trace_since(mark);
    assert!(trace.is_empty(), "a read-only open wrote {trace:?}");
}
