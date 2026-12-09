# tapestry-store on-disk format, version 1

This document is normative. Another program can read, verify and recover a
project from it without using this crate. Every JSON file described here is
canonical JSON; see "Canonical JSON" below.

## Layout

```text
<project>/
  .tapestry/
    manifest.json                current manifest (the truth)
    manifest.prev.json           hard link to the manifest before the current one
    lock                         writer record; empty after a clean close
    journal/
      f/<sha256>                 hard links to named-file versions, by content hash
      l/<logkey>-<sha256>        hard links to log files, by committed-prefix hash
      m/<generation>.json        hard links to manifests; generation is 20 digits
    trash/<entry>/origin.json    where the item came from
    trash/<entry>/item           the item itself
    cache/                       never truth; may be deleted at any time
  <store>/<sha256>.<ext>         blobs
  <named files>                  any relative path not under .tapestry
  <logs>                         any relative path not under .tapestry
```

- `<sha256>` is 64 lowercase hex digits.
- `<logkey>` is the first 16 hex digits of the SHA-256 of the log's name in
  UTF-8.
- `<entry>` is `<unix milliseconds, 13 digits>-<counter, 10 digits>`.

## Temporary files

A temporary is created beside its target and renamed over it. Its name is:

```text
.<target file name>.~tps.<generation>.<nonce>
```

Any path component that contains `.~tps.` is a temporary.

- A reader ignores temporaries.
- A writer may delete them once it has recorded a manifest whose generation
  is higher than every `<generation>` it has seen in a temporary name.

## Manifest

```json
{
  "blobs": { "audio": { "<sha256>.wav": { "size": 1048576 } } },
  "checksum": "sha256:<hex>",
  "files": { "session.json": { "sha256": "<hex>", "size": 4096 } },
  "format": "tapestry-store",
  "format_version": 1,
  "generation": 42,
  "logs": {
    "logs/edits.log": {
      "bytes": 18311, "first_seq": 1001, "last_seq": 1974, "sha256": "<hex>"
    }
  },
  "writer": { "crate_version": "0.1.0" }
}
```

- **`checksum`** is `sha256:` followed by the SHA-256 of the canonical encoding
  of the same object with the `checksum` member removed. The encoding includes
  its final newline.
- **A log with no committed records** has `bytes` 0, `first_seq` and
  `last_seq` null, and `sha256` equal to the SHA-256 of no bytes.
- **Format version:** a reader refuses a manifest whose `format_version` is
  higher than it knows.
- **Generations** are never reused. A new manifest gets one more than the
  highest generation found in `manifest.json`, `manifest.prev.json`, the names
  in `journal/m/`, and the names of temporaries.

## Verifying a manifest

A manifest verifies when all of the following hold:

1. It parses, its `format` is `tapestry-store`, its version is known, and its
   `checksum` matches.
2. Every named file has the recorded size and SHA-256, either at its path or
   at `journal/f/<sha256>`.
3. Every log's first `bytes` bytes, either at its path or at
   `journal/l/<logkey>-<sha256>`, hash to `sha256`, consist only of complete
   valid lines, and run from `first_seq` to `last_seq`.

Blobs do not take part in verification. A blob that is missing or has the
wrong size is reported as missing media. A blob's hash is checked when it is
read.

**Order of reading:** try `manifest.json` first, then `manifest.prev.json`.
If neither verifies, the project can only be read in recovery mode.

## Log lines

```text
<seq> <crc> <payload>\n
```

| Part | Format |
|---|---|
| `<seq>` | Decimal, with no leading zeros. Each line is exactly one more than the line before it. |
| `<crc>` | The CRC-32C (Castagnoli, RFC 3720) of the bytes `<seq> <payload>`, as 8 lowercase hex digits. |
| `<payload>` | Any bytes except LF. |

- **Committed prefix:** the first `bytes` bytes of the file, as recorded in
  the manifest. Lines after it are the uncommitted tail.
- **Torn line:** a final line with no LF.
- **Broken line:** a line that ends in LF but has a bad CRC, bad syntax or a
  wrong sequence number.

## Trash

`origin.json` has these members:

| Member | Meaning |
|---|---|
| `at_ms` | When the entry was made, in Unix milliseconds. |
| `kind` | One of `blob`, `file`, `log-tail` or `manifest`. |
| `path` | The original path, percent-encoded (see below). |
| `sha256` | The SHA-256 of the item. |
| `size` | The size of the item in bytes. |
| `log` | For `log-tail` entries only: the log the tail came from. |
| `from_seq` | For `log-tail` entries only: the first sequence number in the tail. |

**Path encoding.** Raw path bytes are used: bytes on Unix, WTF-8 on Windows.
Every byte outside `A-Z a-z 0-9 . _ ~ - /` is written as `%XX` in uppercase
hex. This includes `%` itself.

## Lock file

**While a writer holds the project:** the file holds canonical JSON with the
members `app`, `app_version`, `crate_version`, `host`, `opened_at_ms` and
`pid`.

**After a clean close:** the file is empty.

**On a later open:** a non-empty file means the last writer died while
holding the lock. The lock itself is an OS advisory lock on this file.

## Canonical JSON

| Element | Rule |
|---|---|
| Encoding and layout | UTF-8, 2-space indentation, one member or element per line, separator `": "`, and exactly one final newline. |
| Empty containers | Written as `{}` and `[]`. |
| Keys | Sorted by Unicode code point. Duplicate keys are an error. |
| Strings | Escape only `"`, `\` and characters below U+0020. Use `\b \f \n \r \t`; otherwise `\u00xx` in lowercase hex. |
| Integers | From -2^63 to 2^64-1, with no leading zeros and no `+`. |
| Floats | Finite only, using the shortest digits that round-trip. If 1e-6 <= abs(x) < 1e21, written in positional form with at least one digit after the point; otherwise written as `d.ddde-7` or `de21`. -0.0 is written `0.0`. |
