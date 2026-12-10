# Changelog

Tapestry is pre-1.0: a minor release may change the public API. Each such change is listed here.

## 0.1.0 (unreleased)

### Added

- `tapestry-store`: crash-safe storage for document projects. Atomic multi-file commits, content-addressed blobs with a
  trash and garbage collection, append-only logs, a writer lock, export, and healing on open. The on-disk format is
  documented in `crates/tapestry-store/FORMAT.md`.
- A simulated file system with power cuts, a full disk and failed flushes at every step, used by the crash tests.
- A real-disk kill test (`tests/kill_real.rs`, ignored by default): a writer process killed at random while it commits, and
  every reopen whole at the old or the new commit.
- A folder marked excluded from file-provider sync (`com.apple.fileprovider.ignore#P`, set for a folder kept out of
  iCloud and by Cargo on its build folders) is no longer refused as a sync folder; other file-provider attributes still are.
- The simulator can refuse the names Windows refuses (`SimConfig::name_rules`, `NameRules::Windows`): reserved device
  names, the characters `< > : " / \ | ? *` and control characters, a trailing space or period, and components over 255
  UTF-16 units. The store's tests run a full project and every crash's healing under these rules.

### Fixed

- Windows: a rename's buffer size now counts the terminating NUL after the target name. Without it, at some path lengths
  NTFS read past the name and created a target named after the path plus stray bytes. The size is computed in one
  function, tested at every name length on every platform, and a real-disk test renames across 160 name lengths.
