//! Crash tests over set-asides. The exact bytes reach trash before the cut
//! can become durable, so set-aside records are never in neither place. After
//! a set-aside the numbers are used again.

mod common;

use common::*;
use tapestry_store::sim::SimIo;
use tapestry_store::{Seq, Store};

const LOG: &str = "logs/edits.log";

/// A log with records 1 to 5, committed through 2. Returns the bytes of
/// records 4 and 5.
fn project_with_tail() -> (SimIo, Vec<u8>) {
    let io = SimIo::default();
    let mut s = create(&io);
    let log = ln(LOG);
    commit(&mut s, |c| {
        c.create_log(log.clone());
    });
    for i in 1..=5 {
        s.append(&log, format!("rec{i}").as_bytes()).unwrap();
    }
    commit(&mut s, |c| {
        c.commit_log(log.clone(), Seq(2));
    });
    let end = usize::try_from(s.manifest().log(&log).unwrap().bytes).unwrap();
    s.close().unwrap();
    let bytes = io.raw_read(LOG).unwrap();
    let nl = end + bytes[end..].iter().position(|&b| b == b'\n').unwrap();
    (io, bytes[nl + 1..].to_vec())
}

#[test]
fn set_aside_never_loses_the_tail() {
    let (base, tail) = project_with_tail();
    let log = ln(LOG);
    let run = |io: &SimIo| {
        let mut s = open(io);
        io.settle();
        s.set_aside(&log, Seq(4)).unwrap();
    };
    let raw = |state: &SimIo| -> Result<(), String> {
        if tail_preserved(state, LOG, &tail) {
            Ok(())
        } else {
            Err("records 4 and 5 are neither in the log nor in trash".to_owned())
        }
    };
    let check = |s: &Store<SimIo>| -> Result<(), String> {
        let seqs = uncommitted_seqs(s, &log)?;
        if seqs == [3, 4, 5] || seqs == [3] {
            Ok(())
        } else {
            Err(format!("uncommitted records {seqs:?}"))
        }
    };
    let checked = crash_check_with(&base, sampled_policy(), &run, &raw, &check);
    assert_eq!(checked.old, checked.new);

    let after = base.fork();
    run(&after);
    let s = open(&after);
    assert_eq!(uncommitted_seqs(&s, &log).unwrap(), vec![3]);
    let entries = s.trash().unwrap();
    assert!(entries.iter().any(|e| e.kind == "log-tail"
        && e.log.as_ref() == Some(&log)
        && e.from_seq == Some(Seq(4))));
}

#[test]
fn set_aside_then_reuse_the_numbers_and_commit() {
    let (base, tail) = project_with_tail();
    let log = ln(LOG);
    let run = |io: &SimIo| {
        let mut s = open(io);
        io.settle();
        s.set_aside(&log, Seq(4)).unwrap();
        assert_eq!(s.append(&log, b"new4").unwrap(), Seq(4));
        commit(&mut s, |c| {
            c.commit_log(log.clone(), Seq(4));
        });
    };
    let raw = |state: &SimIo| -> Result<(), String> {
        if tail_preserved(state, LOG, &tail) {
            Ok(())
        } else {
            Err("records 4 and 5 are neither in the log nor in trash".to_owned())
        }
    };
    let checked = crash_check_with(&base, sampled_policy(), &run, &raw, &no_store_check);
    assert_eq!(last_seq(&checked.old, LOG), Some(2));
    let new = &checked.new.committed[LOG];
    assert_eq!(new.last(), Some(&(4, b"new4".to_vec())));
}
