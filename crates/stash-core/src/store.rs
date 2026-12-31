use redb::{
    ConcurrencyMode, Database, ReadOnlyDatabase, ReadableDatabase, ReadableTable,
    ReadableTableMetadata, Table, TableDefinition, TableError,
};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::collections::hash_map::DefaultHasher;
use std::error::Error;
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
struct ImageMeta {
    path: String,
    size: u64,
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
const IMAGES: TableDefinition<u64, &[u8]> = TableDefinition::new("images");
const KINDS: TableDefinition<u64, u8> = TableDefinition::new("kinds");
const KIND_CODE_TEXT: u8 = 0;
const KIND_CODE_IMAGE: u8 = 1;
const KIND_CODE_FILES: u8 = 2;
const LAST_HASH_KEY: u8 = 0;
const LEGACY_ENTRIES: TableDefinition<u16, &[u8]> = TableDefinition::new("entries");
const DB_CACHE_BYTES: usize = 16 * 1024 * 1024; // 16 MiB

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

fn kind_code(kind: &str) -> u8 {
    match kind {
        KIND_TEXT => KIND_CODE_TEXT,
        KIND_IMAGE => KIND_CODE_IMAGE,
        KIND_FILES => KIND_CODE_FILES,
        _ => u8::MAX,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KindFilter(u8);

impl KindFilter {
    const TEXT: u8 = 1 << 0;
    const IMAGE: u8 = 1 << 1;
    const FILES: u8 = 1 << 2;
    pub const ALL: Self = Self(Self::TEXT | Self::IMAGE | Self::FILES);

    pub fn parse(value: &str) -> Result<Self, String> {
        let mut filter = Self(0);
        for part in value.split(',') {
            let name = part.trim();
            let bit = match name {
                "text" => Self::TEXT,
                "image" | "images" => Self::IMAGE,
                "files" => Self::FILES,
                _ => {
                    return Err(format!(
                        "unknown kind '{name}' (expected text, files, or images)"
                    ));
                }
            };
            filter.0 |= bit;
        }
        if filter.0 == 0 {
            return Err("empty kind filter (expected text, files, or images)".into());
        }
        Ok(filter)
    }

    pub fn is_all(self) -> bool {
        self == Self::ALL
    }

    fn matches_code(self, code: u8) -> bool {
        let bit = match code {
            KIND_CODE_TEXT => Self::TEXT,
            KIND_CODE_IMAGE => Self::IMAGE,
            KIND_CODE_FILES => Self::FILES,
            _ => return false,
        };
        self.0 & bit != 0
    }

    fn matches_kind(self, kind: &str) -> bool {
        self.matches_code(kind_code(kind))
    }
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

// MultiWriter lets the watcher and CLI commands open the database concurrently;
// redb serializes write transactions across processes. Cap the page cache so the
// long-running watcher cannot grow its memory use up to redb's 1 GiB default.
fn database_builder() -> redb::Builder {
    let mut builder = Database::builder();
    builder
        .set_concurrency_mode(ConcurrencyMode::MultiWriter)
        .set_cache_size(DB_CACHE_BYTES);
    builder
}

pub fn open_db(path: &Path) -> Result<Database, Box<dyn Error>> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent).map_err(|e| db_error(path, e))?;
    }

    let db = database_builder()
        .create(path)
        .map_err(|e| db_open_error(path, e))?;

    migrate_legacy_entries(&db)?;
    ensure_schema(&db)?;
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

struct ImageHasher {
    hasher: DefaultHasher,
    len: u64,
}

impl ImageHasher {
    fn new() -> Self {
        let mut hasher = DefaultHasher::new();
        KIND_IMAGE.hash(&mut hasher);
        Self { hasher, len: 0 }
    }

    fn write(&mut self, bytes: &[u8]) {
        self.hasher.write(bytes);
        self.len += bytes.len() as u64;
    }

    fn len(&self) -> u64 {
        self.len
    }

    fn finish(&mut self) -> u64 {
        let mut hasher = std::mem::take(&mut self.hasher);
        hasher.write_u64(self.len);
        hasher.finish()
    }
}

fn latest_hash(db: &Database) -> Result<Option<u64>, Box<dyn Error>> {
    let read_txn = db.begin_read()?;
    match read_txn.open_table(LAST_HASH) {
        Ok(table) => Ok(table.get(LAST_HASH_KEY)?.map(|value| value.value())),
        Err(TableError::TableDoesNotExist(_)) => Ok(None),
        Err(e) => Err(e.into()),
    }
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

fn insert_image_meta(
    images: &mut Table<u64, &[u8]>,
    id: u64,
    meta: ImageMeta,
) -> Result<(), Box<dyn Error>> {
    let bytes = postcard::to_allocvec(&meta)?;
    images.insert(id, bytes.as_slice())?;
    Ok(())
}

fn table_missing<T>(result: Result<T, TableError>) -> Result<bool, Box<dyn Error>> {
    match result {
        Ok(_) => Ok(false),
        Err(TableError::TableDoesNotExist(_)) => Ok(true),
        Err(e) => Err(e.into()),
    }
}

/// Creates missing metadata tables and repairs them in one transaction.
fn ensure_schema(db: &Database) -> Result<(), Box<dyn Error>> {
    let (
        expirations_missing,
        entry_hashes_missing,
        images_missing,
        kinds_missing,
        last_hash_missing,
        has_cached_last_hash,
        has_entries,
    ) = {
        let read_txn = db.begin_read()?;
        let expirations_missing = table_missing(read_txn.open_table(EXPIRATIONS))?;
        let entry_hashes_missing = table_missing(read_txn.open_table(ENTRY_HASHES))?;
        let images_missing = table_missing(read_txn.open_table(IMAGES))?;
        let kinds_missing = table_missing(read_txn.open_table(KINDS))?;
        let (last_hash_missing, has_cached_last_hash) = match read_txn.open_table(LAST_HASH) {
            Ok(table) => (false, table.get(LAST_HASH_KEY)?.is_some()),
            Err(TableError::TableDoesNotExist(_)) => (true, false),
            Err(e) => return Err(e.into()),
        };
        let has_entries = match read_txn.open_table(ENTRIES) {
            Ok(table) => table.last()?.is_some(),
            Err(TableError::TableDoesNotExist(_)) => false,
            Err(e) => return Err(e.into()),
        };
        (
            expirations_missing,
            entry_hashes_missing,
            images_missing,
            kinds_missing,
            last_hash_missing,
            has_cached_last_hash,
            has_entries,
        )
    };

    let need_last_hash_refresh = has_entries && (!has_cached_last_hash || last_hash_missing);
    if !expirations_missing
        && !entry_hashes_missing
        && !images_missing
        && !kinds_missing
        && !last_hash_missing
        && !need_last_hash_refresh
    {
        return Ok(());
    }

    let write_txn = db.begin_write()?;
    {
        let entries = write_txn.open_table(ENTRIES)?;
        let mut expirations = write_txn.open_table(EXPIRATIONS)?;
        let entry_hashes = write_txn.open_table(ENTRY_HASHES)?;
        let mut images = write_txn.open_table(IMAGES)?;
        let mut kinds = write_txn.open_table(KINDS)?;
        let mut last_hash = write_txn.open_table(LAST_HASH)?;

        if expirations_missing || images_missing || kinds_missing {
            for item in entries.iter()? {
                let (key, value) = item?;
                let id = key.value();
                let entry: Entry = postcard::from_bytes(value.value())?;
                if expirations_missing {
                    expirations.insert(id, entry.expires_at)?;
                }
                if kinds_missing {
                    kinds.insert(id, kind_code(&entry.kind))?;
                }
                if images_missing && entry.kind == KIND_IMAGE {
                    let size = fs::metadata(&entry.content)
                        .map(|metadata| metadata.len())
                        .unwrap_or(0);
                    insert_image_meta(
                        &mut images,
                        id,
                        ImageMeta {
                            path: entry.content,
                            size,
                        },
                    )?;
                }
            }
        }

        if need_last_hash_refresh {
            refresh_last_hash(&entries, &entry_hashes, &mut last_hash)?;
        }
    }
    write_txn.commit()?;
    Ok(())
}

/// Migrates databases created before entry IDs were widened from u16 to u64.
fn migrate_legacy_entries(db: &Database) -> Result<(), Box<dyn Error>> {
    let is_legacy = {
        let read_txn = db.begin_read()?;
        match read_txn.open_table(ENTRIES) {
            Ok(_) | Err(TableError::TableDoesNotExist(_)) => false,
            Err(TableError::TableTypeMismatch(_)) => true,
            Err(e) => return Err(e.into()),
        }
    };
    if !is_legacy {
        return Ok(());
    }

    let write_txn = db.begin_write()?;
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

    let db = database_builder()
        .open_read_only(path)
        .map_err(|e| db_open_error(path, e))?;

    if has_legacy_entries(&db)? {
        drop(db);
        // Running the migration requires a writable handle.
        drop(open_db(path)?);
        return database_builder()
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

pub struct StagedImage {
    final_path: PathBuf,
    temp_path: PathBuf,
    file: BufWriter<fs::File>,
    hasher: ImageHasher,
}

impl StagedImage {
    pub fn create(images_dir: &Path, ext: &str) -> io::Result<Self> {
        fs::create_dir_all(images_dir)?;
        let final_path = unique_image_path(images_dir, ext);
        let mut temp_os = final_path.as_os_str().to_os_string();
        temp_os.push(".part");
        let temp_path = PathBuf::from(temp_os);
        let file = fs::File::create(&temp_path)?;
        Ok(Self {
            final_path,
            temp_path,
            file: BufWriter::new(file),
            hasher: ImageHasher::new(),
        })
    }

    pub fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.file.write_all(bytes)?;
        self.hasher.write(bytes);
        Ok(())
    }

    pub fn finish(mut self, db: &Database) -> Result<bool, Box<dyn Error>> {
        self.file.flush()?;
        let size = self.hasher.len();
        let hash = self.hasher.finish();

        if latest_hash(db)? == Some(hash) {
            return Ok(false);
        }

        fs::rename(&self.temp_path, &self.final_path)?;
        let path_string = self.final_path.to_string_lossy().into_owned();
        let meta = ImageMeta {
            path: path_string.clone(),
            size,
        };
        match create_entry_kind(db, KIND_IMAGE, path_string, hash, Some(meta)) {
            Ok(true) => Ok(true),
            Ok(false) => {
                let _ = fs::remove_file(&self.final_path);
                Ok(false)
            }
            Err(e) => {
                let _ = fs::remove_file(&self.final_path);
                Err(e)
            }
        }
    }
}

impl Drop for StagedImage {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.temp_path);
    }
}

fn create_entry_kind(
    db: &Database,
    kind: &str,
    content: String,
    hash: u64,
    image_meta: Option<ImageMeta>,
) -> Result<bool, Box<dyn Error>> {
    // Fast path: avoid taking the write lock for consecutive duplicates.
    if latest_hash(db)? == Some(hash) {
        return Ok(false);
    }

    let write_txn = db.begin_write()?;

    let inserted = {
        let mut table = write_txn.open_table(ENTRIES)?;
        let mut expirations = write_txn.open_table(EXPIRATIONS)?;
        let mut last_hash_table = write_txn.open_table(LAST_HASH)?;
        let mut entry_hashes = write_txn.open_table(ENTRY_HASHES)?;
        let mut kinds = write_txn.open_table(KINDS)?;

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
            kinds.insert(id, kind_code(kind))?;
            last_hash_table.insert(LAST_HASH_KEY, hash)?;
            if let Some(meta) = image_meta {
                let mut images = write_txn.open_table(IMAGES)?;
                insert_image_meta(&mut images, id, meta)?;
            }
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
    create_entry_kind(
        db,
        KIND_TEXT,
        content.to_owned(),
        content_hash(content),
        None,
    )
}

/// Saves an image payload to `images_dir` and records it in the history.
/// Returns `true` if the entry was added (duplicates of the latest entry are skipped).
#[cfg(test)]
pub fn create_image_entry(
    db: &Database,
    images_dir: &Path,
    data: &[u8],
    ext: &str,
) -> Result<bool, Box<dyn Error>> {
    if data.is_empty() {
        return Ok(false);
    }

    let mut staged = StagedImage::create(images_dir, ext)?;
    staged.write(data)?;
    staged.finish(db)
}

/// Saves a list of copied file paths in the history.
pub fn create_files_entry(db: &Database, paths: &[String]) -> Result<bool, Box<dyn Error>> {
    if paths.is_empty() {
        return Ok(false);
    }

    let content = serde_json::to_string(paths)?;
    let hash = kind_bytes_hash(KIND_FILES, content.as_bytes());
    create_entry_kind(db, KIND_FILES, content, hash, None)
}

fn remove_image_file(path: &str) {
    if !path.is_empty() {
        let _ = fs::remove_file(path);
    }
}

fn take_image_meta(
    images: &mut Table<u64, &[u8]>,
    id: u64,
) -> Result<Option<ImageMeta>, Box<dyn Error>> {
    let Some(value) = images.remove(id)? else {
        return Ok(None);
    };
    Ok(Some(postcard::from_bytes(value.value())?))
}

/// Removes expired entries, then if more than `MAX_ENTRIES` remain,
/// removes the `REMOVE_BATCH` oldest entries. Image files belonging to
/// removed entries are deleted as well.
pub fn cleanup_entries(db: &Database) -> Result<CleanupStats, Box<dyn Error>> {
    let now = get_timestamp();

    // Cheap read-only check: skip the write transaction when nothing needs cleanup.
    {
        let read_txn = db.begin_read()?;
        let expirations = match read_txn.open_table(EXPIRATIONS) {
            Ok(table) => table,
            Err(TableError::TableDoesNotExist(_)) => return Ok(CleanupStats::default()),
            Err(e) => return Err(e.into()),
        };

        let mut has_expired = false;
        for item in expirations.iter()? {
            let (_, expires_at) = item?;
            if expires_at.value() <= now {
                has_expired = true;
                break;
            }
        }
        let over_limit = expirations.len()? as usize > MAX_ENTRIES;
        let over_quota = match read_txn.open_table(IMAGES) {
            Ok(images) => {
                let mut total: u64 = 0;
                for item in images.iter()? {
                    let (_, value) = item?;
                    let meta: ImageMeta = postcard::from_bytes(value.value())?;
                    total = total.saturating_add(meta.size);
                    if total > MAX_IMAGE_TOTAL_BYTES {
                        break;
                    }
                }
                total > MAX_IMAGE_TOTAL_BYTES
            }
            Err(TableError::TableDoesNotExist(_)) => false,
            Err(e) => return Err(e.into()),
        };
        if !has_expired && !over_limit && !over_quota {
            return Ok(CleanupStats::default());
        }
    }

    let write_txn = db.begin_write()?;
    let mut stats = CleanupStats::default();
    let mut removed_image_paths: Vec<String> = Vec::new();

    {
        let mut table = write_txn.open_table(ENTRIES)?;
        let mut expirations = write_txn.open_table(EXPIRATIONS)?;
        let mut last_hash_table = write_txn.open_table(LAST_HASH)?;
        let mut entry_hashes = write_txn.open_table(ENTRY_HASHES)?;
        let mut images = write_txn.open_table(IMAGES)?;
        let mut kinds = write_txn.open_table(KINDS)?;

        {
            let expired = expirations.extract_if(.., |_, expires_at| expires_at <= now)?;
            for item in expired {
                let (id, _) = item?;
                let id = id.value();
                if let Some(meta) = take_image_meta(&mut images, id)? {
                    removed_image_paths.push(meta.path);
                }
                table.remove(id)?;
                entry_hashes.remove(id)?;
                kinds.remove(id)?;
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
                if let Some(meta) = take_image_meta(&mut images, id)? {
                    removed_image_paths.push(meta.path);
                }
                table.remove(id)?;
                entry_hashes.remove(id)?;
                kinds.remove(id)?;
                stats.overflow_removed += 1;
            }
        }

        // Enforce the total image cache size limit by dropping the oldest images.
        let mut image_entries: Vec<(u64, u64)> = Vec::new();
        for item in images.iter()? {
            let (key, value) = item?;
            let meta: ImageMeta = postcard::from_bytes(value.value())?;
            image_entries.push((key.value(), meta.size));
        }
        let mut total_image_bytes: u64 = image_entries.iter().map(|(_, size)| *size).sum();
        for (id, size) in image_entries {
            if total_image_bytes <= MAX_IMAGE_TOTAL_BYTES {
                break;
            }
            let Some(meta) = take_image_meta(&mut images, id)? else {
                continue;
            };
            table.remove(id)?;
            expirations.remove(id)?;
            entry_hashes.remove(id)?;
            kinds.remove(id)?;
            removed_image_paths.push(meta.path);
            total_image_bytes = total_image_bytes.saturating_sub(size);
            stats.quota_removed += 1;
        }

        if stats.total_removed() > 0 {
            refresh_last_hash(&table, &entry_hashes, &mut last_hash_table)?;
        }
    }

    if stats.total_removed() > 0 {
        write_txn.commit()?;
        for path in removed_image_paths {
            remove_image_file(&path);
        }
    } else {
        write_txn.abort()?;
    }
    Ok(stats)
}

pub fn delete_entry(db: &Database, id: u64) -> Result<bool, Box<dyn Error>> {
    {
        let read_txn = db.begin_read()?;
        match read_txn.open_table(ENTRIES) {
            Ok(table) => {
                if table.get(id)?.is_none() {
                    return Ok(false);
                }
            }
            Err(TableError::TableDoesNotExist(_)) => return Ok(false),
            Err(e) => return Err(e.into()),
        }
    }

    let write_txn = db.begin_write()?;
    let (removed, image_path) = {
        let mut table = write_txn.open_table(ENTRIES)?;
        let mut expirations = write_txn.open_table(EXPIRATIONS)?;
        let mut last_hash_table = write_txn.open_table(LAST_HASH)?;
        let mut entry_hashes = write_txn.open_table(ENTRY_HASHES)?;
        let mut images = write_txn.open_table(IMAGES)?;
        let mut kinds = write_txn.open_table(KINDS)?;
        let was_last = table.last()?.map(|(key, _)| key.value()) == Some(id);
        let removed = table.remove(id)?.is_some();
        let mut image_path = None;
        if removed {
            expirations.remove(id)?;
            entry_hashes.remove(id)?;
            kinds.remove(id)?;
            image_path = take_image_meta(&mut images, id)?.map(|meta| meta.path);
            if was_last {
                refresh_last_hash(&table, &entry_hashes, &mut last_hash_table)?;
            }
        }
        (removed, image_path)
    };

    if removed {
        write_txn.commit()?;
        if let Some(path) = image_path {
            remove_image_file(&path);
        }
        Ok(true)
    } else {
        write_txn.abort()?;
        Ok(false)
    }
}

pub fn clear_entries(db: &Database) -> Result<usize, Box<dyn Error>> {
    {
        let read_txn = db.begin_read()?;
        match read_txn.open_table(ENTRIES) {
            Ok(table) if table.len()? == 0 => return Ok(0),
            Ok(_) => {}
            Err(TableError::TableDoesNotExist(_)) => return Ok(0),
            Err(e) => return Err(e.into()),
        }
    }

    let write_txn = db.begin_write()?;
    let (removed, image_paths) = {
        let mut table = write_txn.open_table(ENTRIES)?;
        let mut expirations = write_txn.open_table(EXPIRATIONS)?;
        let mut last_hash_table = write_txn.open_table(LAST_HASH)?;
        let mut entry_hashes = write_txn.open_table(ENTRY_HASHES)?;
        let mut images = write_txn.open_table(IMAGES)?;
        let mut kinds = write_txn.open_table(KINDS)?;
        let removed = table.len()? as usize;
        let mut paths = Vec::new();
        if removed > 0 {
            for item in images.iter()? {
                let (_, value) = item?;
                let meta: ImageMeta = postcard::from_bytes(value.value())?;
                paths.push(meta.path);
            }
            table.retain(|_, _| false)?;
            expirations.retain(|_, _| false)?;
            last_hash_table.retain(|_, _| false)?;
            entry_hashes.retain(|_, _| false)?;
            images.retain(|_, _| false)?;
            kinds.retain(|_, _| false)?;
        }
        (removed, paths)
    };

    if removed > 0 {
        write_txn.commit()?;
        for path in image_paths {
            remove_image_file(&path);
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
        match read_txn.open_table(IMAGES) {
            Ok(table) => {
                for item in table.iter()? {
                    let (_, value) = item?;
                    let meta: ImageMeta = postcard::from_bytes(value.value())?;
                    paths.insert(PathBuf::from(meta.path));
                }
            }
            Err(TableError::TableDoesNotExist(_)) => match read_txn.open_table(ENTRIES) {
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
            },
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

fn write_full_content<W: Write>(out: &mut W, entry: &Entry) -> io::Result<()> {
    if entry.kind == KIND_FILES {
        let paths = files_from_content(&entry.content);
        if !paths.is_empty() {
            for (index, path) in paths.iter().enumerate() {
                if index > 0 {
                    out.write_all(b"\n")?;
                }
                out.write_all(path.as_bytes())?;
            }
            return Ok(());
        }
    }
    out.write_all(entry.content.as_bytes())
}

fn write_entry_line<W: Write>(out: &mut W, entry: &Entry) -> io::Result<()> {
    write!(out, "{}::", entry.id)?;
    write_full_content(out, entry)?;
    out.write_all(b"\n")
}

/// Builds a display-friendly preview for an entry: files are shown as a
/// comma-separated path list and other kinds use the raw content, normalized
/// to a single truncated line.
pub fn entry_preview(entry: &Entry) -> String {
    match entry.kind.as_str() {
        KIND_IMAGE => preview_oneline(&entry.content),
        KIND_FILES => {
            let paths = files_from_content(&entry.content);
            if paths.is_empty() {
                preview_oneline(&entry.content)
            } else {
                preview_oneline(&paths.join(", "))
            }
        }
        _ => preview_oneline(&entry.content),
    }
}

/// Prints all entries newest first and returns how many were printed.
pub fn get_all_entries(db: &ReadOnlyDatabase, filter: KindFilter) -> Result<usize, Box<dyn Error>> {
    let stdout = io::stdout();
    let mut out = BufWriter::new(stdout.lock());
    let mut count = 0;

    if filter.is_all() {
        let read_txn = db.begin_read()?;
        let table = match read_txn.open_table(ENTRIES) {
            Ok(table) => table,
            Err(TableError::TableDoesNotExist(_)) => return Ok(0),
            Err(e) => return Err(e.into()),
        };
        for item in table.iter()?.rev() {
            let (_, value) = item?;
            let entry: Entry = postcard::from_bytes(value.value())?;
            writeln!(out, "{}\t{}", entry.id, entry_preview(&entry))?;
            count += 1;
        }
    } else {
        for_each_filtered_entry(db, filter, 0, usize::MAX, |entry| {
            writeln!(out, "{}\t{}", entry.id, entry_preview(&entry))?;
            count += 1;
            Ok(())
        })?;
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

fn for_each_filtered_entry(
    db: &ReadOnlyDatabase,
    filter: KindFilter,
    start: usize,
    end: usize,
    mut f: impl FnMut(Entry) -> Result<(), Box<dyn Error>>,
) -> Result<(), Box<dyn Error>> {
    if start >= end {
        return Ok(());
    }

    let read_txn = db.begin_read()?;
    let table = match read_txn.open_table(ENTRIES) {
        Ok(table) => table,
        Err(TableError::TableDoesNotExist(_)) => return Ok(()),
        Err(e) => return Err(e.into()),
    };

    let mut position = 0usize;
    match read_txn.open_table(KINDS) {
        Ok(kinds) => {
            for item in kinds.iter()?.rev() {
                if position >= end {
                    break;
                }
                let (key, code) = item?;
                if !filter.matches_code(code.value()) {
                    continue;
                }
                let id = key.value();
                let Some(value) = table.get(id)? else {
                    continue;
                };
                if position < start {
                    position += 1;
                    continue;
                }
                position += 1;
                let entry: Entry = postcard::from_bytes(value.value())?;
                f(entry)?;
            }
        }
        Err(TableError::TableDoesNotExist(_)) => {
            for item in table.iter()?.rev() {
                if position >= end {
                    break;
                }
                let (_, value) = item?;
                let entry: Entry = postcard::from_bytes(value.value())?;
                if !filter.matches_kind(&entry.kind) {
                    continue;
                }
                if position < start {
                    position += 1;
                    continue;
                }
                position += 1;
                f(entry)?;
            }
        }
        Err(e) => return Err(e.into()),
    }
    Ok(())
}

/// Returns entries by indices in the half-open range [start, end) (start included,
/// end excluded). Indexing is 0-based and follows the same newest-first order as
/// `--list`: e.g. indices 0..20 are the 20 newest entries.
pub fn list_entries_range(
    db: &ReadOnlyDatabase,
    start: usize,
    end: usize,
    filter: KindFilter,
) -> Result<Vec<Entry>, Box<dyn Error>> {
    let mut entries = Vec::new();
    if start >= end {
        return Ok(entries);
    }
    if filter.is_all() {
        let read_txn = db.begin_read()?;
        let table = match read_txn.open_table(ENTRIES) {
            Ok(table) => table,
            Err(TableError::TableDoesNotExist(_)) => return Ok(entries),
            Err(e) => return Err(e.into()),
        };
        for_each_entry_in_range(&table, start, end, |entry| {
            entries.push(entry);
            Ok(())
        })?;
    } else {
        for_each_filtered_entry(db, filter, start, end, |entry| {
            entries.push(entry);
            Ok(())
        })?;
    }
    Ok(entries)
}

/// Prints entries by indices in the half-open range [start, end) (start included,
/// end excluded) in the same format and order as `--get`.
pub fn get_entries_range(
    db: &ReadOnlyDatabase,
    start: usize,
    end: usize,
    filter: KindFilter,
) -> Result<(), Box<dyn Error>> {
    let entries = list_entries_range(db, start, end, filter)?;
    let stdout = io::stdout();
    let mut out = BufWriter::new(stdout.lock());
    for entry in entries {
        write_entry_line(&mut out, &entry)?;
    }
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
    write_entry_line(&mut out, &entry)?;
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
            let mut images = write_txn.open_table(IMAGES).unwrap();
            let mut kinds = write_txn.open_table(KINDS).unwrap();
            for entry in entries {
                let bytes = postcard::to_allocvec(entry).unwrap();
                table.insert(entry.id, bytes.as_slice()).unwrap();
                expirations.insert(entry.id, entry.expires_at).unwrap();
                kinds.insert(entry.id, kind_code(&entry.kind)).unwrap();
                if entry.kind == KIND_IMAGE {
                    let size = fs::metadata(&entry.content)
                        .map(|metadata| metadata.len())
                        .unwrap_or(0);
                    let meta = ImageMeta {
                        path: entry.content.clone(),
                        size,
                    };
                    let meta_bytes = postcard::to_allocvec(&meta).unwrap();
                    images.insert(entry.id, meta_bytes.as_slice()).unwrap();
                }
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

    fn make_kind_entry(id: u64, kind: &str, expires_at: u64) -> Entry {
        let content = match kind {
            KIND_IMAGE => format!("/tmp/image-{id}.png"),
            KIND_FILES => serde_json::to_string(&[format!("/tmp/file-{id}")]).unwrap(),
            _ => format!("value-{id}"),
        };
        Entry {
            id,
            kind: String::from(kind),
            content,
            expires_at,
        }
    }

    #[test]
    fn kind_filter_parses_aliases_and_rejects_invalid_values() {
        assert!(KindFilter::parse("text").unwrap().matches_kind(KIND_TEXT));
        assert!(
            KindFilter::parse("files,images")
                .unwrap()
                .matches_kind(KIND_IMAGE)
        );
        assert!(
            KindFilter::parse("image, files")
                .unwrap()
                .matches_kind(KIND_FILES)
        );
        assert!(
            KindFilter::parse("text,image")
                .unwrap()
                .matches_kind(KIND_IMAGE)
        );

        assert!(KindFilter::parse("").is_err());
        assert!(KindFilter::parse("video").is_err());
        assert!(KindFilter::parse("text,video").is_err());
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
            let kinds = read_txn.open_table(KINDS).unwrap();
            assert_eq!(kinds.get(7).unwrap().unwrap().value(), KIND_CODE_TEXT);
        }

        assert_eq!(clear_entries(&db).unwrap(), 1);
        assert!(remaining_ids(&db).is_empty());
        let read_txn = db.begin_read().unwrap();
        let expirations = read_txn.open_table(EXPIRATIONS).unwrap();
        assert!(expirations.get(7).unwrap().is_none());
        let kinds = read_txn.open_table(KINDS).unwrap();
        assert!(kinds.get(7).unwrap().is_none());

        drop(kinds);
        drop(expirations);
        drop(read_txn);
        drop(db);
        let _ = fs::remove_file(path);
    }

    #[test]
    fn filtered_entries_apply_kind_before_range() {
        let path = temp_db_path("filtered-range");
        let db = open_db(&path).unwrap();
        let expires_at = get_timestamp() + 100_000;
        insert_entries(
            &db,
            &[
                make_kind_entry(1, KIND_TEXT, expires_at),
                make_kind_entry(2, KIND_IMAGE, expires_at),
                make_kind_entry(3, KIND_FILES, expires_at),
                make_kind_entry(4, KIND_TEXT, expires_at),
                make_kind_entry(5, KIND_IMAGE, expires_at),
                make_kind_entry(6, KIND_FILES, expires_at),
            ],
        );
        drop(db);

        let reader = open_db_read_only(&path).unwrap().unwrap();
        let text = KindFilter::parse("text").unwrap();
        let mut ids = Vec::new();
        for_each_filtered_entry(&reader, text, 0, 2, |entry| {
            ids.push(entry.id);
            Ok(())
        })
        .unwrap();
        assert_eq!(ids, vec![4, 1]);

        let files_images = KindFilter::parse("files,images").unwrap();
        let mut ids = Vec::new();
        for_each_filtered_entry(&reader, files_images, 0, 2, |entry| {
            ids.push(entry.id);
            Ok(())
        })
        .unwrap();
        assert_eq!(ids, vec![6, 5]);

        let mut ids = Vec::new();
        for_each_filtered_entry(&reader, files_images, 1, 4, |entry| {
            ids.push(entry.id);
            Ok(())
        })
        .unwrap();
        assert_eq!(ids, vec![5, 3, 2]);

        drop(reader);
        let _ = fs::remove_file(path);
    }

    #[test]
    fn filtered_entries_fall_back_when_kinds_table_is_missing() {
        let path = temp_db_path("filtered-fallback");
        let expires_at = get_timestamp() + 100_000;
        {
            let db = Database::create(&path).unwrap();
            let write_txn = db.begin_write().unwrap();
            {
                let mut table = write_txn.open_table(ENTRIES).unwrap();
                for entry in [
                    make_kind_entry(1, KIND_TEXT, expires_at),
                    make_kind_entry(2, KIND_IMAGE, expires_at),
                    make_kind_entry(3, KIND_TEXT, expires_at),
                ] {
                    let bytes = postcard::to_allocvec(&entry).unwrap();
                    table.insert(entry.id, bytes.as_slice()).unwrap();
                }
            }
            write_txn.commit().unwrap();
        }

        let reader = open_db_read_only(&path).unwrap().unwrap();
        let filter = KindFilter::parse("text").unwrap();
        let mut ids = Vec::new();
        for_each_filtered_entry(&reader, filter, 0, 10, |entry| {
            ids.push(entry.id);
            Ok(())
        })
        .unwrap();
        assert_eq!(ids, vec![3, 1]);

        drop(reader);
        let _ = fs::remove_file(path);
    }

    #[test]
    fn delete_and_clear_remove_kind_index_entries() {
        let path = temp_db_path("kind-index-cleanup");
        let db = open_db(&path).unwrap();
        let expires_at = get_timestamp() + 100_000;
        insert_entries(
            &db,
            &[
                make_kind_entry(1, KIND_TEXT, expires_at),
                make_kind_entry(2, KIND_FILES, expires_at),
            ],
        );

        assert!(delete_entry(&db, 1).unwrap());
        {
            let read_txn = db.begin_read().unwrap();
            let kinds = read_txn.open_table(KINDS).unwrap();
            assert!(kinds.get(1).unwrap().is_none());
            assert_eq!(kinds.get(2).unwrap().unwrap().value(), KIND_CODE_FILES);
        }

        assert_eq!(clear_entries(&db).unwrap(), 1);
        let read_txn = db.begin_read().unwrap();
        let kinds = read_txn.open_table(KINDS).unwrap();
        assert!(kinds.iter().unwrap().next().is_none());
        drop(kinds);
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
    fn list_entries_range_pages_newest_first_and_applies_filter() {
        let path = temp_db_path("list-range");
        let db = open_db(&path).unwrap();
        let expires_at = get_timestamp() + 100_000;
        insert_entries(
            &db,
            &[
                make_kind_entry(1, KIND_TEXT, expires_at),
                make_kind_entry(2, KIND_IMAGE, expires_at),
                make_kind_entry(3, KIND_FILES, expires_at),
                make_kind_entry(4, KIND_TEXT, expires_at),
                make_kind_entry(5, KIND_IMAGE, expires_at),
                make_kind_entry(6, KIND_FILES, expires_at),
            ],
        );
        drop(db);

        let reader = open_db_read_only(&path).unwrap().unwrap();
        let ids = |entries: Vec<Entry>| entries.into_iter().map(|e| e.id).collect::<Vec<_>>();

        let page = list_entries_range(&reader, 0, 4, KindFilter::ALL).unwrap();
        assert_eq!(ids(page), vec![6, 5, 4, 3]);

        let page = list_entries_range(&reader, 4, 10, KindFilter::ALL).unwrap();
        assert_eq!(ids(page), vec![2, 1]);

        assert!(
            list_entries_range(&reader, 6, 10, KindFilter::ALL)
                .unwrap()
                .is_empty()
        );
        assert!(
            list_entries_range(&reader, 3, 3, KindFilter::ALL)
                .unwrap()
                .is_empty()
        );

        let files_images = KindFilter::parse("files,images").unwrap();
        let page = list_entries_range(&reader, 1, 4, files_images).unwrap();
        assert_eq!(ids(page), vec![5, 3, 2]);

        let text = KindFilter::parse("text").unwrap();
        let page = list_entries_range(&reader, 0, 2, text).unwrap();
        assert_eq!(ids(page), vec![4, 1]);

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
    fn cleanup_noop_preserves_entries() {
        let path = temp_db_path("cleanup-noop");
        let db = open_db(&path).unwrap();
        assert!(create_entry(&db, "keep").unwrap());

        let stats = cleanup_entries(&db).unwrap();
        assert_eq!(stats.total_removed(), 0);
        assert_eq!(remaining_ids(&db), vec![1]);

        drop(db);
        let _ = fs::remove_file(path);
    }

    #[test]
    fn migrates_image_metadata_index_for_existing_image_entries() {
        let path = temp_db_path("image-metadata-migration");
        let images = temp_images_dir("image-metadata-migration");
        fs::create_dir_all(&images).unwrap();
        let image_path = images.join("existing.png");
        fs::write(&image_path, b"\x89PNG\r\n\x1a\npayload").unwrap();
        let expires_at = get_timestamp() + 100_000;
        {
            let db = Database::create(&path).unwrap();
            let write_txn = db.begin_write().unwrap();
            {
                let mut table = write_txn.open_table(ENTRIES).unwrap();
                let entry = Entry {
                    id: 1,
                    kind: String::from(KIND_IMAGE),
                    content: image_path.to_string_lossy().into_owned(),
                    expires_at,
                };
                let bytes = postcard::to_allocvec(&entry).unwrap();
                table.insert(entry.id, bytes.as_slice()).unwrap();
            }
            write_txn.commit().unwrap();
        }

        let db = open_db(&path).unwrap();
        assert_eq!(cleanup_orphan_images(&db, &images).unwrap(), 0);
        assert!(image_path.exists());
        assert!(delete_entry(&db, 1).unwrap());
        assert!(!image_path.exists());

        drop(db);
        let _ = fs::remove_file(path);
        let _ = fs::remove_dir_all(images);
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
        let read_txn = db.begin_read().unwrap();
        let kinds = read_txn.open_table(KINDS).unwrap();
        let ids: Vec<u64> = kinds
            .iter()
            .unwrap()
            .map(|item| item.unwrap().0.value())
            .collect();
        assert_eq!(ids, vec![2]);
        drop(kinds);
        drop(read_txn);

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
        assert_eq!(entry_preview(&entry), preview_oneline(&entry.content));
        assert!(!entry_preview(&entry).starts_with("[Image]"));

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
        let mut content = Vec::new();
        write_full_content(&mut content, &entry).unwrap();
        assert_eq!(String::from_utf8(content).unwrap(), paths.join("\n"));
        assert_eq!(entry_preview(&entry), "/tmp/a b.txt, /tmp/файл");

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
        let read_txn = db.begin_read().unwrap();
        let kinds = read_txn.open_table(KINDS).unwrap();
        assert!(kinds.get(1).unwrap().is_none());
        assert_eq!(kinds.get(2).unwrap().unwrap().value(), KIND_CODE_IMAGE);
        drop(kinds);
        drop(read_txn);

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
        let read_txn = db.begin_read().unwrap();
        let kinds = read_txn.open_table(KINDS).unwrap();
        assert!(kinds.get(300).unwrap().is_none());
        assert_eq!(kinds.get(301).unwrap().unwrap().value(), KIND_CODE_TEXT);
        assert_eq!(kinds.len().unwrap(), 705);
        drop(kinds);
        drop(read_txn);

        drop(db);
        let _ = fs::remove_file(path);
    }
}
