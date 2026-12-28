# stash

`stash` is a Wayland clipboard history manager written in Rust. It watches the regular clipboard through the compositor's data-control protocol, stores text, copied file lists, and images in a local [redb](https://github.com/cberner/redb) database, and keeps image payloads on disk in the XDG cache directory. The project ships as a single CLI binary with no GUI layer or bundled fonts.

## Description

The watcher in [src/wayland.rs](src/wayland.rs) reacts to clipboard changes, inspects the offered MIME types, and routes the payload to the matching storage path in [src/db.rs](src/db.rs). Text is stored verbatim. Copied files are parsed from URI lists and stored as paths. Images and screenshots are written to a cache directory, with their paths recorded in the database. The CLI in [src/cli.rs](src/cli.rs) reads the same database while the watcher is running.

History entries expire after two weeks. Startup cleanup removes expired entries, trims old entries when the history exceeds 1,000 items, enforces a 200 MiB limit on stored images, and deletes orphaned image files. Deleting an entry also deletes its image file.

## Techniques

- **Native Wayland clipboard monitoring.** The watcher uses the `wlr-data-control` or `ext-data-control` protocol instead of polling or shelling out to `wl-copy`. This is implemented through [wl-clipboard-rs](https://github.com/ruuda/wl-clipboard-rs).
- **MIME-type negotiation.** Each clipboard offer is inspected and handled in priority order: file lists, then images, then text. Supported formats include `text/uri-list`, `x-special/gnome-copied-files`, `image/png`, `image/jpeg`, `image/webp`, `image/bmp`, and `text/plain` ([MDN: MIME types](https://developer.mozilla.org/en-US/docs/Web/HTTP/Guides/MIME_types)).
- **Percent-decoding file URIs.** File paths from clipboard URI lists are decoded, including spaces and non-ASCII characters, with a small local decoder rather than a URL parsing dependency ([MDN: Percent-encoding](https://developer.mozilla.org/en-US/docs/Glossary/Percent-encoding)).
- **Bounded clipboard reads.** Payload reads use [`Read::take`](https://doc.rust-lang.org/std/io/trait.Read.html#method.take) with format-specific limits (1 MiB for text and URI lists, 20 MiB for images) so a large clipboard payload cannot grow memory without bound.
- **Format validation before storage.** Image payloads are checked against file signatures for PNG, JPEG, WebP, and BMP before they are written to disk.
- **Consecutive duplicate detection.** A cached hash of the latest entry in the `last_hash` table avoids deserializing the previous entry for every clipboard event. Per-entry hashes in the `entry_hashes` table use image bytes for images and serialized content for other kinds.
- **In-place database migration.** The database opens older layouts without a separate migration tool. It detects legacy `u16` entry IDs, recreates the entries table with `u64` keys, and creates missing metadata tables on startup.
- **Multi-process database access.** The database is opened with redb's `ConcurrencyMode::MultiWriter`, allowing the watcher and CLI commands to share one database file with serialized write transactions.
- **Metadata tables for cleanup.** Expiration timestamps are mirrored in an `expirations` table so expired and oldest entries can be removed without scanning and deserializing every entry.
- **Crash-safe image handling.** Image files are written before the database transaction is committed. Failed or duplicate inserts remove the file, and an orphan sweep at watcher startup removes files that are not referenced by any entry.
- **Graceful shutdown.** [signal-hook](https://github.com/vorner/signal-hook) listens for `SIGINT` and `SIGTERM` on a background thread and cancels the Wayland watcher through its cancel handle.
- **Buffered CLI output and ordered reads.** Listings use `BufWriter`, reverse iteration for newest-first ordering, and range seeks to fetch indexed slices without buffering the whole table.
- **Single-line previews without full allocation.** Previews collapse whitespace and truncate to 80 characters while walking the text character by character.

## Libraries and external references

- [redb 5.0.1](https://github.com/cberner/redb) — embedded ACID key-value database in pure Rust, used with multi-writer concurrency.
- [wl-clipboard-rs 0.9.5](https://github.com/ruuda/wl-clipboard-rs) — Wayland clipboard client for data-control protocols.
- [postcard 1.2.0](https://github.com/jamesmunns/postcard) — compact binary serialization format for [serde](https://serde.rs/) types, used for database entry values.
- [serde 1.0.230](https://serde.rs/) and [serde_json 1.0](https://docs.rs/serde_json) — derive serialization and JSON storage for file lists.
- [signal-hook 0.3.18](https://github.com/vorner/signal-hook) — safe Unix signal handling.
- [XDG Base Directory specification](https://specifications.freedesktop.org/basedir-spec/latest/) — cache path resolution implemented directly in [src/db.rs](src/db.rs).
- Rust 2024 edition with thin LTO, single codegen unit, `panic = "abort"`, and symbol stripping configured for release builds in [Cargo.toml](Cargo.toml).

## Project structure

```text
stash/
├── .gitignore
├── Cargo.lock
├── Cargo.toml
├── README.md
└── src/
```

- **`src/`** contains the Rust source split into four modules: [src/main.rs](src/main.rs) for process startup and error output, [src/cli.rs](src/cli.rs) for argument parsing and command dispatch, [src/db.rs](src/db.rs) for redb storage, migrations, cleanup, and previews, and [src/wayland.rs](src/wayland.rs) for the Wayland watcher, MIME handling, and signal integration.
- **Runtime directories** are created outside the repository in the XDG cache location: `$XDG_CACHE_HOME/stash/clipboard.redb` for the database and `$XDG_CACHE_HOME/stash/images/` for stored images.
