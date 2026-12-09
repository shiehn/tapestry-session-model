//! The writer lock: one writer from open to close, recorded in the lock
//! file. Readers never lock. A clean close empties the record, so a later
//! open can tell that the last writer died while holding the lock.

mod common;

use common::*;
use tapestry_store::canonical::{self, Value};
use tapestry_store::io::Io;
use tapestry_store::sim::{CrashPolicy, SimIo, check_every_crash};
use tapestry_store::{CRATE_VERSION, LockRecord, Mode, OpenError, Store};

const LOCK: &str = ".tapestry/lock";

fn project() -> SimIo {
    let io = SimIo::default();
    let mut s = create(&io);
    commit(&mut s, |c| {
        c.write_file(fp("session.json"), b"S".to_vec());
    });
    s.close().unwrap();
    io
}

fn str_member(v: &Value, key: &str) -> Option<String> {
    v.get(key).and_then(Value::as_str).map(str::to_owned)
}

#[test]
fn one_writer_at_a_time_and_readers_never_lock() {
    let io = project();
    let writer = open(&io);

    match Store::open(io.clone(), rw()) {
        Err(OpenError::Locked { holder }) => {
            let h = holder.expect("the simulator lets others read the record");
            assert_eq!(h.app, "tests");
            assert_eq!(h.app_version, "1.0");
            assert_eq!(h.pid, io.process_id());
            assert_eq!(h.host, io.host_name());
        }
        other => panic!("a second writer: {other:?}"),
    }

    let mark = io.mark();
    let (reader, _) = Store::open(io.clone(), ro()).expect("readers never lock");
    assert_eq!(reader.mode(), Mode::ReadOnly);
    assert_eq!(reader.read_file(&fp("session.json")).unwrap(), b"S");
    drop(reader);
    let trace = io.trace_since(mark);
    assert!(trace.is_empty(), "a reader wrote or locked: {trace:?}");

    writer.close().unwrap();
    assert_eq!(
        io.raw_read(LOCK),
        Some(Vec::new()),
        "a clean close empties it"
    );
    let (_again, r) = Store::open(io.clone(), rw()).expect("the lock is free");
    assert_eq!(r.previous_writer, None);
}

#[test]
fn the_lock_file_records_the_writer() {
    let io = project();
    let s = open(&io);
    let bytes = io.raw_read(LOCK).unwrap();
    assert!(canonical::is_canonical(&bytes));
    let v = canonical::from_slice(&bytes).unwrap();
    assert_eq!(str_member(&v, "app").as_deref(), Some("tests"));
    assert_eq!(str_member(&v, "app_version").as_deref(), Some("1.0"));
    assert_eq!(
        str_member(&v, "crate_version").as_deref(),
        Some(CRATE_VERSION)
    );
    assert_eq!(str_member(&v, "host"), Some(io.host_name()));
    assert_eq!(
        v.get("pid").and_then(Value::as_u64),
        Some(u64::from(io.process_id()))
    );
    s.close().unwrap();
}

#[test]
fn a_dead_writer_is_reported_and_its_lock_taken_over() {
    let io = project();
    let dead = canonical::to_vec(&Value::object([
        ("app", Value::from("Loom")),
        ("app_version", Value::from("2.1")),
        ("crate_version", Value::from("0.1.0")),
        ("host", Value::from("desk")),
        ("opened_at_ms", Value::from(1_700_000_000_000u64)),
        ("pid", Value::from(4242u32)),
    ]));
    io.raw_write(LOCK, &dead);

    let (mut s, r) = Store::open(io.clone(), rw()).expect("take over");
    assert_eq!(
        r.previous_writer,
        Some(LockRecord {
            pid: 4242,
            host: "desk".to_owned(),
            app: "Loom".to_owned(),
            app_version: "2.1".to_owned(),
            crate_version: "0.1.0".to_owned(),
            opened_at_ms: 1_700_000_000_000,
        })
    );
    assert_eq!(s.mode(), Mode::ReadWrite);
    let now = canonical::from_slice(&io.raw_read(LOCK).unwrap()).unwrap();
    assert_eq!(str_member(&now, "app").as_deref(), Some("tests"));
    commit(&mut s, |c| {
        c.write_file(fp("session.json"), b"S2".to_vec());
    });
    s.close().unwrap();

    let (_s, r) = Store::open(io.clone(), rw()).unwrap();
    assert_eq!(r.previous_writer, None);
}

#[test]
fn an_unreadable_lock_record_does_not_block_an_open() {
    let io = project();
    io.raw_write(LOCK, b"\0\0not a record");
    let (s, r) = Store::open(io.clone(), rw()).expect("open over garbage");
    assert_eq!(s.mode(), Mode::ReadWrite);
    assert_eq!(r.previous_writer, None, "nothing readable to report");
}

#[test]
fn a_power_cut_while_open_leaves_a_lock_the_next_writer_takes_over() {
    let base = project();
    let mut saw_dead_writer = 0usize;
    let report = check_every_crash(
        &base,
        CrashPolicy::default(),
        |io: &SimIo| {
            let mut s = open(io);
            commit(&mut s, |c| {
                c.write_file(fp("session.json"), b"S2".to_vec());
            });
        },
        |_cut, state| {
            let (s, r) = Store::open(state.clone(), rw())
                .map_err(|e| format!("the next writer could not open: {e}"))?;
            if s.mode() != Mode::ReadWrite {
                return Err(format!("opened in {:?} mode", s.mode()));
            }
            if let Some(w) = &r.previous_writer {
                if w.app != "tests" {
                    return Err(format!("unexpected dead writer {w:?}"));
                }
                saw_dead_writer += 1;
            }
            Ok(())
        },
    );
    report.assert_ok();
    assert!(saw_dead_writer > 0, "no crash state kept the lock record");
}
