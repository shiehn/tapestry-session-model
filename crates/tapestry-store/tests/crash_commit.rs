//! Crash tests over commits. At every crash point a project opens as the
//! old or the new version, never loses a committed record, never reuses a
//! generation, and stays writable.

mod common;

use std::cell::Cell;

use common::*;
use tapestry_store::sim::{CrashPolicy, SimIo, check_every_crash};
use tapestry_store::{Seq, Store};

const LOG: &str = "logs/edits.log";

/// The base project, all of it durable:
/// - `session.json` at version 1;
/// - an edit log with records 1 to 3, committed through 2;
/// - records 4 and 5 appended but not committed.
fn base_project() -> SimIo {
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
        c.write_file(fp("session.json"), b"{\"v\": 1}\n".to_vec())
            .commit_log(log.clone(), Seq(2));
    });
    for i in 4..=5 {
        s.append(&log, format!("rec{i}").as_bytes()).unwrap();
    }
    s.close().unwrap();
    io
}

/// [`base_project`] plus a clip and a notes file.
fn base_with_files() -> SimIo {
    let io = base_project();
    let mut s = open(&io);
    commit(&mut s, |c| {
        c.write_file(fp("clips/c1.json"), b"clip 1".to_vec())
            .write_file(fp("notes.txt"), b"notes".to_vec());
    });
    s.close().unwrap();
    io
}

#[test]
fn a_small_commit_is_checked_exhaustively() {
    let base = base_project();
    let log = ln(LOG);
    let run = |io: &SimIo| {
        let mut s = open(io);
        io.settle();
        commit(&mut s, |c| {
            c.write_file(fp("session.json"), b"{\"v\": 2}\n".to_vec())
                .commit_log(log.clone(), Seq(4));
        });
    };
    let checked = crash_check(&base, CrashPolicy::default(), &run);
    assert!(
        !checked.report.sampled,
        "this required test must stay exhaustive"
    );
    assert_ne!(checked.old, checked.new);
    assert_eq!(last_seq(&checked.old, LOG), Some(2));
    assert_eq!(last_seq(&checked.new, LOG), Some(4));
    assert_eq!(checked.new.files["session.json"], b"{\"v\": 2}\n");
}

#[test]
fn a_larger_commit_with_new_folders_a_removal_and_a_blob() {
    let base = base_with_files();
    let log = ln(LOG);
    let run = |io: &SimIo| {
        let mut s = open(io);
        io.settle();
        let id = s.put_blob(&audio(), &wav(), b"RIFF sample").unwrap();
        commit(&mut s, |c| {
            c.write_file(fp("clips/c1.json"), b"clip 1 v2".to_vec())
                .write_file(fp("scenes/s1/a.json"), b"scene".to_vec())
                .remove_file(fp("notes.txt"))
                .add_blob(id.clone())
                .commit_log(log.clone(), Seq(5));
        });
    };
    let checked = crash_check(&base, sampled_policy(), &run);
    assert!(checked.old.files.contains_key("notes.txt"));
    assert!(!checked.new.files.contains_key("notes.txt"));
    assert_eq!(checked.new.files["scenes/s1/a.json"], b"scene");
    assert_eq!(checked.new.blobs.len(), 1);
    assert_eq!(last_seq(&checked.new, LOG), Some(5));
}

#[test]
fn log_removal_and_creation() {
    let base = base_project();
    let run = |io: &SimIo| {
        let mut s = open(io);
        io.settle();
        commit(&mut s, |c| {
            c.remove_log(ln(LOG))
                .create_log(ln("logs/other.log"))
                .write_file(fp("session.json"), b"{\"v\": 2}\n".to_vec());
        });
    };
    let checked = crash_check(&base, sampled_policy(), &run);
    assert!(checked.old.committed.contains_key(LOG));
    assert!(!checked.new.committed.contains_key(LOG));
    assert_eq!(checked.new.committed["logs/other.log"], Vec::<Rec>::new());
}

/// A crash in the second of two autosaves never goes back past the first
/// one, which had returned.
///
/// The simulator opens each distinct state once, at the first crash point
/// that produces it. A state first produced before the first autosave
/// returned is therefore checked against the looser rule even if it is also
/// reachable later. This weakens the test but cannot make it fail wrongly.
#[test]
fn a_crash_in_the_second_autosave_keeps_the_first() {
    let base = base_project();
    let log = ln(LOG);
    let first = |s: &mut Store<SimIo>| {
        commit(s, |c| {
            c.write_file(fp("session.json"), b"{\"v\": 2}\n".to_vec())
                .commit_log(log.clone(), Seq(3));
        });
    };
    let second = |s: &mut Store<SimIo>| {
        commit(s, |c| {
            c.write_file(fp("session.json"), b"{\"v\": 3}\n".to_vec())
                .commit_log(log.clone(), Seq(5));
        });
    };

    let (v0, durable) = read_only_view(&base);
    let f1 = base.fork();
    {
        let mut s = open(&f1);
        first(&mut s);
    }
    let (v1, _) = read_only_view(&f1);
    let f2 = base.fork();
    {
        let mut s = open(&f2);
        first(&mut s);
        second(&mut s);
    }
    let (v2, _) = read_only_view(&f2);
    assert!(v0 != v1 && v1 != v2 && v0 != v2);

    let first_done = Cell::new(usize::MAX);
    let report = check_every_crash(
        &base,
        sampled_policy(),
        |io: &SimIo| {
            let mut s = open(io);
            io.settle();
            first(&mut s);
            first_done.set(io.mark().index());
            second(&mut s);
        },
        |cut, state| {
            let allowed: Vec<&Snapshot> = if cut >= first_done.get() {
                vec![&v1, &v2]
            } else {
                vec![&v0, &v1]
            };
            check_state(
                state,
                &allowed,
                &v2,
                &durable,
                &no_raw_check,
                &no_store_check,
            )
            .map(|_| ())
        },
    );
    report.assert_ok();
    assert_ne!(first_done.get(), usize::MAX);
    assert!(report.states > 0);
}
