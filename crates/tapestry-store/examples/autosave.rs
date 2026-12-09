//! An autosave loop: a session file, an edit log and one sample.
//!
//! `cargo run --example autosave -- <folder>`. The folder must be on an
//! allowed local volume: not tmpfs, a network share or a sync folder.
use std::path::Path;

use tapestry_store::{
    AppInfo, BlobExt, BlobStore, DEFAULT_HORIZON, FilePath, LogName, OpenError, OpenOptions, Store,
};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let dir = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "autosave-project".to_owned());
    let opts = OpenOptions::read_write(AppInfo::new("autosave-example", "0.1.0"));
    let mut store = match Store::open_at(Path::new(&dir), opts.clone()) {
        Ok((store, report)) => {
            println!("opened: {report:?}");
            store
        }
        Err(OpenError::NotAProject) => Store::create_at(Path::new(&dir), opts)?,
        Err(e) => return Err(e.into()),
    };
    let log = LogName::new("logs/edits.log")?;
    if store.manifest().log(&log).is_none() {
        let mut c = store.begin();
        c.create_log(log.clone());
        store.commit(c)?;
    }
    for record in store.uncommitted(&log)? {
        println!("replay record {}", record.seq); // re-apply it to the model
    }
    let sample = store.put_blob(&BlobStore::new("audio")?, &BlobExt::new("wav")?, b"RIFF")?;
    for tick in 0..3 {
        let seq = store.append(&log, format!("{{\"tick\":{tick}}}").as_bytes())?;
        let mut c = store.begin();
        c.write_file(
            FilePath::new("session.json")?,
            format!("{{\"tick\": {tick}}}\n").into_bytes(),
        )
        .commit_log(log.clone(), seq)
        .add_blob(sample.clone())
        .apply_horizon(&store, DEFAULT_HORIZON);
        println!("autosave {tick}: {:?}", store.commit(c)?);
    }
    store.close()?;
    Ok(())
}
