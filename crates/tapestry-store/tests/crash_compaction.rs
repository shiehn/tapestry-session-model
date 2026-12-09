//! Crash tests over compactions. Records appended between the request and
//! the commit are kept, numbering never restarts, and a committed record is
//! never lost.

mod common;

use common::*;
use tapestry_store::sim::{CrashPolicy, SimIo};
use tapestry_store::{Seq, Store};

const LOG: &str = "logs/edits.log";

/// A log with records 1 to 6, committed through 4.
fn base_log() -> SimIo {
    let io = SimIo::default();
    let mut s = create(&io);
    let log = ln(LOG);
    commit(&mut s, |c| {
        c.create_log(log.clone());
    });
    for i in 1..=6 {
        s.append(&log, format!("rec{i}").as_bytes()).unwrap();
    }
    commit(&mut s, |c| {
        c.commit_log(log.clone(), Seq(4));
    });
    s.close().unwrap();
    io
}

/// The log's sequence numbers are consecutive, and record 6, which was
/// durable before the compaction, is still there.
fn numbering_intact(s: &Store<SimIo>) -> Result<(), String> {
    let all = all_records(s)?;
    let seqs: Vec<u64> = all
        .get(LOG)
        .map(|v| v.iter().map(|r| r.0).collect())
        .unwrap_or_default();
    if !seqs.windows(2).all(|w| w[1] == w[0] + 1) {
        return Err(format!("numbering has a gap: {seqs:?}"));
    }
    if !seqs.contains(&6) {
        return Err(format!("durable record 6 is missing: {seqs:?}"));
    }
    Ok(())
}

#[test]
fn compaction_keeps_appends_and_is_checked_exhaustively() {
    let base = base_log();
    let log = ln(LOG);
    let run = |io: &SimIo| {
        let mut s = open(io);
        io.settle();
        assert_eq!(s.append(&log, b"rec7").unwrap(), Seq(7));
        commit(&mut s, |c| {
            c.compact_log(log.clone(), Seq(2))
                .commit_log(log.clone(), Seq(5));
        });
    };
    let checked = crash_check_with(
        &base,
        CrashPolicy::default(),
        &run,
        &no_raw_check,
        &numbering_intact,
    );
    assert!(
        !checked.report.sampled,
        "this required test must stay exhaustive"
    );
    let seqs = |snap: &Snapshot| -> Vec<u64> { snap.committed[LOG].iter().map(|r| r.0).collect() };
    assert_eq!(seqs(&checked.old), vec![1, 2, 3, 4]);
    assert_eq!(seqs(&checked.new), vec![3, 4, 5]);

    let after = base.fork();
    run(&after);
    let s = open(&after);
    assert_eq!(uncommitted_seqs(&s, &log).unwrap(), vec![6, 7]);
}

#[test]
fn horizon_compaction_alongside_a_file_write() {
    let base = base_log();
    let log = ln(LOG);
    let run = |io: &SimIo| {
        let mut s = open(io);
        io.settle();
        let mut c = s.begin();
        c.commit_log(log.clone(), Seq(5))
            .write_file(fp("session.json"), b"S".to_vec())
            .apply_horizon(&s, 2);
        s.commit(c).unwrap();
    };
    let checked = crash_check_with(
        &base,
        sampled_policy(),
        &run,
        &no_raw_check,
        &numbering_intact,
    );
    let first = checked.new.committed[LOG].first().map(|r| r.0);
    assert_eq!(
        first,
        Some(3),
        "4 committed of 4: keep the newest 2 after committing 5"
    );
    assert_eq!(last_seq(&checked.new, LOG), Some(5));
}
