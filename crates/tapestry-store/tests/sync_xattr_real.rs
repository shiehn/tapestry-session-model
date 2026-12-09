//! macOS, on the real disk: a folder marked excluded from file-provider sync
//! (`com.apple.fileprovider.ignore#P`) is an ordinary local folder, and the
//! store opens a project in it; a folder carrying another file-provider
//! attribute is a sync folder, and a read-write open is refused. The
//! attributes are set with the system's `xattr` tool.
#![cfg(all(target_vendor = "apple", feature = "real-io"))]

use std::path::{Path, PathBuf};
use std::process::Command;

use tapestry_store::io::SyncMarker;
use tapestry_store::{AppInfo, OpenError, OpenOptions, Refusal, Store};

fn opts() -> OpenOptions {
    OpenOptions::read_write(AppInfo::new("sync-xattr-test", "0.0.0"))
}

fn mark(dir: &Path, name: &str) {
    let ok = Command::new("xattr")
        .args(["-w", name, "1"])
        .arg(dir)
        .status()
        .expect("the xattr tool")
        .success();
    assert!(ok, "xattr -w {name}");
}

fn folder(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("tapestry-xattr-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn a_folder_excluded_from_sync_is_not_a_sync_folder() {
    let parent = folder("excluded");
    mark(&parent, "com.apple.fileprovider.ignore#P");
    let project = parent.join("project");
    Store::create_at(&project, opts())
        .expect("created in a folder excluded from sync")
        .close()
        .unwrap();
    let (store, _) = Store::open_at(&project, opts()).expect("reopened read-write");
    store.close().unwrap();
    std::fs::remove_dir_all(&parent).unwrap();
}

#[test]
fn another_file_provider_attribute_still_marks_a_sync_folder() {
    let parent = folder("synced");
    let project = parent.join("project");
    Store::create_at(&project, opts()).unwrap().close().unwrap();
    mark(&parent, "com.apple.fileprovider.fpfs#P");
    match Store::open_at(&project, opts()) {
        Err(OpenError::Refused(Refusal::SyncFolder(SyncMarker::Xattr(name)))) => {
            assert_eq!(name, "com.apple.fileprovider.fpfs#P");
        }
        other => panic!("read-write open in a sync folder: {:?}", other.map(|_| ())),
    }
    std::fs::remove_dir_all(&parent).unwrap();
}
