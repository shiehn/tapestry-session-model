//! Helpers shared by the integration tests: options, names, logical
//! snapshots of a project, and the crash-check harness.
//!
//! Every test file includes this module, and none uses all of it.
#![allow(dead_code)]

use std::collections::BTreeMap;

use tapestry_store::sim::{CheckReport, CrashPolicy, SimIo, check_every_crash};
use tapestry_store::{
    AppInfo, BlobExt, BlobId, BlobStore, Commit, CommitOutcome, FilePath, LogName, Manifest, Mode,
    OpenOptions, Store,
};

/// A little more than the default 24-hour grace period, in milliseconds.
pub const DAY_PLUS_MS: u64 = 25 * 60 * 60 * 1000;

/// One log record: its sequence number and payload.
pub type Rec = (u64, Vec<u8>);

/// Records per log, keyed by the log's path.
pub type Records = BTreeMap<String, Vec<Rec>>;

/// A check on the raw folder of a crash state, made before opening it.
pub type RawCheck<'a> = &'a dyn Fn(&SimIo) -> Result<(), String>;

/// A check on the store opened from a crash state.
pub type StoreCheck<'a> = &'a dyn Fn(&Store<SimIo>) -> Result<(), String>;

// ───────────────────────── Options and names ─────────────────────────

pub fn rw() -> OpenOptions {
    OpenOptions::read_write(AppInfo::new("tests", "1.0"))
}

pub fn ro() -> OpenOptions {
    OpenOptions::read_only(AppInfo::new("tests", "1.0"))
}

pub fn fp(s: &str) -> FilePath {
    FilePath::new(s).expect("a valid file path")
}

pub fn ln(s: &str) -> LogName {
    LogName::new(s).expect("a valid log name")
}

pub fn audio() -> BlobStore {
    BlobStore::new("audio").expect("a valid store name")
}

pub fn wav() -> BlobExt {
    BlobExt::new("wav").expect("a valid extension")
}

/// Exhaustive up to 16 bits per crash point, 64 samples above that.
pub fn sampled_policy() -> CrashPolicy {
    CrashPolicy {
        samples: 64,
        ..CrashPolicy::default()
    }
}

// ───────────────────────── Store shortcuts ─────────────────────────

/// Creates a project in `io`.
pub fn create(io: &SimIo) -> Store<SimIo> {
    Store::create(io.clone(), rw()).expect("create")
}

/// Opens the project in `io` read-write.
pub fn open(io: &SimIo) -> Store<SimIo> {
    Store::open(io.clone(), rw()).expect("open").0
}

/// Opens the project in `io` and closes it again, letting it heal.
pub fn reopen(io: &SimIo) {
    drop(open(io));
}

/// Builds a commit with `f`, makes it, and returns the generation.
pub fn commit(store: &mut Store<SimIo>, f: impl FnOnce(&mut Commit)) -> u64 {
    let mut c = Commit::new();
    f(&mut c);
    match store.commit(c).expect("commit") {
        CommitOutcome::Committed { generation, .. } => generation,
        CommitOutcome::Unchanged => store.generation(),
    }
}

// ───────────────────────── Logical snapshots ─────────────────────────

/// What a project means, ignoring its generation: named files, listed blobs
/// and committed records.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Snapshot {
    pub files: BTreeMap<String, Vec<u8>>,
    pub blobs: BTreeMap<BlobId, u64>,
    pub committed: Records,
}

pub fn committed_records(store: &Store<SimIo>, log: &LogName) -> Result<Vec<Rec>, String> {
    let iter = store
        .committed(log)
        .map_err(|e| format!("log {log}: committed prefix: {e}"))?;
    iter.map(|r| {
        r.map(|r| (r.seq.0, r.payload))
            .map_err(|e| format!("log {log}: {e}"))
    })
    .collect()
}

pub fn uncommitted_records(store: &Store<SimIo>, log: &LogName) -> Result<Vec<Rec>, String> {
    Ok(store
        .uncommitted(log)
        .map_err(|e| format!("log {log}: tail: {e}"))?
        .into_iter()
        .map(|r| (r.seq.0, r.payload))
        .collect())
}

pub fn uncommitted_seqs(store: &Store<SimIo>, log: &LogName) -> Result<Vec<u64>, String> {
    Ok(uncommitted_records(store, log)?
        .into_iter()
        .map(|r| r.0)
        .collect())
}

pub fn snapshot(store: &Store<SimIo>) -> Result<Snapshot, String> {
    let mut files = BTreeMap::new();
    for (path, _) in store.manifest().files() {
        let bytes = store
            .read_file(path)
            .map_err(|e| format!("read {path}: {e}"))?;
        files.insert(path.as_str().to_owned(), bytes);
    }
    let blobs = store
        .manifest()
        .blobs()
        .map(|(id, size)| (id.clone(), size))
        .collect();
    let mut committed = BTreeMap::new();
    for log in store.log_names() {
        committed.insert(log.as_str().to_owned(), committed_records(store, log)?);
    }
    Ok(Snapshot {
        files,
        blobs,
        committed,
    })
}

/// Every readable record of every log: committed, then uncommitted.
pub fn all_records(store: &Store<SimIo>) -> Result<Records, String> {
    let mut out = BTreeMap::new();
    for log in store.log_names() {
        let mut recs = committed_records(store, log)?;
        recs.extend(uncommitted_records(store, log)?);
        out.insert(log.as_str().to_owned(), recs);
    }
    Ok(out)
}

/// The last committed sequence number of `log` in a snapshot.
pub fn last_seq(snap: &Snapshot, log: &str) -> Option<u64> {
    snap.committed.get(log).and_then(|r| r.last()).map(|r| r.0)
}

/// The snapshot and every readable record, from a read-only open, which
/// writes nothing.
pub fn read_only_view(io: &SimIo) -> (Snapshot, Records) {
    let (s, report) = Store::open(io.clone(), ro()).expect("read-only open");
    assert_eq!(s.mode(), Mode::ReadOnly, "read-only open: {report:?}");
    let snap = snapshot(&s).expect("snapshot");
    let all = all_records(&s).expect("records");
    (snap, all)
}

// ───────────────────────── Raw folder probes ─────────────────────────

/// The highest generation recorded anywhere on disk: in a readable
/// manifest, a `journal/m` name or a temporary's name.
pub fn max_generation_on_disk(io: &SimIo) -> u64 {
    let mut high = 0u64;
    for path in io.raw_files() {
        if let Some(rest) = path.strip_prefix(".tapestry/journal/m/")
            && let Some(digits) = rest.strip_suffix(".json")
            && digits.len() == 20
            && let Ok(g) = digits.parse::<u64>()
        {
            high = high.max(g);
        }
        let name = path.rsplit('/').next().unwrap_or(&path);
        if let Some(i) = name.find(".~tps.") {
            let digits: String = name[i + 6..]
                .chars()
                .take_while(char::is_ascii_digit)
                .collect();
            if let Ok(g) = digits.parse::<u64>() {
                high = high.max(g);
            }
        }
    }
    for m in [".tapestry/manifest.json", ".tapestry/manifest.prev.json"] {
        if let Some(bytes) = io.raw_read(m)
            && let Ok(manifest) = Manifest::from_bytes(&bytes)
        {
            high = high.max(manifest.generation());
        }
    }
    high
}

/// Every trash item: its entry folder name and its bytes.
pub fn trash_items(io: &SimIo) -> Vec<(String, Vec<u8>)> {
    io.raw_files()
        .into_iter()
        .filter_map(|p| {
            let dir = p
                .strip_prefix(".tapestry/trash/")?
                .strip_suffix("/item")?
                .to_owned();
            let bytes = io.raw_read(&p)?;
            Some((dir, bytes))
        })
        .collect()
}

/// Whether some trash entry holds exactly `bytes` and has its origin
/// record beside it.
pub fn in_trash(io: &SimIo, bytes: &[u8]) -> bool {
    trash_items(io).iter().any(|(dir, b)| {
        b.as_slice() == bytes && io.raw_exists(&format!(".tapestry/trash/{dir}/origin.json"))
    })
}

/// Whether the file at `path` holds `bytes`, or trash does.
pub fn kept_somewhere(io: &SimIo, path: &str, bytes: &[u8]) -> bool {
    io.raw_read(path).as_deref() == Some(bytes) || in_trash(io, bytes)
}

/// Whether the log at `log` still ends with `tail`, or trash holds it.
pub fn tail_preserved(io: &SimIo, log: &str, tail: &[u8]) -> bool {
    io.raw_read(log).is_some_and(|b| b.ends_with(tail)) || in_trash(io, tail)
}

pub fn no_raw_check(_: &SimIo) -> Result<(), String> {
    Ok(())
}

pub fn no_store_check(_: &Store<SimIo>) -> Result<(), String> {
    Ok(())
}

// ───────────────────────── The harness ─────────────────────────

/// What [`crash_check`] found.
#[derive(Debug)]
pub struct Checked {
    pub report: CheckReport,
    /// The project before the operation.
    pub old: Snapshot,
    /// The project after the operation, with no crash.
    pub new: Snapshot,
    /// Every record readable before the operation, all of them durable.
    pub old_all: Records,
}

/// Checks one crash state. Returns the index of the allowed version it
/// opened as.
///
/// `must_hold` is the version whose committed records must survive when
/// they were already in `durable`.
pub fn check_state(
    state: &SimIo,
    allowed: &[&Snapshot],
    must_hold: &Snapshot,
    durable: &Records,
    raw: RawCheck<'_>,
    after_open: StoreCheck<'_>,
) -> Result<usize, String> {
    raw(state)?;
    let floor = max_generation_on_disk(state);

    let (store, report) =
        Store::open(state.clone(), rw()).map_err(|e| format!("open failed: {e}"))?;
    if store.mode() != Mode::ReadWrite {
        return Err(format!(
            "opened in {:?} mode: {:?}",
            store.mode(),
            report.recovery
        ));
    }
    let snap = snapshot(&store)?;
    let which = allowed
        .iter()
        .position(|s| **s == snap)
        .ok_or_else(|| format!("opened as none of the allowed versions: {snap:?}"))?;

    let all = all_records(&store)?;
    for (log, recs) in &must_hold.committed {
        for r in recs {
            let was_durable = durable.get(log).is_some_and(|d| d.contains(r));
            let present = all.get(log).is_some_and(|h| h.contains(r));
            if was_durable && !present {
                return Err(format!("log {log}: committed record {} was lost", r.0));
            }
        }
    }
    after_open(&store)?;
    drop(store);

    let (mut store, report) =
        Store::open(state.clone(), rw()).map_err(|e| format!("second open failed: {e}"))?;
    if report.barriers != 0
        || !report.healed.is_empty()
        || !report.log_cuts.is_empty()
        || report.stray_temps_removed != 0
    {
        return Err(format!("the second open healed again: {report:?}"));
    }
    if snapshot(&store)? != snap {
        return Err("the project changed between two opens".to_owned());
    }

    let probe = fp("probe/after-crash.json");
    let mut c = Commit::new();
    c.write_file(probe.clone(), b"probe".to_vec());
    match store.commit(c) {
        Ok(CommitOutcome::Committed { generation, .. }) if generation > floor => {}
        Ok(o) => {
            return Err(format!(
                "probe commit {o:?}; generations on disk already reached {floor}"
            ));
        }
        Err(e) => return Err(format!("probe commit failed: {e}")),
    }
    match store.read_file(&probe) {
        Ok(b) if b == b"probe" => Ok(which),
        r => Err(format!("probe read back as {r:?}")),
    }
}

/// Runs `run` on a fork of `base` to learn the new version, then checks
/// that every crash state of `run` opens as the old or the new version.
///
/// `run` may open a store, call `settle()`, and only then start the part
/// under test.
pub fn crash_check(base: &SimIo, policy: CrashPolicy, run: &dyn Fn(&SimIo)) -> Checked {
    crash_check_with(base, policy, run, &no_raw_check, &no_store_check)
}

/// [`crash_check`] with extra checks on each crash state.
pub fn crash_check_with(
    base: &SimIo,
    policy: CrashPolicy,
    run: &dyn Fn(&SimIo),
    raw: RawCheck<'_>,
    after_open: StoreCheck<'_>,
) -> Checked {
    let (old, old_all) = read_only_view(base);
    let after = base.fork();
    after.settle();
    run(&after);
    let (new, _) = read_only_view(&after);
    let report = check_every_crash(base, policy, run, |_cut, state| {
        check_state(state, &[&old, &new], &new, &old_all, raw, after_open).map(|_| ())
    });
    report.assert_ok();
    assert!(report.states > 0, "no crash state was visited");
    Checked {
        report,
        old,
        new,
        old_all,
    }
}
