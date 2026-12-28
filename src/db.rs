use redb::{
    ConcurrencyMode, Database, ReadOnlyDatabase, ReadableDatabase, ReadableTable,
    ReadableTableMetadata, Table, TableDefinition, TableError,
};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::collections::hash_map::DefaultHasher;
use std::error::Error;
use std::ffi::OsStr;
use std::fs;
use std::hash::{Hash, Hasher};
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Entry {
    pub id: u64,
    pub kind: String,
    pub content: String,
    pub expires_at: u64,
}

#[derive(Debug, Serialize, Deserialize)]
struct LegacyEntry {
    id: u16,
    kind: String,
    content: String,
    expires_at: u64,
}

impl From<LegacyEntry> for Entry {
    fn from(entry: LegacyEntry) -> Self {
        Self {
            id: u64::from(entry.id),
            kind: entry.kind,
            content: entry.content,
            expires_at: entry.expires_at,
        }
    }
}

pub const KIND_TEXT: &str = "Text";
pub const KIND_IMAGE: &str = "Image";
pub const KIND_FILES: &str = "Files";

const ENTRIES: TableDefinition<u64, &[u8]> = TableDefinition::new("entries");
const EXPIRATIONS: TableDefinition<u64, u64> = TableDefinition::new("expirations");
const LAST_HASH: TableDefinition<u8, u64> = TableDefinition::new("last_hash");
const ENTRY_HASHES: TableDefinition<u64, u64> = TableDefinition::new("entry_hashes");
const LAST_HASH_KEY: u8 = 0;
const LEGACY_ENTRIES: TableDefinition<u16, &[u8]> = TableDefinition::new("entries");

const LIFETIME: u64 = 1209600; // 2 week

pub const MAX_ENTRIES: usize = 1000;
const REMOVE_BATCH: usize = 300;
const PREVIEW_MAX_CHARS: usize = 80;
pub const MAX_IMAGE_TOTAL_BYTES: u64 = 200 * 1024 * 1024; // 200 MiB

#[derive(Debug, Default)]
pub struct CleanupStats {
    pub expired_removed: usize,
    pub overflow_removed: usize,
    pub quota_removed: usize,
}

impl CleanupStats {
    pub fn total_removed(&self) -> usize {
        self.expired_removed + self.overflow_removed + self.quota_removed
    }
}

/// Returns the user's cache directory following the XDG Base Directory spec:
/// `$XDG_CACHE_HOME` if set to an absolute path, otherwise `$HOME/.cache`.
/// Falls back to the system temporary directory if neither is available.
fn cache_dir() -> PathBuf {
    cache_dir_from(
        std::env::var_os("XDG_CACHE_HOME").as_deref(),
        std::env::var_os("HOME").as_deref(),
        &std::env::temp_dir(),
    )
}

fn cache_dir_from(
    xdg_cache_home: Option<&OsStr>,
    home: Option<&OsStr>,
    fallback: &Path,
) -> PathBuf {
    if let Some(xdg) = xdg_cache_home.filter(|v| !v.is_empty()) {
        let path = PathBuf::from(xdg);
        if path.is_absolute() {
            return path;
        }
    }

    if let Some(home) = home.filter(|v| !v.is_empty()) {
        return PathBuf::from(home).join(".cache");
    }

    fallback.to_path_buf()
}

/// Returns the database path regardless of the current working directory.
pub fn db_path() -> PathBuf {
    cache_dir().join("stash").join("clipboard.redb")
}

/// Directory where clipboard images/screenshots are stored.
pub fn images_dir() -> PathBuf {
    cache_dir().join("stash").join("images")
}

fn db_error(path: &Path, err: impl std::fmt::Display) -> Box<dyn Error> {
    format!("failed to open database {}: {err}", path.display()).into()
}

fn db_open_error(path: &Path, err: redb::DatabaseError) -> Box<dyn Error> {
    if matches!(err, redb::DatabaseError::DatabaseAlreadyOpen) {
        return format!(
            "database {} is already open by another process; \
             stop the old stash instance and try again",
            path.display()
        )
        .into();
    }
    db_error(path, err)
}

pub fn open_db(path: &Path) -> Result<Database, Box<dyn Error>> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent).map_err(|e| db_error(path, e))?;
    }

    // MultiWriter lets the watcher and CLI commands open the database concurrently;
    // redb serializes write transactions across processes.
    let db = Database::builder()
        .set_concurrency_mode(ConcurrencyMode::MultiWriter)
        .create(path)
        .map_err(|e| db_open_error(path, e))?;

    migrate_legacy_entries(&db)?;
    ensure_expirations_table(&db)?;
    ensure_entry_hashes_table(&db)?;
    ensure_last_hash_table(&db)?;
    Ok(db)
}

fn content_hash(content: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    content.hash(&mut hasher);
    hasher.finish()
}

fn kind_bytes_hash(kind: &str, bytes: &[u8]) -> u64 {
    let mut hasher = DefaultHasher::new();
    kind.hash(&mut hasher);
    bytes.hash(&mut hasher);
    hasher.finish()
}

fn entry_hash(entry: &Entry, entry_hashes: &Table<u64, u64>) -> Result<u64, Box<dyn Error>> {
    if let Some(hash) = entry_hashes.get(entry.id)? {
        return Ok(hash.value());
    }
    // Entries created before the hashes table existed were always plain text.
    Ok(content_hash(&entry.content))
}

fn refresh_last_hash(
    entries: &Table<u64, &[u8]>,
    entry_hashes: &Table<u64, u64>,
    last_hash: &mut Table<u8, u64>,
) -> Result<(), Box<dyn Error>> {
    match entries.last()? {
        Some((_, value)) => {
            let entry: Entry = postcard::from_bytes(value.value())?;
            last_hash.insert(LAST_HASH_KEY, entry_hash(&entry, entry_hashes)?)?;
        }
        None => {
            last_hash.remove(LAST_HASH_KEY)?;
        }
    }
    Ok(())
}

/// Builds or repairs the cached hash of the latest entry.
fn ensure_last_hash_table(db: &Database) -> Result<(), Box<dyn Error>> {
    {
        let read_txn = db.begin_read()?;
        let has_cached_hash = match read_txn.open_table(LAST_HASH) {
            Ok(table) => table.get(LAST_HASH_KEY)?.is_some(),
            Err(TableError::TableDoesNotExist(_)) => false,
            Err(e) => return Err(e.into()),
        };
        if has_cached_hash {
            return Ok(());
        }

        let has_entries = match read_txn.open_table(ENTRIES) {
            Ok(table) => table.last()?.is_some(),
            Err(TableError::TableDoesNotExist(_)) => false,
            Err(e) => return Err(e.into()),
        };
        if !has_entries {
            return Ok(());
        }
    }

    let write_txn = db.begin_write()?;
    {
        let entries = write_txn.open_table(ENTRIES)?;
        let entry_hashes = write_txn.open_table(ENTRY_HASHES)?;
        let mut last_hash = write_txn.open_table(LAST_HASH)?;
        refresh_last_hash(&entries, &entry_hashes, &mut last_hash)?;
    }
    write_txn.commit()?;
    Ok(())
}

/// Creates the per-entry hash table for databases that predate it.
fn ensure_entry_hashes_table(db: &Database) -> Result<(), Box<dyn Error>> {
    {
        let read_txn = db.begin_read()?;
        match read_txn.open_table(ENTRY_HASHES) {
            Ok(_) => return Ok(()),
            Err(TableError::TableDoesNotExist(_)) => {}
            Err(e) => return Err(e.into()),
        }
    }

    let write_txn = db.begin_write()?;
    {
        write_txn.open_table(ENTRY_HASHES)?;
    }
    write_txn.commit()?;
    Ok(())
}

/// Creates the expiration metadata table for databases that predate it.
fn ensure_expirations_table(db: &Database) -> Result<(), Box<dyn Error>> {
    {
        let read_txn = db.begin_read()?;
        match read_txn.open_table(EXPIRATIONS) {
            Ok(_) => return Ok(()),
            Err(TableError::TableDoesNotExist(_)) => {}
            Err(e) => return Err(e.into()),
        }
    }

    let write_txn = db.begin_write()?;
    {
        let entries = write_txn.open_table(ENTRIES)?;
        let mut expirations = write_txn.open_table(EXPIRATIONS)?;
        for item in entries.iter()? {
            let (key, value) = item?;
            let entry: Entry = postcard::from_bytes(value.value())?;
            expirations.insert(key.value(), entry.expires_at)?;
        }
    }
    write_txn.commit()?;
    Ok(())
}

/// Migrates databases created before entry IDs were widened from u16 to u64.
fn migrate_legacy_entries(db: &Database) -> Result<(), Box<dyn Error>> {
    let write_txn = db.begin_write()?;
    let is_legacy = match write_txn.open_table(ENTRIES) {
        Ok(_) => false,
        Err(TableError::TableTypeMismatch(_)) => true,
        Err(e) => return Err(e.into()),
    };

    if !is_legacy {
        write_txn.abort()?;
        return Ok(());
    }

    let entries: Vec<Entry> = {
        let table = write_txn.open_table(LEGACY_ENTRIES)?;
        let mut entries = Vec::new();
        for item in table.iter()? {
            let (_, value) = item?;
            let legacy: LegacyEntry = postcard::from_bytes(value.value())?;
            entries.push(legacy.into());
        }
        entries
    };

    write_txn.delete_table(LEGACY_ENTRIES)?;
    {
        let mut table = write_txn.open_table(ENTRIES)?;
        for entry in entries {
            let bytes = postcard::to_allocvec(&entry)?;
            table.insert(entry.id, bytes.as_slice())?;
        }
    }

    write_txn.commit()?;
    Ok(())
}

fn has_legacy_entries(db: &ReadOnlyDatabase) -> Result<bool, Box<dyn Error>> {
    let read_txn = db.begin_read()?;
    match read_txn.open_table(ENTRIES) {
        Ok(_) | Err(TableError::TableDoesNotExist(_)) => Ok(false),
        Err(TableError::TableTypeMismatch(_)) => Ok(true),
        Err(e) => Err(e.into()),
    }
}

pub fn open_db_read_only(path: &Path) -> Result<Option<ReadOnlyDatabase>, Box<dyn Error>> {
    if !path.exists() {
        return Ok(None);
    }

    let db = Database::builder()
        .set_concurrency_mode(ConcurrencyMode::MultiWriter)
        .open_read_only(path)
        .map_err(|e| db_open_error(path, e))?;

    if has_legacy_entries(&db)? {
        drop(db);
        // Running the migration requires a writable handle.
        drop(open_db(path)?);
        return Database::builder()
            .set_concurrency_mode(ConcurrencyMode::MultiWriter)
            .open_read_only(path)
            .map(Some)
            .map_err(|e| db_open_error(path, e));
    }

    Ok(Some(db))
}

fn get_timestamp() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

fn next_entry_id(table: &Table<u64, &[u8]>) -> Result<u64, Box<dyn Error>> {
    let last_id = match table.last()? {
        Some((k, _)) => k.value(),
        None => 0,
    };

    last_id
        .checked_add(1)
        .ok_or_else(|| "u64 id overflow: too many entries".into())
}

static IMAGE_COUNTER: AtomicU64 = AtomicU64::new(0);

fn unique_image_path(dir: &Path, ext: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let seq = IMAGE_COUNTER.fetch_add(1, Ordering::Relaxed);
    dir.join(format!("{nanos}-{}-{seq}.{ext}", std::process::id()))
}

fn create_entry_kind(
    db: &Database,
    kind: &str,
    content: String,
    hash: u64,
) -> Result<bool, Box<dyn Error>> {
    let write_txn = db.begin_write()?;

    let inserted = {
        let mut table = write_txn.open_table(ENTRIES)?;
        let mut expirations = write_txn.open_table(EXPIRATIONS)?;
        let mut last_hash_table = write_txn.open_table(LAST_HASH)?;
        let mut entry_hashes = write_txn.open_table(ENTRY_HASHES)?;

        let last_hash = match last_hash_table.get(LAST_HASH_KEY)? {
            Some(value) => Some(value.value()),
            None => match table.last()? {
                Some((_, value)) => {
                    let last_entry: Entry = postcard::from_bytes(value.value())?;
                    Some(entry_hash(&last_entry, &entry_hashes)?)
                }
                None => None,
            },
        };

        if last_hash == Some(hash) {
            false
        } else {
            let id = next_entry_id(&table)?;
            let expires_at = get_timestamp() + LIFETIME;
            let entry = Entry {
                id,
                kind: kind.to_owned(),
                content,
                expires_at,
            };

            let bytes = postcard::to_allocvec(&entry)?;
            table.insert(id, bytes.as_slice())?;
            expirations.insert(id, expires_at)?;
            entry_hashes.insert(id, hash)?;
            last_hash_table.insert(LAST_HASH_KEY, hash)?;
            true
        }
    };

    if inserted {
        write_txn.commit()?;
    } else {
        write_txn.abort()?;
    }

    Ok(inserted)
}

/// Creates a redb entry if `content` differs from the latest saved entry.
/// Returns `true` if the entry was added.
pub fn create_entry(db: &Database, content: &str) -> Result<bool, Box<dyn Error>> {
    create_entry_kind(db, KIND_TEXT, content.to_owned(), content_hash(content))
}

/// Saves an image payload to `images_dir` and records it in the history.
/// Returns `true` if the entry was added (duplicates of the latest entry are skipped).
pub fn create_image_entry(
    db: &Database,
    images_dir: &Path,
    data: &[u8],
    ext: &str,
) -> Result<bool, Box<dyn Error>> {
    if data.is_empty() {
        return Ok(false);
    }

    let hash = kind_bytes_hash(KIND_IMAGE, data);
    fs::create_dir_all(images_dir)?;
    let path = unique_image_path(images_dir, ext);
    fs::write(&path, data)?;

    let path_string = path.to_string_lossy().into_owned();
    match create_entry_kind(db, KIND_IMAGE, path_string, hash) {
        Ok(true) => Ok(true),
        Ok(false) => {
            let _ = fs::remove_file(&path);
            Ok(false)
        }
        Err(e) => {
            let _ = fs::remove_file(&path);
            Err(e)
        }
    }
}

/// Saves a list of copied file paths in the history.
pub fn create_files_entry(db: &Database, paths: &[String]) -> Result<bool, Box<dyn Error>> {
    if paths.is_empty() {
        return Ok(false);
    }

    let content = serde_json::to_string(paths)?;
    let hash = kind_bytes_hash(KIND_FILES, content.as_bytes());
    create_entry_kind(db, KIND_FILES, content, hash)
}

fn remove_entry_file(entry: &Entry) {
    if entry.kind == KIND_IMAGE && !entry.content.is_empty() {
        let _ = fs::remove_file(&entry.content);
    }
}

fn take_entry(table: &mut Table<u64, &[u8]>, id: u64) -> Result<Option<Entry>, Box<dyn Error>> {
    let Some(value) = table.remove(id)? else {
        return Ok(None);
    };
    Ok(Some(postcard::from_bytes(value.value())?))
}

/// Removes expired entries, then if more than `MAX_ENTRIES` remain,
/// removes the `REMOVE_BATCH` oldest entries. Image files belonging to
/// removed entries are deleted as well.
pub fn cleanup_entries(db: &Database) -> Result<CleanupStats, Box<dyn Error>> {
    let now = get_timestamp();
    let write_txn = db.begin_write()?;
    let mut stats = CleanupStats::default();
    let mut removed_entries = Vec::new();

    {
        let mut table = write_txn.open_table(ENTRIES)?;
        let mut expirations = write_txn.open_table(EXPIRATIONS)?;
        let mut last_hash_table = write_txn.open_table(LAST_HASH)?;
        let mut entry_hashes = write_txn.open_table(ENTRY_HASHES)?;

        {
            let expired = expirations.extract_if(.., |_, expires_at| expires_at <= now)?;
            for item in expired {
                let (id, _) = item?;
                let id = id.value();
                if let Some(entry) = take_entry(&mut table, id)? {
                    removed_entries.push(entry);
                }
                entry_hashes.remove(id)?;
                stats.expired_removed += 1;
            }
        }

        let alive_count = expirations.len()? as usize;
        if alive_count > MAX_ENTRIES {
            for _ in 0..REMOVE_BATCH {
                let Some((id, _)) = expirations.pop_first()? else {
                    break;
                };
                let id = id.value();
                if let Some(entry) = take_entry(&mut table, id)? {
                    removed_entries.push(entry);
                }
                entry_hashes.remove(id)?;
                stats.overflow_removed += 1;
            }
        }

        // Enforce the total image cache size limit by dropping the oldest images.
        let mut image_entries: Vec<(u64, u64)> = Vec::new();
        for item in table.iter()? {
            let (key, value) = item?;
            let entry: Entry = postcard::from_bytes(value.value())?;
            if entry.kind == KIND_IMAGE {
                let size = fs::metadata(&entry.content).map(|m| m.len()).unwrap_or(0);
                image_entries.push((key.value(), size));
            }
        }
        let mut total_image_bytes: u64 = image_entries.iter().map(|(_, size)| *size).sum();
        for (id, size) in image_entries {
            if total_image_bytes <= MAX_IMAGE_TOTAL_BYTES {
                break;
            }
            if let Some(entry) = take_entry(&mut table, id)? {
                removed_entries.push(entry);
            }
            expirations.remove(id)?;
            entry_hashes.remove(id)?;
            total_image_bytes = total_image_bytes.saturating_sub(size);
            stats.quota_removed += 1;
        }

        if stats.total_removed() > 0 {
            refresh_last_hash(&table, &entry_hashes, &mut last_hash_table)?;
        }
    }

    write_txn.commit()?;
    for entry in removed_entries {
        remove_entry_file(&entry);
    }
    Ok(stats)
}

pub fn delete_entry(db: &Database, id: u64) -> Result<bool, Box<dyn Error>> {
    let write_txn = db.begin_write()?;
    let removed_entry = {
        let mut table = write_txn.open_table(ENTRIES)?;
        let mut expirations = write_txn.open_table(EXPIRATIONS)?;
        let mut last_hash_table = write_txn.open_table(LAST_HASH)?;
        let mut entry_hashes = write_txn.open_table(ENTRY_HASHES)?;
        let was_last = table.last()?.map(|(key, _)| key.value()) == Some(id);
        let removed = take_entry(&mut table, id)?;
        if let Some(entry) = removed {
            expirations.remove(id)?;
            entry_hashes.remove(id)?;
            if was_last {
                refresh_last_hash(&table, &entry_hashes, &mut last_hash_table)?;
            }
            Some(entry)
        } else {
            None
        }
    };

    match removed_entry {
        Some(entry) => {
            write_txn.commit()?;
            remove_entry_file(&entry);
            Ok(true)
        }
        None => {
            write_txn.abort()?;
            Ok(false)
        }
    }
}

pub fn clear_entries(db: &Database) -> Result<usize, Box<dyn Error>> {
    let write_txn = db.begin_write()?;
    let (removed, image_entries) = {
        let mut table = write_txn.open_table(ENTRIES)?;
        let mut expirations = write_txn.open_table(EXPIRATIONS)?;
        let mut last_hash_table = write_txn.open_table(LAST_HASH)?;
        let mut entry_hashes = write_txn.open_table(ENTRY_HASHES)?;
        let removed = table.len()? as usize;
        let mut images = Vec::new();
        if removed > 0 {
            for item in table.iter()? {
                let (_, value) = item?;
                let entry: Entry = postcard::from_bytes(value.value())?;
                if entry.kind == KIND_IMAGE {
                    images.push(entry);
                }
            }
            table.retain(|_, _| false)?;
            expirations.retain(|_, _| false)?;
            last_hash_table.retain(|_, _| false)?;
            entry_hashes.retain(|_, _| false)?;
        }
        (removed, images)
    };

    if removed > 0 {
        write_txn.commit()?;
        for entry in image_entries {
            remove_entry_file(&entry);
        }
    } else {
        write_txn.abort()?;
    }

    Ok(removed)
}

/// Deletes image files in `images_dir` that are not referenced by any entry
/// (for example, files left behind by a crash between writing and committing).
pub fn cleanup_orphan_images(db: &Database, images_dir: &Path) -> Result<usize, Box<dyn Error>> {
    let referenced: HashSet<PathBuf> = {
        let read_txn = db.begin_read()?;
        let mut paths = HashSet::new();
        match read_txn.open_table(ENTRIES) {
            Ok(table) => {
                for item in table.iter()? {
                    let (_, value) = item?;
                    let entry: Entry = postcard::from_bytes(value.value())?;
                    if entry.kind == KIND_IMAGE {
                        paths.insert(PathBuf::from(entry.content));
                    }
                }
            }
            Err(TableError::TableDoesNotExist(_)) => {}
            Err(e) => return Err(e.into()),
        }
        paths
    };

    if !images_dir.exists() {
        return Ok(0);
    }

    let mut removed = 0;
    for dir_entry in fs::read_dir(images_dir)? {
        let dir_entry = dir_entry?;
        let path = dir_entry.path();
        if dir_entry.file_type()?.is_file()
            && !referenced.contains(&path)
            && fs::remove_file(&path).is_ok()
        {
            removed += 1;
        }
    }
    Ok(removed)
}

/// Builds a one-line preview: collapses whitespace/newlines and truncates to the limit.
fn preview_oneline(content: &str) -> String {
    let mut preview = String::with_capacity(PREVIEW_MAX_CHARS + '…'.len_utf8());
    let mut count = 0;
    let mut pending_space = false;
    let mut truncated = false;
    let mut chars = content.chars();

    while let Some(ch) = chars.next() {
        if ch.is_whitespace() {
            if !preview.is_empty() {
                pending_space = true;
            }
            continue;
        }

        if pending_space {
            if count == PREVIEW_MAX_CHARS {
                truncated = true;
                break;
            }
            preview.push(' ');
            count += 1;
            pending_space = false;
        }

        if count == PREVIEW_MAX_CHARS {
            truncated = true;
            break;
        }

        preview.push(ch);
        count += 1;

        if count == PREVIEW_MAX_CHARS {
            // Trailing whitespace is ignored, so only a later non-whitespace
            // character means the normalized preview was truncated.
            truncated = chars.any(|next| !next.is_whitespace());
            break;
        }
    }

    if truncated {
        preview.push('…');
    }
    preview
}

fn files_from_content(content: &str) -> Vec<String> {
    serde_json::from_str::<Vec<String>>(content).unwrap_or_default()
}

fn full_content(entry: &Entry) -> String {
    match entry.kind.as_str() {
        KIND_FILES => {
            let paths = files_from_content(&entry.content);
            if paths.is_empty() {
                entry.content.clone()
            } else {
                paths.join("\n")
            }
        }
        _ => entry.content.clone(),
    }
}

fn entry_preview(entry: &Entry) -> String {
    match entry.kind.as_str() {
        KIND_IMAGE => preview_oneline(&format!("[Image] {}", entry.content)),
        KIND_FILES => {
            let paths = files_from_content(&entry.content);
            let summary = format!("[Files] ({}): {}", paths.len(), paths.join(", "));
            preview_oneline(&summary)
        }
        _ => preview_oneline(&entry.content),
    }
}

/// Prints all entries newest first and returns how many were printed.
pub fn get_all_entries(db: &ReadOnlyDatabase) -> Result<usize, Box<dyn Error>> {
    let read_txn = db.begin_read()?;
    let table = match read_txn.open_table(ENTRIES) {
        Ok(table) => table,
        Err(TableError::TableDoesNotExist(_)) => return Ok(0),
        Err(e) => return Err(e.into()),
    };

    let stdout = io::stdout();
    let mut out = BufWriter::new(stdout.lock());
    let mut count = 0;
    for item in table.iter()?.rev() {
        let (_, value) = item?;
        let entry: Entry = postcard::from_bytes(value.value())?;
        writeln!(out, "{}\t{}", entry.id, entry_preview(&entry))?;
        count += 1;
    }
    out.flush()?;

    Ok(count)
}

fn for_each_entry_in_range<T>(
    table: &T,
    start: usize,
    end: usize,
    mut f: impl FnMut(Entry) -> Result<(), Box<dyn Error>>,
) -> Result<(), Box<dyn Error>>
where
    T: ReadableTable<u64, &'static [u8]> + ReadableTableMetadata,
{
    let len = table.len()? as usize;
    if start >= len || start >= end {
        return Ok(());
    }
    let end = end.min(len);
    let count = end - start;

    // Index `start` in newest-first order is ascending index `len - 1 - start`.
    // Seek to that boundary from whichever end is closer, then walk backwards.
    let ascending_index = len - 1 - start;
    let boundary = if start <= ascending_index {
        table.iter()?.rev().nth(start)
    } else {
        table.iter()?.nth(ascending_index)
    };
    let Some(boundary) = boundary else {
        return Ok(());
    };
    let boundary_key = boundary?.0.value();

    for item in table.range(..=boundary_key)?.rev().take(count) {
        let (_, value) = item?;
        let entry: Entry = postcard::from_bytes(value.value())?;
        f(entry)?;
    }

    Ok(())
}

/// Prints entries by indices in the half-open range [start, end) (start included,
/// end excluded). Indexing is 0-based and follows the same newest-first order as
/// `--list`: e.g. `--get 0 20` prints the 20 newest entries.
pub fn get_entries_range(
    db: &ReadOnlyDatabase,
    start: usize,
    end: usize,
) -> Result<(), Box<dyn Error>> {
    let read_txn = db.begin_read()?;
    let table = match read_txn.open_table(ENTRIES) {
        Ok(table) => table,
        Err(TableError::TableDoesNotExist(_)) => return Ok(()),
        Err(e) => return Err(e.into()),
    };

    let stdout = io::stdout();
    let mut out = BufWriter::new(stdout.lock());
    for_each_entry_in_range(&table, start, end, |entry| {
        writeln!(out, "{}::{}", entry.id, full_content(&entry))?;
        Ok(())
    })?;
    out.flush()?;

    Ok(())
}

/// Prints a single entry in the same `<id>::<content>` format as `--get`.
/// Returns `true` if the entry exists.
pub fn get_entry_by_id(db: &ReadOnlyDatabase, id: u64) -> Result<bool, Box<dyn Error>> {
    let read_txn = db.begin_read()?;
    let table = match read_txn.open_table(ENTRIES) {
        Ok(table) => table,
        Err(TableError::TableDoesNotExist(_)) => return Ok(false),
        Err(e) => return Err(e.into()),
    };

    let Some(value) = table.get(id)? else {
        return Ok(false);
    };
    let entry: Entry = postcard::from_bytes(value.value())?;
    let stdout = io::stdout();
    let mut out = BufWriter::new(stdout.lock());
    writeln!(out, "{}::{}", entry.id, full_content(&entry))?;
    out.flush()?;

    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_db_path(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!("stash-{name}-{}-{nanos}.redb", std::process::id()))
    }

    fn insert_entries(db: &Database, entries: &[Entry]) {
        let write_txn = db.begin_write().unwrap();
        {
            let mut table = write_txn.open_table(ENTRIES).unwrap();
            let mut expirations = write_txn.open_table(EXPIRATIONS).unwrap();
            for entry in entries {
                let bytes = postcard::to_allocvec(entry).unwrap();
                table.insert(entry.id, bytes.as_slice()).unwrap();
                expirations.insert(entry.id, entry.expires_at).unwrap();
            }
        }
        write_txn.commit().unwrap();
    }

    fn remaining_ids(db: &Database) -> Vec<u64> {
        let read_txn = db.begin_read().unwrap();
        let table = read_txn.open_table(ENTRIES).unwrap();
        table
            .iter()
            .unwrap()
            .map(|item| item.unwrap().0.value())
            .collect()
    }

    fn make_entry(id: u64, expires_at: u64) -> Entry {
        Entry {
            id,
            kind: String::from("Text"),
            content: format!("value-{id}"),
            expires_at,
        }
    }

    #[test]
    fn cache_dir_prefers_absolute_xdg_cache_home() {
        let path = cache_dir_from(
            Some(OsStr::new("/tmp/custom-cache")),
            Some(OsStr::new("/home/alice")),
            Path::new("/tmp"),
        );
        assert_eq!(path, PathBuf::from("/tmp/custom-cache"));
    }

    #[test]
    fn cache_dir_ignores_relative_xdg_and_uses_home() {
        let path = cache_dir_from(
            Some(OsStr::new("relative/cache")),
            Some(OsStr::new("/home/alice")),
            Path::new("/tmp"),
        );
        assert_eq!(path, PathBuf::from("/home/alice/.cache"));
    }

    #[test]
    fn cache_dir_falls_back_to_temp_dir() {
        let path = cache_dir_from(None, None, Path::new("/tmp"));
        assert_eq!(path, PathBuf::from("/tmp"));
    }

    #[test]
    fn writer_can_modify_database_while_another_handle_is_open() {
        let path = temp_db_path("concurrent-writer");
        let watcher_db = open_db(&path).unwrap();
        assert!(create_entry(&watcher_db, "first").unwrap());

        let cli_db = open_db(&path).unwrap();
        assert!(delete_entry(&cli_db, 1).unwrap());
        drop(cli_db);

        let reader = open_db_read_only(&path).unwrap().unwrap();
        let read_txn = reader.begin_read().unwrap();
        let table = read_txn.open_table(ENTRIES).unwrap();
        assert_eq!(table.iter().unwrap().count(), 0);

        drop(table);
        drop(read_txn);
        drop(reader);
        drop(watcher_db);
        let _ = fs::remove_file(path);
    }

    #[test]
    fn entry_ids_continue_past_u16_max() {
        let path = temp_db_path("u64-ids");
        let db = open_db(&path).unwrap();
        let expires_at = get_timestamp() + 100_000;
        insert_entries(&db, &[make_entry(u64::from(u16::MAX), expires_at)]);

        assert!(create_entry(&db, "after u16").unwrap());
        assert_eq!(
            remaining_ids(&db),
            vec![u64::from(u16::MAX), u64::from(u16::MAX) + 1]
        );

        drop(db);
        let _ = fs::remove_file(path);
    }

    #[test]
    fn migrates_legacy_u16_entries() {
        let path = temp_db_path("legacy-migration");
        {
            let db = Database::create(&path).unwrap();
            let write_txn = db.begin_write().unwrap();
            {
                let mut table = write_txn.open_table(LEGACY_ENTRIES).unwrap();
                for id in [42u16, 1000] {
                    let entry = LegacyEntry {
                        id,
                        kind: String::from("Text"),
                        content: format!("legacy-{id}"),
                        expires_at: 1234,
                    };
                    let bytes = postcard::to_allocvec(&entry).unwrap();
                    table.insert(id, bytes.as_slice()).unwrap();
                }
            }
            write_txn.commit().unwrap();
        }

        let db = open_db(&path).unwrap();
        assert_eq!(remaining_ids(&db), vec![42, 1000]);

        let read_txn = db.begin_read().unwrap();
        let table = read_txn.open_table(ENTRIES).unwrap();
        let value = table.get(42).unwrap().unwrap();
        let entry: Entry = postcard::from_bytes(value.value()).unwrap();
        assert_eq!(entry.id, 42);
        assert_eq!(entry.content, "legacy-42");
        assert_eq!(entry.expires_at, 1234);

        drop(value);
        drop(table);
        drop(read_txn);
        drop(db);
        let _ = fs::remove_file(path);
    }

    #[test]
    fn lists_entries_newest_first_and_fetches_by_id() {
        let path = temp_db_path("order-and-get-id");
        let db = open_db(&path).unwrap();
        let expires_at = get_timestamp() + 100_000;
        insert_entries(
            &db,
            &[
                make_entry(1, expires_at),
                make_entry(2, expires_at),
                make_entry(3, expires_at),
            ],
        );
        drop(db);

        let reader = open_db_read_only(&path).unwrap().unwrap();
        let read_txn = reader.begin_read().unwrap();
        let table = read_txn.open_table(ENTRIES).unwrap();
        let ids: Vec<u64> = table
            .iter()
            .unwrap()
            .rev()
            .map(|item| item.unwrap().0.value())
            .collect();
        assert_eq!(ids, vec![3, 2, 1]);
        drop(table);
        drop(read_txn);

        assert!(get_entry_by_id(&reader, 2).unwrap());
        assert!(!get_entry_by_id(&reader, 99).unwrap());

        drop(reader);
        let _ = fs::remove_file(path);
    }

    #[test]
    fn migrates_u64_database_without_expirations_metadata() {
        let path = temp_db_path("metadata-migration");
        let expires_at = get_timestamp() + 100_000;
        {
            let db = Database::create(&path).unwrap();
            let write_txn = db.begin_write().unwrap();
            {
                let mut table = write_txn.open_table(ENTRIES).unwrap();
                let entry = make_entry(7, expires_at);
                let bytes = postcard::to_allocvec(&entry).unwrap();
                table.insert(entry.id, bytes.as_slice()).unwrap();
            }
            write_txn.commit().unwrap();
        }

        let db = open_db(&path).unwrap();
        {
            let read_txn = db.begin_read().unwrap();
            let expirations = read_txn.open_table(EXPIRATIONS).unwrap();
            assert_eq!(expirations.get(7).unwrap().unwrap().value(), expires_at);
            let last_hash = read_txn.open_table(LAST_HASH).unwrap();
            assert_eq!(
                last_hash.get(LAST_HASH_KEY).unwrap().unwrap().value(),
                content_hash("value-7")
            );
        }

        assert_eq!(clear_entries(&db).unwrap(), 1);
        assert!(remaining_ids(&db).is_empty());
        let read_txn = db.begin_read().unwrap();
        let expirations = read_txn.open_table(EXPIRATIONS).unwrap();
        assert!(expirations.get(7).unwrap().is_none());

        drop(expirations);
        drop(read_txn);
        drop(db);
        let _ = fs::remove_file(path);
    }

    #[test]
    fn entries_range_seeks_boundary_and_preserves_order() {
        let path = temp_db_path("range-seek");
        let db = open_db(&path).unwrap();
        let expires_at = get_timestamp() + 100_000;
        let entries: Vec<Entry> = (1..=5).map(|id| make_entry(id, expires_at)).collect();
        insert_entries(&db, &entries);
        drop(db);

        let reader = open_db_read_only(&path).unwrap().unwrap();
        let read_txn = reader.begin_read().unwrap();
        let table = read_txn.open_table(ENTRIES).unwrap();

        let mut ids = Vec::new();
        for_each_entry_in_range(&table, 1, 4, |entry| {
            ids.push(entry.id);
            Ok(())
        })
        .unwrap();
        assert_eq!(ids, vec![4, 3, 2]);

        let mut ids = Vec::new();
        for_each_entry_in_range(&table, 3, 10, |entry| {
            ids.push(entry.id);
            Ok(())
        })
        .unwrap();
        assert_eq!(ids, vec![2, 1]);

        let mut ids = Vec::new();
        for_each_entry_in_range(&table, 5, 8, |entry| {
            ids.push(entry.id);
            Ok(())
        })
        .unwrap();
        assert!(ids.is_empty());

        drop(table);
        drop(read_txn);
        drop(reader);
        let _ = fs::remove_file(path);
    }

    #[test]
    fn deduplicates_against_latest_entry_hash() {
        let path = temp_db_path("dedup-hash");
        let db = open_db(&path).unwrap();

        assert!(create_entry(&db, "one").unwrap());
        assert!(!create_entry(&db, "one").unwrap());
        assert!(create_entry(&db, "two").unwrap());
        assert!(!create_entry(&db, "two").unwrap());

        assert!(delete_entry(&db, 2).unwrap());
        assert!(!create_entry(&db, "one").unwrap());
        assert!(create_entry(&db, "three").unwrap());
        assert!(!create_entry(&db, "three").unwrap());

        assert_eq!(clear_entries(&db).unwrap(), 2);
        assert!(create_entry(&db, "four").unwrap());
        assert!(!create_entry(&db, "four").unwrap());
        assert_eq!(remaining_ids(&db), vec![1]);

        drop(db);
        let _ = fs::remove_file(path);
    }

    #[test]
    fn removes_expired_entries() {
        let path = temp_db_path("expired");
        let db = Database::create(&path).unwrap();
        let now = get_timestamp();
        insert_entries(
            &db,
            &[
                make_entry(1, now - 10),
                make_entry(2, now + 1000),
                make_entry(3, now - 1),
            ],
        );

        let stats = cleanup_entries(&db).unwrap();

        assert_eq!(stats.expired_removed, 2);
        assert_eq!(stats.overflow_removed, 0);
        assert_eq!(remaining_ids(&db), vec![2]);

        drop(db);
        let _ = fs::remove_file(path);
    }

    #[test]
    fn preview_is_single_line_and_truncated() {
        assert_eq!(preview_oneline("hello\n\tworld   foo"), "hello world foo");

        let long = "a".repeat(PREVIEW_MAX_CHARS + 10);
        let preview = preview_oneline(&long);
        assert_eq!(preview.chars().count(), PREVIEW_MAX_CHARS + 1);
        assert!(preview.ends_with('…'));

        let exact_with_trailing_whitespace = format!("{} \n\t", "b".repeat(PREVIEW_MAX_CHARS));
        assert_eq!(
            preview_oneline(&exact_with_trailing_whitespace),
            "b".repeat(PREVIEW_MAX_CHARS)
        );

        let multibyte = "я".repeat(PREVIEW_MAX_CHARS + 5);
        let preview = preview_oneline(&multibyte);
        assert_eq!(preview.chars().count(), PREVIEW_MAX_CHARS + 1);
        assert!(preview.ends_with('…'));
    }

    #[test]
    fn deletes_entry_by_id_and_clears_all() {
        let path = temp_db_path("delete");
        let db = Database::create(&path).unwrap();
        let expires_at = get_timestamp() + 100_000;
        insert_entries(
            &db,
            &[
                make_entry(1, expires_at),
                make_entry(2, expires_at),
                make_entry(3, expires_at),
            ],
        );

        assert!(delete_entry(&db, 2).unwrap());
        assert!(!delete_entry(&db, 2).unwrap());
        assert_eq!(remaining_ids(&db), vec![1, 3]);

        assert_eq!(clear_entries(&db).unwrap(), 2);
        assert!(remaining_ids(&db).is_empty());
        assert_eq!(clear_entries(&db).unwrap(), 0);

        drop(db);
        let _ = fs::remove_file(path);
    }

    fn temp_images_dir(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!(
            "stash-images-{name}-{}-{nanos}",
            std::process::id()
        ))
    }

    #[test]
    fn stores_image_file_and_deduplicates_by_bytes() {
        let path = temp_db_path("image");
        let images = temp_images_dir("image");
        let db = open_db(&path).unwrap();
        let png = b"\x89PNG\r\n\x1a\npayload";

        assert!(create_image_entry(&db, &images, png, "png").unwrap());
        assert!(!create_image_entry(&db, &images, png, "png").unwrap());

        let read_txn = db.begin_read().unwrap();
        let table = read_txn.open_table(ENTRIES).unwrap();
        let (_, value) = table.iter().unwrap().next().unwrap().unwrap();
        let entry: Entry = postcard::from_bytes(value.value()).unwrap();
        assert_eq!(entry.kind, KIND_IMAGE);
        assert!(Path::new(&entry.content).is_file());
        let files = fs::read_dir(&images).unwrap().count();
        assert_eq!(files, 1);
        assert!(entry_preview(&entry).starts_with("[Image] "));

        drop(value);
        drop(table);
        drop(read_txn);
        drop(db);
        let _ = fs::remove_file(path);
        let _ = fs::remove_dir_all(images);
    }

    #[test]
    fn delete_and_clear_remove_image_files() {
        let path = temp_db_path("image-delete");
        let images = temp_images_dir("image-delete");
        let db = open_db(&path).unwrap();

        assert!(create_image_entry(&db, &images, b"\x89PNG\r\n\x1a\none", "png").unwrap());
        assert!(create_image_entry(&db, &images, b"\x89PNG\r\n\x1a\ntwo", "png").unwrap());
        assert_eq!(fs::read_dir(&images).unwrap().count(), 2);

        assert!(delete_entry(&db, 1).unwrap());
        assert_eq!(fs::read_dir(&images).unwrap().count(), 1);

        assert_eq!(clear_entries(&db).unwrap(), 1);
        assert_eq!(fs::read_dir(&images).unwrap().count(), 0);

        drop(db);
        let _ = fs::remove_file(path);
        let _ = fs::remove_dir_all(images);
    }

    #[test]
    fn cleanup_removes_files_of_expired_images() {
        let path = temp_db_path("image-expired");
        let images = temp_images_dir("image-expired");
        let db = open_db(&path).unwrap();

        assert!(create_image_entry(&db, &images, b"\x89PNG\r\n\x1a\nold", "png").unwrap());
        let now = get_timestamp();
        let write_txn = db.begin_write().unwrap();
        {
            let mut expirations = write_txn.open_table(EXPIRATIONS).unwrap();
            expirations.insert(1, now - 1).unwrap();
        }
        write_txn.commit().unwrap();

        let stats = cleanup_entries(&db).unwrap();
        assert_eq!(stats.expired_removed, 1);
        assert_eq!(fs::read_dir(&images).unwrap().count(), 0);

        drop(db);
        let _ = fs::remove_file(path);
        let _ = fs::remove_dir_all(images);
    }

    #[test]
    fn removes_orphan_images_only() {
        let path = temp_db_path("orphan");
        let images = temp_images_dir("orphan");
        let db = open_db(&path).unwrap();

        assert!(create_image_entry(&db, &images, b"\x89PNG\r\n\x1a\nkept", "png").unwrap());
        let orphan = images.join("orphan.png");
        fs::write(&orphan, b"orphan").unwrap();

        assert_eq!(cleanup_orphan_images(&db, &images).unwrap(), 1);
        assert!(!orphan.exists());
        assert_eq!(fs::read_dir(&images).unwrap().count(), 1);

        drop(db);
        let _ = fs::remove_file(path);
        let _ = fs::remove_dir_all(images);
    }

    #[test]
    fn stores_files_entry_and_formats_output() {
        let path = temp_db_path("files");
        let db = open_db(&path).unwrap();
        let paths = vec!["/tmp/a b.txt".to_owned(), "/tmp/файл".to_owned()];

        assert!(create_files_entry(&db, &paths).unwrap());
        assert!(!create_files_entry(&db, &paths).unwrap());

        let read_txn = db.begin_read().unwrap();
        let table = read_txn.open_table(ENTRIES).unwrap();
        let (_, value) = table.iter().unwrap().next().unwrap().unwrap();
        let entry: Entry = postcard::from_bytes(value.value()).unwrap();
        assert_eq!(entry.kind, KIND_FILES);
        assert_eq!(full_content(&entry), paths.join("\n"));
        assert_eq!(
            entry_preview(&entry),
            "[Files] (2): /tmp/a b.txt, /tmp/файл"
        );

        drop(value);
        drop(table);
        drop(read_txn);
        drop(db);
        let _ = fs::remove_file(path);
    }

    #[test]
    fn enforces_total_image_cache_quota() {
        let path = temp_db_path("image-quota");
        let images = temp_images_dir("image-quota");
        fs::create_dir_all(&images).unwrap();
        let db = open_db(&path).unwrap();
        let expires_at = get_timestamp() + 100_000;

        let mut entries = Vec::new();
        for id in 1..=3 {
            let file_path = images.join(format!("{id}.png"));
            let file = fs::File::create(&file_path).unwrap();
            file.set_len(100 * 1024 * 1024).unwrap();
            entries.push(Entry {
                id,
                kind: String::from(KIND_IMAGE),
                content: file_path.to_string_lossy().into_owned(),
                expires_at,
            });
        }
        insert_entries(&db, &entries);

        let stats = cleanup_entries(&db).unwrap();
        assert_eq!(stats.quota_removed, 1);
        assert_eq!(remaining_ids(&db), vec![2, 3]);
        assert!(!images.join("1.png").exists());
        assert!(images.join("2.png").exists());
        assert!(images.join("3.png").exists());

        drop(db);
        let _ = fs::remove_file(path);
        let _ = fs::remove_dir_all(images);
    }

    #[test]
    fn removes_oldest_entries_over_limit() {
        let path = temp_db_path("overflow");
        let db = Database::create(&path).unwrap();
        let expires_at = get_timestamp() + 100_000;
        let entries: Vec<Entry> = (1..=1005).map(|id| make_entry(id, expires_at)).collect();
        insert_entries(&db, &entries);

        let stats = cleanup_entries(&db).unwrap();

        assert_eq!(stats.expired_removed, 0);
        assert_eq!(stats.overflow_removed, 300);
        let ids = remaining_ids(&db);
        assert_eq!(ids.len(), 705);
        assert_eq!(ids.first(), Some(&301));
        assert_eq!(ids.last(), Some(&1005));

        drop(db);
        let _ = fs::remove_file(path);
    }
}
