# stash

A lightweight clipboard history manager for Wayland. It watches clipboard changes natively, saves text entries to a local [redb](https://github.com/cberner/redb) database, and provides a small CLI for browsing and managing the history.

## Features

- Native Wayland clipboard watching via `wl-clipboard-rs` (`ext-data-control` or `wlr-data-control` protocol)
- Saves only plain text (`text/plain;charset=utf-8` and `text/plain`)
- Ignores images, binary data, invalid UTF-8, empty/whitespace-only strings, and text larger than 1 MiB
- Deduplicates consecutive identical clipboard values
- Automatic cleanup on watcher startup:
  - removes expired entries (`expires_at <= now`)
  - if more than 1000 entries remain, removes the 300 oldest
- Safe concurrent access: `--list`, `--get`, `--get-id`, `--delete`, and `--clear` work while the watcher is running
- Clean shutdown on `Ctrl+C` / `SIGTERM`

## Requirements

- Linux with a Wayland session
- A compositor supporting `wlr-data-control` or `ext-data-control`
- Rust toolchain (edition 2024)

## Build and install

```bash
cargo build --release
install -m 755 target/release/stash /usr/local/bin/stash
```

## Usage

```text
stash                       watch the Wayland clipboard and save text
stash --list                list all saved entries
stash --get <start> <end>   print entries with indices in [start, end)
stash --get-id <id>         print the entry with the given id
stash --delete <id>         delete an entry by id
stash --clear               delete all entries
```

### Examples

Start the background watcher:

```bash
stash
```

List history (newest first, format `<id>\t<one-line preview>`):

```bash
stash --list
```

`--get` uses 0-based indices in the same newest-first order as `--list`, not entry IDs. The range is `[start, end)`:

```bash
stash --get 0 20
```

Fetch a single entry by its ID (the first column of `--list`):

```bash
stash --get-id 42
```

Delete a single entry by its ID:

```bash
stash --delete 42
```

Delete all entries:

```bash
stash --clear
```

`--list` shows entries newest first, with a one-line preview of each entry: whitespace and newlines are collapsed, and previews longer than 80 characters are truncated with `…`. `--get` and `--get-id` print the full content as `<id>::<content>`.

## Database

The database is stored in the user's cache directory:

```text
$XDG_CACHE_HOME/stash/clipboard.redb
```

If `XDG_CACHE_HOME` is unset, not absolute, or empty, it falls back to `$HOME/.cache/stash/clipboard.redb`, and finally to the system temporary directory if neither variable is available. The path is resolved at runtime in `src/db.rs`.

Entries contain:

```rust
pub struct Entry {
    pub id: u64,
    pub kind: String,
    pub content: String,
    pub expires_at: u64,
}
```

Each entry is serialized with `postcard` and stored in the `entries` redb table. Expiration timestamps are mirrored in an `expirations` metadata table so cleanup can prune entries without deserializing their contents, and `last_hash` caches the latest entry's content hash so consecutive duplicate detection does not deserialize the previous entry.

## Autostart

You can start the watcher from your compositor's autostart configuration. For Hyprland, add to `hyprland.conf`:

```ini
exec-once = /usr/local/bin/stash
```

## Project structure

```text
src/
  main.rs      entry point and top-level error handling
  cli.rs       argument parsing and command dispatch
  db.rs        redb storage, cleanup, previews, and database tests
  wayland.rs   Wayland clipboard watcher and signal handling
```

## Development

```bash
cargo fmt
cargo clippy --all-targets -- -D warnings
cargo test
```
