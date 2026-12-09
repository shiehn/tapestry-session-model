//! A project folder moved or replaced while open is detected, and every
//! later write is refused without touching the disk.

mod common;

use common::*;
use tapestry_store::sim::SimIo;
use tapestry_store::{
    AppendError, CommitError, GcError, GcOptions, LogOpError, Refusal, Seq, WriteError,
};

const LOG: &str = "logs/edits.log";

fn project() -> SimIo {
    let io = SimIo::default();
    let mut s = create(&io);
    let log = ln(LOG);
    commit(&mut s, |c| {
        c.create_log(log.clone())
            .write_file(fp("session.json"), b"S".to_vec());
    });
    for i in 1..=3 {
        s.append(&log, format!("rec{i}").as_bytes()).unwrap();
    }
    commit(&mut s, |c| {
        c.commit_log(log.clone(), Seq(1));
    });
    s.close().unwrap();
    io
}

fn moved(r: &Refusal) -> bool {
    match r {
        Refusal::FolderMoved { expected, found } => *found != Some(*expected),
        _ => false,
    }
}

#[test]
fn a_moved_folder_refuses_every_later_write() {
    let io = project();
    let log = ln(LOG);
    let mut s = open(&io);
    io.settle();
    io.move_root();
    let mark = io.mark();

    match s.append(&log, b"rec4") {
        Err(AppendError::Refused(r)) => assert!(moved(&r), "{r}"),
        other => panic!("append: {other:?}"),
    }
    for attempt in 0..2 {
        let mut c = s.begin();
        c.write_file(fp("session.json"), b"S2".to_vec())
            .commit_log(log.clone(), Seq(2));
        match s.validate(&c) {
            Err(r) => assert!(moved(&r), "attempt {attempt}: {r}"),
            Ok(p) => panic!("attempt {attempt}: validated {p:?}"),
        }
        match s.commit(c) {
            Err(CommitError::Refused(r)) => assert!(moved(&r), "attempt {attempt}: {r}"),
            other => panic!("attempt {attempt}: commit {other:?}"),
        }
    }
    match s.put_blob(&audio(), &wav(), b"RIFF") {
        Err(WriteError::Refused(r)) => assert!(moved(&r), "{r}"),
        other => panic!("put_blob: {other:?}"),
    }
    match s.set_aside(&log, Seq(3)) {
        Err(LogOpError::Refused(r)) => assert!(moved(&r), "{r}"),
        other => panic!("set_aside: {other:?}"),
    }
    match s.gc(&(), &GcOptions::default()) {
        Err(GcError::Refused(r)) => assert!(moved(&r), "{r}"),
        other => panic!("gc: {other:?}"),
    }

    let trace = io.trace_since(mark);
    assert!(
        trace.is_empty(),
        "a write reached a moved folder: {trace:?}"
    );
    drop(s);
}
