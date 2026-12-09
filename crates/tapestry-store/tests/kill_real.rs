//! A real process, killed at random while it commits, on this machine's disk.
//!
//! Ignored by default: it runs a child process for every round and takes a
//! minute or two. Run it on the file system to check:
//!
//! ```text
//! cargo test -p tapestry-store --release --test kill_real -- --ignored --nocapture a_killed_writer
//! ```
//!
//! `TAPESTRY_KILL_ROUNDS` (default 200) and `TAPESTRY_KILL_SEED` change the
//! run. `TAPESTRY_KILL_DIR` picks the parent folder of the project. The
//! default is the system's temporary folder on macOS and Windows (Cargo marks
//! its own folders as excluded from file-provider sync, which the store
//! refuses as a sync folder), and Cargo's temporary folder for this crate's
//! tests elsewhere (a `/tmp` on tmpfs is refused).
//!
//! The writer, the same test binary started again, commits in a loop: commit
//! `n` writes `session.json` and `meta.json`, both naming `n`, appends one
//! edit-log record `n` and commits the log through it, and prints `C n` only
//! after `commit` returns. On open it replays the log's uncommitted tail, as
//! an app does. Each round kills it after a random delay (only the process
//! this test started), reopens the project and checks it is whole: both files
//! name the same `n`; `n` is the last acknowledged commit or the one that was
//! in flight, never older; the committed log is exactly `1..=n`.
//!
//! A process kill tests that commits are atomic and that recovery works. It
//! cannot test a power cut: the operating system's cache survives a kill.

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use tapestry_store::io::Io;
use tapestry_store::{AppInfo, FilePath, LogName, OpenError, OpenOptions, Store};

/// Set for the child process: the project folder it writes.
const CHILD: &str = "TAPESTRY_KILL_WRITER";

fn opts() -> OpenOptions {
    OpenOptions::read_write(AppInfo::new("kill-real-test", "0.0.0"))
}

fn log() -> LogName {
    LogName::new("logs/edits.log").unwrap()
}

/// The `n` a file names, `None` if the project has no such file yet.
fn named(store: &Store<impl Io>, name: &str) -> Option<u64> {
    let bytes = store.read_file(&FilePath::new(name).unwrap()).ok()?;
    let text = String::from_utf8(bytes).expect("UTF-8");
    let n = text.split(',').next()?.trim_start_matches("{\"n\":");
    Some(
        n.parse()
            .unwrap_or_else(|_| panic!("{name} does not parse: {}", &text[..text.len().min(80)])),
    )
}

fn env_u64(name: &str, default: u64) -> u64 {
    std::env::var(name).map_or(default, |v| v.parse().expect(name))
}

/// The child: commits until it is killed.
fn write_until_killed(dir: &Path) -> ! {
    let mut store = match Store::open_at(dir, opts()) {
        Ok((store, _)) => store,
        Err(OpenError::NotAProject) => Store::create_at(dir, opts()).unwrap(),
        Err(e) => panic!("open: {e:?}"),
    };
    if store.manifest().log(&log()).is_none() {
        let mut c = store.begin();
        c.create_log(log());
        store.commit(c).unwrap();
    }
    // A writer killed after appending and before committing leaves an
    // uncommitted tail: its last record is committed first.
    let mut replay = store.uncommitted(&log()).unwrap().last().map(|r| {
        let n: u64 = String::from_utf8(r.payload.clone())
            .unwrap()
            .parse()
            .unwrap();
        (n, r.seq)
    });
    let first = replay.map_or(named(&store, "session.json").unwrap_or(0) + 1, |(n, _)| n);
    let out = std::io::stdout();
    let mut n = first;
    loop {
        let seq = match replay.take() {
            Some((_, seq)) => seq,
            None => store.append(&log(), n.to_string().as_bytes()).unwrap(),
        };
        // Files of different sizes, up to 64 KiB.
        let pad = "x".repeat(((n * 7919) % 65_536) as usize);
        let mut c = store.begin();
        c.write_file(
            FilePath::new("session.json").unwrap(),
            format!("{{\"n\":{n},\"pad\":\"{pad}\"}}").into_bytes(),
        )
        .write_file(
            FilePath::new("meta.json").unwrap(),
            format!("{{\"n\":{n},\"pad\":\"\"}}").into_bytes(),
        )
        .commit_log(log(), seq);
        store.commit(c).unwrap();
        let mut o = out.lock();
        writeln!(o, "C {n}").unwrap();
        o.flush().unwrap();
        n += 1;
    }
}

/// A xorshift generator, so the test needs no extra crate.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
}

/// The child's entry point: this test, started again with [`CHILD`] set.
#[test]
#[ignore = "the child process of a_killed_writer_always_reopens_old_or_new_whole"]
fn kill_real_writer_child() {
    if let Some(dir) = std::env::var_os(CHILD) {
        write_until_killed(Path::new(&dir));
    }
}

#[test]
#[ignore = "real disk, a child process per round: run by hand on the file system to check"]
fn a_killed_writer_always_reopens_old_or_new_whole() {
    let rounds = env_u64("TAPESTRY_KILL_ROUNDS", 200);
    let mut rng = Rng(env_u64("TAPESTRY_KILL_SEED", 0x5eed) | 1);
    let default = if cfg!(any(target_vendor = "apple", windows)) {
        std::env::temp_dir()
    } else {
        PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
    };
    let parent = std::env::var_os("TAPESTRY_KILL_DIR").map_or(default, PathBuf::from);
    let dir = parent.join(format!("kill-real-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let exe = std::env::current_exe().unwrap();
    let (mut acked, mut at_old, mut at_new, mut commits) = (0u64, 0u64, 0u64, 0u64);
    let began = Instant::now();
    for round in 1..=rounds {
        let mut child = Command::new(&exe)
            .args([
                "kill_real_writer_child",
                "--exact",
                "--ignored",
                "--nocapture",
            ])
            .env(CHILD, &dir)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let stdout = child.stdout.take().unwrap();
        let reader = std::thread::spawn(move || {
            BufReader::new(stdout)
                .lines()
                .map_while(Result::ok)
                .filter_map(|l| l.strip_prefix("C ").map(|n| n.parse::<u64>().unwrap()))
                .last()
        });
        // 2 to 300 ms: through open, the log's creation, and every step of a commit.
        std::thread::sleep(Duration::from_micros(2_000 + rng.next() % 298_000));
        child.kill().unwrap();
        assert!(
            !child.wait().unwrap().success(),
            "round {round}: the writer was killed"
        );
        if let Some(n) = reader.join().unwrap() {
            commits += n - acked;
            acked = n;
        }
        let (store, _) = match Store::open_at(&dir, opts()) {
            Ok(opened) => opened,
            // Killed before the project's creation was complete.
            Err(OpenError::NotAProject) if acked == 0 => continue,
            Err(e) => panic!("round {round}: reopening: {e:?}"),
        };
        let (session, meta) = (named(&store, "session.json"), named(&store, "meta.json"));
        assert_eq!(
            session, meta,
            "round {round}: the two files of one commit disagree"
        );
        let n = session.unwrap_or(0);
        assert!(
            n == acked || n == acked + 1,
            "round {round}: reopened at {n}, last acknowledged {acked}: neither old nor new"
        );
        if n == acked {
            at_old += 1;
        } else {
            at_new += 1;
        }
        let records: Vec<u64> = match store.committed(&log()) {
            Ok(records) => records
                .map(|r| {
                    let r =
                        r.unwrap_or_else(|e| panic!("round {round}: a committed record: {e:?}"));
                    String::from_utf8(r.payload).unwrap().parse().unwrap()
                })
                .collect(),
            // Killed before the log's creation was committed.
            Err(_) => Vec::new(),
        };
        assert_eq!(
            records,
            (1..=n).collect::<Vec<_>>(),
            "round {round}: the committed log"
        );
        acked = n;
        store.close().unwrap();
    }
    println!(
        "{rounds} rounds in {:.1} s: {at_old} reopened at the last acknowledged commit, {at_new} at the one in \
         flight; {commits} commits acknowledged",
        began.elapsed().as_secs_f64()
    );
    // A writer that fails on its own before committing anything would
    // otherwise pass every round unseen.
    assert!(
        commits > 0 && at_old + at_new > 0,
        "no commit was ever acknowledged: the writer fails before committing"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
