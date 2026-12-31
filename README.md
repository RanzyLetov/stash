# stash

`stash` is a Wayland clipboard history manager written in Rust. It watches the regular clipboard through the compositor's data-control protocol, stores text, copied file lists, and images in a local [redb](https://github.com/cberner/redb) database, and keeps image payloads on disk in the XDG cache directory. The project ships as a single CLI binary with no GUI layer or bundled fonts.

## Description

The Wayland adapter in [crates/stash-wayland/src/lib.rs](crates/stash-wayland/src/lib.rs) reacts to clipboard changes and exposes the offered payloads as neutral text, file-list, and image candidates. The core applies format priority, validation, size limits, and routes the payload to the matching storage path in [crates/stash-core/src/store.rs](crates/stash-core/src/store.rs). Text is stored verbatim. Copied files are parsed from URI lists and stored as paths. Images and screenshots are written to a cache directory, with their paths recorded in the database. The shared CLI in [crates/stash-app/src/lib.rs](crates/stash-app/src/lib.rs) reads the same database while the watcher is running.

History entries expire after two weeks. Startup cleanup removes expired entries, trims old entries when the history exceeds 1,000 items, enforces a 200 MiB limit on stored images, and deletes orphaned image files. Deleting an entry also deletes its image file.

## Techniques

- **Native Wayland clipboard monitoring.** The Wayland backend uses the `wlr-data-control` or `ext-data-control` protocol instead of polling or shelling out to `wl-copy`. This is implemented through [wl-clipboard-rs](https://github.com/ruuda/wl-clipboard-rs) and isolated in its own workspace crate.
- **Core/backend separation.** The core crate owns storage, ingest policy, format priority, and the watch loop. It defines the `ClipboardBackend`, `ClipboardWatch`, `ClipboardOffer`, and `CancelToken` contracts in [crates/stash-core/src/backend.rs](crates/stash-core/src/backend.rs). Platform adapters only translate native clipboard events into neutral `ClipboardFormat` candidates and lazy payload streams, so another platform can be added without touching the core. The core has no dependency on Wayland libraries or signal handling.
- **Format negotiation.** Each clipboard offer is handled in priority order in [crates/stash-core/src/ingest.rs](crates/stash-core/src/ingest.rs): file lists, then images, then text. Supported formats include `text/uri-list`, `x-special/gnome-copied-files`, `image/png`, `image/jpeg`, `image/webp`, `image/bmp`, and `text/plain` ([MDN: MIME types](https://developer.mozilla.org/en-US/docs/Web/HTTP/Guides/MIME_types)).
- **Percent-decoding file URIs.** File paths from clipboard URI lists are decoded, including spaces and non-ASCII characters, with a small local decoder rather than a URL parsing dependency ([MDN: Percent-encoding](https://developer.mozilla.org/en-US/docs/Glossary/Percent-encoding)).
- **Bounded clipboard reads.** Text and URI-list payloads use [`Read::take`](https://doc.rust-lang.org/std/io/trait.Read.html#method.take) with a 1 MiB limit and a small initial buffer. Image payloads are streamed in fixed-size chunks to a temporary `.part` file with a 20 MiB limit and an incremental hash instead of buffering the whole image in memory.
- **Format validation before storage.** Image payloads are checked against file signatures for PNG, JPEG, WebP, and BMP from the first bytes before a staging file is created.
- **Consecutive duplicate detection.** A cached hash of the latest entry in the `last_hash` table is checked with a read transaction before taking the write lock or creating image files, avoiding deserialization of the previous entry for every clipboard event. Per-entry hashes in the `entry_hashes` table use image bytes for images and serialized content for other kinds.
- **In-place database migration.** The database opens older layouts without a separate migration tool. It checks for legacy `u16` entry IDs read-only, recreates the entries table with `u64` keys, and creates or backfills missing metadata tables in a single write transaction.
- **Multi-process database access.** The database is opened with redb's `ConcurrencyMode::MultiWriter`, allowing the watcher and CLI commands to share one database file with serialized write transactions. The redb page cache is capped at 16 MiB so the long-running watcher cannot grow its memory use up to redb's 1 GiB default.
- **Metadata tables for cleanup and filtering.** Expiration timestamps are mirrored in an `expirations` table, image paths with sizes in an `images` table, and entry kinds in a `kinds` table, so expiration checks, quota enforcement, orphan sweeps, clearing, and kind-filtered reads avoid scanning and deserializing every entry or calling `fs::metadata` inside write transactions. Startup cleanup checks these tables read-only first and opens a write transaction only when work is needed.
- **Kind-filtered CLI output.** `--list` and `--get` accept `--kind <text|files|images>`; kinds can be combined with commas, and `--get` applies its index range after filtering so it prints the newest matching entries.
- **Crash-safe image handling.** Images are staged in a temporary file and renamed into place before the database transaction is committed. Failed or duplicate inserts remove the file, and an orphan sweep at watcher startup removes files that are not referenced by any entry.
- **Graceful shutdown.** [signal-hook](https://github.com/vorner/signal-hook) is wired in the binary's platform bootstrap, not in the core. It listens for `SIGINT` and `SIGTERM` on a background thread and calls `CancelToken::cancel` on the active backend.
- **Buffered CLI output and ordered reads.** Listings use `BufWriter`, reverse iteration for newest-first ordering, and range seeks to fetch indexed slices without buffering the whole table.
- **Single-line previews without full allocation.** Previews collapse whitespace and truncate to 80 characters while walking the text character by character.

## Libraries and external references

- [redb 5.0.1](https://github.com/cberner/redb) — embedded ACID key-value database in pure Rust, used with multi-writer concurrency.
- [wl-clipboard-rs 0.9.5](https://github.com/ruuda/wl-clipboard-rs) — Wayland clipboard client for data-control protocols.
- [postcard 1.2.0](https://github.com/jamesmunns/postcard) — compact binary serialization format for [serde](https://serde.rs/) types, used for database entry values.
- [serde 1.0.230](https://serde.rs/) and [serde_json 1.0](https://docs.rs/serde_json) — derive serialization and JSON storage for file lists.
- [signal-hook 0.3.18](https://github.com/vorner/signal-hook) — safe Unix signal handling.
- [XDG Base Directory specification](https://specifications.freedesktop.org/basedir-spec/latest/) — cache path resolution implemented in [crates/stash/src/platform.rs](crates/stash/src/platform.rs).
- Rust 2024 edition with thin LTO, single codegen unit, `panic = "abort"`, and symbol stripping configured for release builds in [Cargo.toml](Cargo.toml).

## Project structure

```text
stash/
├── .gitignore
├── Cargo.lock
├── Cargo.toml                 # workspace
├── README.md
└── crates/
    ├── stash-core/            # platform-independent core
    │   └── src/
    │       ├── backend.rs     # clipboard contracts
    │       ├── ingest.rs      # format priority, validation, limits
    │       ├── paths.rs       # injected database/images paths
    │       ├── store.rs       # redb storage, migrations, cleanup, previews
    │       └── watch.rs       # watch loop
    ├── stash-app/             # shared CLI: parsing, dispatch, output
    │   └── src/lib.rs
    ├── stash-wayland/         # Wayland compatibility layer
    │   └── src/lib.rs         # wl-clipboard-rs adapter
    └── stash/                 # Linux binary, bootstrap, paths/signals
        └── src/
            ├── main.rs
            └── platform.rs
```

- **`stash-core`** is platform-independent: redb storage, migrations, cleanup, previews, ingest policy, and the watch loop. Paths are passed in through `Paths`; it does not read environment variables, install signals, or depend on `wl-clipboard-rs`/`signal-hook`.
- **`stash-wayland`** implements the clipboard contracts for Wayland, maps offered MIME types to neutral formats, opens payload streams, reports protocol errors, and exposes the watcher cancel token. The binary selects it through the default `backend-wayland` Cargo feature.
- **`stash-app`** is the shared platform-independent CLI layer: argument parsing, command dispatch, and outcome printing. Platform binaries implement its `Platform` trait (`paths`, `backend`, `install_signal_cancel`), so other repositories can reuse the same CLI with a different clipboard backend.
- **`stash`** is the Linux binary: XDG path resolution, signal wiring, and backend selection in [crates/stash/src/platform.rs](crates/stash/src/platform.rs).
- **Runtime directories** are created outside the repository in the XDG cache location: `$XDG_CACHE_HOME/stash/clipboard.redb` for the database and `$XDG_CACHE_HOME/stash/images/` for stored images.

### Adding another clipboard backend

1. Create a crate that implements `ClipboardBackend`, `ClipboardWatch`, `ClipboardOffer`, and `CancelToken` from `stash-core::backend`.
2. Map the platform's native clipboard formats to `ClipboardFormat` values and return lazy readers from `receive`; leave priority, limits, validation, deduplication, and storage to the core.
3. Add the crate and a Cargo feature in the binary, then wire the backend selection in `crates/stash/src/platform.rs`. Platform-specific paths and shutdown hooks belong in the binary/platform layer.
4. Add a fake in-memory backend test if the ingest path changes; existing ingest and watch tests in `stash-core` run without Wayland.

## Usage

```sh
stash --daemon                             # watch the clipboard
stash --list                               # all entries
stash --list --kind text                   # only text entries
stash --list --kind files,images           # files and images together
stash --get 0 20 --kind text               # newest 20 text entries
stash --get 0 20 --kind files,images       # newest 20 files and images
stash --get-id <id>                        # print one entry
stash --delete <id>                        # delete one entry
stash --clear                              # delete all entries
```

The clipboard watcher starts only with `--daemon`; running `stash` without arguments prints the usage text. Without `--kind`, all entry kinds are included. For `--get`, indices are zero-based and follow the filtered newest-first list. `images` includes all stored images and screenshots.
