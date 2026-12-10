//! The store on a volume that refuses what Windows refuses. Every name the
//! store creates, renames to or links must be one Windows accepts, in normal
//! use and while healing after a crash.

mod common;

use common::*;
use tapestry_store::io::VolumeInfo;
use tapestry_store::sim::{NameRules, SimConfig, SimIo, check_every_crash};
use tapestry_store::{GcOptions, Seq, Store};

const LOG: &str = "logs/edits.log";

fn windows_volume() -> SimIo {
    SimIo::new(SimConfig {
        volume: VolumeInfo::local("ntfs"),
        name_rules: NameRules::Windows,
        ..SimConfig::default()
    })
}

/// A project that has used every kind of name the store makes: logs,
/// named files in folders, blobs, a compaction, a set-aside, a removal and
/// a garbage collection that trashed something.
fn busy_project() -> SimIo {
    let io = windows_volume();
    let mut s = create(&io);
    let log = ln(LOG);
    commit(&mut s, |c| {
        c.create_log(log.clone());
    });
    for i in 1..=6 {
        s.append(&log, format!("rec{i}").as_bytes()).unwrap();
    }
    let kept = s.put_blob(&audio(), &wav(), b"kept").unwrap();
    s.put_blob(&audio(), &wav(), b"orphan").unwrap();
    commit(&mut s, |c| {
        c.write_file(fp("session.json"), b"{\"v\": 1}\n".to_vec())
            .write_file(fp("clips/c1.json"), b"clip".to_vec())
            .add_blob(kept.clone())
            .commit_log(log.clone(), Seq(4));
    });
    s.set_aside(&log, Seq(6)).unwrap();
    commit(&mut s, |c| {
        c.compact_log(log.clone(), Seq(2))
            .remove_file(fp("clips/c1.json"));
    });
    s.close().unwrap();

    io.advance_clock(DAY_PLUS_MS);
    let mut s = open(&io);
    let r = s.gc(&(), &GcOptions::default()).unwrap();
    assert_eq!(r.trashed.len(), 1, "the orphan blob goes to trash");
    s.close().unwrap();
    io
}

#[test]
fn every_operation_uses_names_windows_accepts() {
    let io = busy_project();
    let (s, _) = Store::open(io.clone(), rw()).expect("reopens");
    assert_eq!(
        s.read_file(&fp("session.json")).unwrap(),
        b"{\"v\": 1}\n".to_vec()
    );
    // The set-aside was past its grace period at the collection, so only
    // the orphan blob is still in trash.
    assert!(
        !s.trash().unwrap().is_empty(),
        "the orphan blob is in trash"
    );
}

#[test]
fn healing_after_any_crash_uses_names_windows_accepts() {
    let base = busy_project();
    let log = ln(LOG);
    let report = check_every_crash(
        &base,
        sampled_policy(),
        |io| {
            let mut s = open(io);
            io.settle();
            s.append(&log, b"rec7").unwrap();
            commit(&mut s, |c| {
                c.write_file(fp("session.json"), b"{\"v\": 2}\n".to_vec())
                    .commit_log(log.clone(), Seq(5));
            });
        },
        |_cut, state| {
            let (s, _) = Store::open(state.clone(), rw()).map_err(|e| format!("open: {e}"))?;
            s.close().map_err(|e| format!("close: {e}"))
        },
    );
    assert!(report.states > 0);
    assert!(report.failures.is_empty(), "{:?}", report.failures);
}

#[test]
fn a_device_name_from_the_app_is_refused_before_it_reaches_the_volume() {
    for name in ["clips/aux.json", "CON", "lpt1.txt", "clips/nul"] {
        assert!(
            matches!(
                tapestry_store::FilePath::new(name),
                Err(tapestry_store::NameError::Reserved(_))
            ),
            "{name}"
        );
    }
}
