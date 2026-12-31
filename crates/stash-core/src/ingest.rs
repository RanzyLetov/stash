use crate::backend::{ClipboardFormat, ClipboardOffer, FileListFormat, ImageFormat, TextFormat};
use crate::store::{self, StagedImage};
use redb::Database;
use std::collections::HashSet;
use std::io::Read;
use std::path::Path;

pub const MAX_CLIPBOARD_BYTES: usize = 1024 * 1024; // 1 MiB
pub const MAX_IMAGE_BYTES: usize = 20 * 1024 * 1024; // 20 MiB

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SkipReason {
    EntryTooLarge { limit: usize },
    ImageTooLarge { limit: usize },
    InvalidImage { format: ImageFormat },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IngestOutcome {
    SavedText { bytes: usize },
    SavedFiles { files: usize },
    SavedImage { bytes: usize },
    Duplicate,
    Skipped(SkipReason),
    Ignored,
    Failed(String),
}

/// Reads the clipboard payload, returning `None` if it exceeds `limit` bytes.
fn read_limited(reader: impl Read, limit: usize) -> std::io::Result<Option<Vec<u8>>> {
    let initial_capacity = limit.saturating_add(1).min(16 * 1024);
    let mut bytes = Vec::with_capacity(initial_capacity);
    reader
        .take((limit as u64).saturating_add(1))
        .read_to_end(&mut bytes)?;
    if bytes.len() > limit {
        Ok(None)
    } else {
        Ok(Some(bytes))
    }
}

fn read_payload(
    offer: &mut dyn ClipboardOffer,
    format: ClipboardFormat,
    limit: usize,
) -> Result<Option<Vec<u8>>, String> {
    let reader = offer.receive(format).map_err(|e| e.to_string())?;
    read_limited(reader, limit)
        .map_err(|e| format!("failed to read clipboard pipe ('{}'): {e}", format.mime()))
}

fn format_priority(format: ClipboardFormat) -> u8 {
    match format {
        ClipboardFormat::Files(FileListFormat::UriList) => 0,
        ClipboardFormat::Files(FileListFormat::GnomeCopiedFiles) => 1,
        ClipboardFormat::Image(ImageFormat::Png) => 2,
        ClipboardFormat::Image(ImageFormat::Jpeg) => 3,
        ClipboardFormat::Image(ImageFormat::Webp) => 4,
        ClipboardFormat::Image(ImageFormat::Bmp) => 5,
        ClipboardFormat::Text(TextFormat::Utf8) => 6,
        ClipboardFormat::Text(TextFormat::Plain) => 7,
    }
}

fn select_format(
    formats: &[ClipboardFormat],
    category: impl Fn(ClipboardFormat) -> bool,
) -> Option<ClipboardFormat> {
    formats
        .iter()
        .copied()
        .filter(|format| category(*format))
        .min_by_key(|format| format_priority(*format))
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn percent_decode(input: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(input.len());
    let mut i = 0;
    while i < input.len() {
        if input[i] == b'%'
            && i + 2 < input.len()
            && let (Some(high), Some(low)) = (hex_value(input[i + 1]), hex_value(input[i + 2]))
        {
            out.push(high * 16 + low);
            i += 3;
            continue;
        }
        out.push(input[i]);
        i += 1;
    }
    out
}

fn file_uri_to_path(uri: &str) -> Option<String> {
    let rest = uri.strip_prefix("file://")?;
    let rest = match rest.strip_prefix("localhost") {
        Some(path) if path.starts_with('/') => path,
        _ => rest,
    };
    if !rest.starts_with('/') {
        return None;
    }
    Some(String::from_utf8_lossy(&percent_decode(rest.as_bytes())).into_owned())
}

/// Parses `text/uri-list` (or `x-special/gnome-copied-files`) into local file paths.
fn parse_uri_list(text: &str, gnome_format: bool) -> Vec<String> {
    let mut paths = Vec::new();
    let mut seen = HashSet::new();
    for (index, raw) in text.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if gnome_format
            && index == 0
            && (line.eq_ignore_ascii_case("copy") || line.eq_ignore_ascii_case("cut"))
        {
            continue;
        }
        if let Some(path) = file_uri_to_path(line)
            && seen.insert(path.clone())
        {
            paths.push(path);
        }
    }
    paths
}

fn image_matches_signature(format: ImageFormat, data: &[u8]) -> bool {
    match format {
        ImageFormat::Png => data.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]),
        ImageFormat::Jpeg => data.starts_with(&[0xFF, 0xD8, 0xFF]),
        ImageFormat::Webp => data.len() >= 12 && &data[0..4] == b"RIFF" && &data[8..12] == b"WEBP",
        ImageFormat::Bmp => data.starts_with(b"BM"),
    }
}

fn save_image_stream(
    db: &Database,
    mut pipe: Box<dyn Read + '_>,
    format: ImageFormat,
    limit: usize,
    images_dir: &Path,
) -> IngestOutcome {
    // Read just enough bytes to check the format signature before touching disk.
    let mut prefix = [0u8; 12];
    let mut prefix_len = 0;
    while prefix_len < prefix.len() {
        let read = match pipe.read(&mut prefix[prefix_len..]) {
            Ok(read) => read,
            Err(e) => {
                return IngestOutcome::Failed(format!(
                    "failed to read clipboard pipe ('{}'): {e}",
                    format.mime()
                ));
            }
        };
        if read == 0 {
            break;
        }
        prefix_len += read;
        if prefix_len > limit {
            return IngestOutcome::Skipped(SkipReason::ImageTooLarge { limit });
        }
    }
    if !image_matches_signature(format, &prefix[..prefix_len]) {
        return IngestOutcome::Skipped(SkipReason::InvalidImage { format });
    }

    let mut staged = match StagedImage::create(images_dir, format.extension()) {
        Ok(staged) => staged,
        Err(e) => return IngestOutcome::Failed(format!("Failed to create image file: {e}")),
    };
    if let Err(e) = staged.write(&prefix[..prefix_len]) {
        return IngestOutcome::Failed(format!("Failed to write image file: {e}"));
    }
    let mut total = prefix_len;

    let mut buf = [0u8; 64 * 1024];
    loop {
        let read = match pipe.read(&mut buf) {
            Ok(read) => read,
            Err(e) => {
                return IngestOutcome::Failed(format!(
                    "failed to read clipboard pipe ('{}'): {e}",
                    format.mime()
                ));
            }
        };
        if read == 0 {
            break;
        }
        total += read;
        if total > limit {
            return IngestOutcome::Skipped(SkipReason::ImageTooLarge { limit });
        }
        if let Err(e) = staged.write(&buf[..read]) {
            return IngestOutcome::Failed(format!("Failed to write image file: {e}"));
        }
    }

    match staged.finish(db) {
        Ok(true) => IngestOutcome::SavedImage { bytes: total },
        Ok(false) => IngestOutcome::Duplicate,
        Err(e) => IngestOutcome::Failed(format!("Failed to save image entry to the database: {e}")),
    }
}

fn ingest_files(
    db: &Database,
    offer: &mut dyn ClipboardOffer,
    format: ClipboardFormat,
) -> Option<IngestOutcome> {
    let bytes = match read_payload(offer, format, MAX_CLIPBOARD_BYTES) {
        Ok(Some(bytes)) => bytes,
        Ok(None) => {
            return Some(IngestOutcome::Skipped(SkipReason::EntryTooLarge {
                limit: MAX_CLIPBOARD_BYTES,
            }));
        }
        Err(message) => return Some(IngestOutcome::Failed(message)),
    };
    let text = String::from_utf8(bytes).ok()?;
    let gnome_format = matches!(
        format,
        ClipboardFormat::Files(FileListFormat::GnomeCopiedFiles)
    );
    let paths = parse_uri_list(&text, gnome_format);
    if paths.is_empty() {
        return None;
    }
    match store::create_files_entry(db, &paths) {
        Ok(true) => Some(IngestOutcome::SavedFiles { files: paths.len() }),
        Ok(false) => Some(IngestOutcome::Duplicate),
        Err(e) => Some(IngestOutcome::Failed(format!(
            "Failed to save file list entry to the database: {e}"
        ))),
    }
}

fn ingest_image(
    db: &Database,
    offer: &mut dyn ClipboardOffer,
    format: ClipboardFormat,
    images_dir: &Path,
) -> IngestOutcome {
    let ClipboardFormat::Image(image_format) = format else {
        unreachable!("ingest_image called with non-image format");
    };
    let reader = match offer.receive(format) {
        Ok(reader) => reader,
        Err(e) => return IngestOutcome::Failed(e.to_string()),
    };
    save_image_stream(db, reader, image_format, MAX_IMAGE_BYTES, images_dir)
}

fn ingest_text(
    db: &Database,
    offer: &mut dyn ClipboardOffer,
    format: ClipboardFormat,
) -> IngestOutcome {
    let bytes = match read_payload(offer, format, MAX_CLIPBOARD_BYTES) {
        Ok(Some(bytes)) => bytes,
        Ok(None) => {
            return IngestOutcome::Skipped(SkipReason::EntryTooLarge {
                limit: MAX_CLIPBOARD_BYTES,
            });
        }
        Err(message) => return IngestOutcome::Failed(message),
    };

    // Invalid UTF-8 is treated as binary data and skipped.
    let Ok(content) = String::from_utf8(bytes) else {
        return IngestOutcome::Ignored;
    };

    // Skip empty strings and whitespace-only strings.
    if content.trim().is_empty() {
        return IngestOutcome::Ignored;
    }

    let bytes = content.len();
    match store::create_entry(db, &content) {
        Ok(true) => IngestOutcome::SavedText { bytes },
        Ok(false) => IngestOutcome::Duplicate,
        Err(e) => IngestOutcome::Failed(format!("Failed to save entry to the database: {e}")),
    }
}

/// Applies format priority and storage policy to one clipboard offer.
pub fn ingest_offer(
    db: &Database,
    images_dir: &Path,
    offer: &mut dyn ClipboardOffer,
) -> IngestOutcome {
    let formats = offer.formats();

    if let Some(format) = select_format(&formats, |format| {
        matches!(format, ClipboardFormat::Files(_))
    }) && let Some(outcome) = ingest_files(db, offer, format)
    {
        return outcome;
    }

    if let Some(format) = select_format(&formats, |format| {
        matches!(format, ClipboardFormat::Image(_))
    }) {
        return ingest_image(db, offer, format, images_dir);
    }

    if let Some(format) = select_format(&formats, |format| {
        matches!(format, ClipboardFormat::Text(_))
    }) {
        return ingest_text(db, offer, format);
    }

    IngestOutcome::Ignored
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::{BackendError, ClipboardFormat};
    use std::collections::HashMap;
    use std::io::Cursor;
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_db(name: &str) -> (Database, PathBuf, PathBuf) {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let base =
            std::env::temp_dir().join(format!("stash-core-{name}-{}-{nanos}", std::process::id()));
        let db_path = base.join("clipboard.redb");
        let images_dir = base.join("images");
        (store::open_db(&db_path).unwrap(), db_path, images_dir)
    }

    fn cleanup_temp(db_path: &Path) {
        let base = db_path.parent().unwrap();
        let _ = std::fs::remove_dir_all(base);
    }

    struct FakeOffer {
        formats: Vec<ClipboardFormat>,
        payloads: HashMap<ClipboardFormat, Vec<u8>>,
    }

    impl FakeOffer {
        fn new(format: ClipboardFormat, data: &[u8]) -> Self {
            let mut payloads = HashMap::new();
            payloads.insert(format, data.to_vec());
            Self {
                formats: vec![format],
                payloads,
            }
        }
    }

    impl ClipboardOffer for FakeOffer {
        fn formats(&self) -> Vec<ClipboardFormat> {
            self.formats.clone()
        }

        fn receive(&mut self, format: ClipboardFormat) -> Result<Box<dyn Read + '_>, BackendError> {
            let data = self
                .payloads
                .get(&format)
                .ok_or_else(|| BackendError::new("missing test payload"))?;
            Ok(Box::new(Cursor::new(data.clone())))
        }
    }

    #[test]
    fn read_limited_accepts_input_at_limit() {
        let data = vec![b'a'; 8];
        let result = read_limited(Cursor::new(data.clone()), 8).unwrap();
        assert_eq!(result, Some(data));
    }

    #[test]
    fn read_limited_rejects_input_over_limit() {
        let data = vec![b'a'; 9];
        let result = read_limited(Cursor::new(data), 8).unwrap();
        assert_eq!(result, None);
    }

    #[test]
    fn read_limited_stops_at_limit_on_unbounded_input() {
        let result = read_limited(std::io::repeat(b'a'), 8).unwrap();
        assert_eq!(result, None);
    }

    #[test]
    fn selects_formats_by_priority() {
        let offered = vec![
            ClipboardFormat::Text(TextFormat::Plain),
            ClipboardFormat::Files(FileListFormat::UriList),
            ClipboardFormat::Image(ImageFormat::Png),
            ClipboardFormat::Image(ImageFormat::Jpeg),
        ];
        let files = select_format(&offered, |f| matches!(f, ClipboardFormat::Files(_)));
        let image = select_format(&offered, |f| matches!(f, ClipboardFormat::Image(_)));
        let text = select_format(&offered, |f| matches!(f, ClipboardFormat::Text(_)));
        assert_eq!(files, Some(ClipboardFormat::Files(FileListFormat::UriList)));
        assert_eq!(image, Some(ClipboardFormat::Image(ImageFormat::Png)));
        assert_eq!(text, Some(ClipboardFormat::Text(TextFormat::Plain)));

        let png_only = vec![
            ClipboardFormat::Image(ImageFormat::Png),
            ClipboardFormat::Text(TextFormat::Plain),
        ];
        assert!(select_format(&png_only, |f| matches!(f, ClipboardFormat::Files(_))).is_none());
        assert_eq!(
            select_format(&png_only, |f| matches!(f, ClipboardFormat::Image(_))),
            Some(ClipboardFormat::Image(ImageFormat::Png))
        );
    }

    #[test]
    fn selects_gnome_and_utf8_text_formats() {
        let offered = vec![
            ClipboardFormat::Text(TextFormat::Plain),
            ClipboardFormat::Text(TextFormat::Utf8),
            ClipboardFormat::Files(FileListFormat::GnomeCopiedFiles),
        ];
        assert_eq!(
            select_format(&offered, |f| matches!(f, ClipboardFormat::Files(_))),
            Some(ClipboardFormat::Files(FileListFormat::GnomeCopiedFiles))
        );
        assert_eq!(
            select_format(&offered, |f| matches!(f, ClipboardFormat::Text(_))),
            Some(ClipboardFormat::Text(TextFormat::Utf8))
        );
    }

    #[test]
    fn parses_uri_list_and_decodes_percent_escapes() {
        let text = "# comment\r\nfile:///home/user/a%20b.txt\r\nfile:///home/user/%D1%84%D0%B0%D0%B9%D0%BB\r\nhttps://example.com\r\n\r\n";
        let paths = parse_uri_list(text, false);
        assert_eq!(
            paths,
            vec![
                "/home/user/a b.txt".to_owned(),
                "/home/user/файл".to_owned()
            ]
        );
    }

    #[test]
    fn deduplicates_uri_list_paths() {
        let text = "file:///tmp/a\nfile:///tmp/a\nfile:///tmp/b\n";
        assert_eq!(
            parse_uri_list(text, false),
            vec!["/tmp/a".to_owned(), "/tmp/b".to_owned()]
        );
    }

    #[test]
    fn parses_gnome_copied_files_format() {
        let text = "copy\nfile:///tmp/one\nfile:///tmp/two%20words\n";
        let paths = parse_uri_list(text, true);
        assert_eq!(
            paths,
            vec!["/tmp/one".to_owned(), "/tmp/two words".to_owned()]
        );
    }

    #[test]
    fn ignores_non_file_uris() {
        assert!(parse_uri_list("https://example.com\nfile://otherhost/x\n", false).is_empty());
    }

    #[test]
    fn checks_image_signatures() {
        assert!(image_matches_signature(
            ImageFormat::Png,
            b"\x89PNG\r\n\x1a\nrest"
        ));
        assert!(!image_matches_signature(ImageFormat::Png, b"not png"));
        assert!(image_matches_signature(
            ImageFormat::Jpeg,
            &[0xFF, 0xD8, 0xFF, 0xE0]
        ));
        assert!(image_matches_signature(
            ImageFormat::Webp,
            b"RIFF1234WEBPdata"
        ));
        assert!(image_matches_signature(ImageFormat::Bmp, b"BMdata"));
        assert!(!image_matches_signature(ImageFormat::Webp, b"RIFF1234WAVE"));
    }

    #[test]
    fn ingest_saves_text_and_skips_duplicates() {
        let (db, db_path, images_dir) = temp_db("text");
        let mut offer = FakeOffer::new(ClipboardFormat::Text(TextFormat::Plain), b"hello");
        assert_eq!(
            ingest_offer(&db, &images_dir, &mut offer),
            IngestOutcome::SavedText { bytes: 5 }
        );
        assert_eq!(
            ingest_offer(&db, &images_dir, &mut offer),
            IngestOutcome::Duplicate
        );
        cleanup_temp(&db_path);
    }

    #[test]
    fn ingest_skips_invalid_image_signature() {
        let (db, db_path, images_dir) = temp_db("bad-image");
        let mut offer = FakeOffer::new(
            ClipboardFormat::Image(ImageFormat::Png),
            b"definitely not png",
        );
        assert_eq!(
            ingest_offer(&db, &images_dir, &mut offer),
            IngestOutcome::Skipped(SkipReason::InvalidImage {
                format: ImageFormat::Png
            })
        );
        cleanup_temp(&db_path);
    }

    #[test]
    fn ingest_saves_image_payload() {
        let (db, db_path, images_dir) = temp_db("image");
        let data = b"\x89PNG\r\n\x1a\nrest-of-image";
        let mut offer = FakeOffer::new(ClipboardFormat::Image(ImageFormat::Png), data);
        assert_eq!(
            ingest_offer(&db, &images_dir, &mut offer),
            IngestOutcome::SavedImage { bytes: data.len() }
        );
        cleanup_temp(&db_path);
    }

    #[test]
    fn ingest_saves_file_list_and_ignores_text_fallback_when_paths_exist() {
        let (db, db_path, images_dir) = temp_db("files");
        let mut payloads = HashMap::new();
        let files = ClipboardFormat::Files(FileListFormat::UriList);
        let text = ClipboardFormat::Text(TextFormat::Plain);
        payloads.insert(files, b"file:///tmp/a\nfile:///tmp/b\n".to_vec());
        payloads.insert(text, b"ignored text".to_vec());
        let mut offer = FakeOffer {
            formats: vec![text, files],
            payloads,
        };
        assert_eq!(
            ingest_offer(&db, &images_dir, &mut offer),
            IngestOutcome::SavedFiles { files: 2 }
        );
        cleanup_temp(&db_path);
    }

    #[test]
    fn ingest_falls_back_to_text_when_file_list_has_no_paths() {
        let (db, db_path, images_dir) = temp_db("fallback");
        let files = ClipboardFormat::Files(FileListFormat::UriList);
        let text = ClipboardFormat::Text(TextFormat::Plain);
        let mut payloads = HashMap::new();
        payloads.insert(files, b"https://example.com\n".to_vec());
        payloads.insert(text, b"hello fallback".to_vec());
        let mut offer = FakeOffer {
            formats: vec![files, text],
            payloads,
        };
        assert_eq!(
            ingest_offer(&db, &images_dir, &mut offer),
            IngestOutcome::SavedText { bytes: 14 }
        );
        cleanup_temp(&db_path);
    }

    #[test]
    fn ingest_rejects_oversized_text() {
        let (db, db_path, images_dir) = temp_db("oversize");
        let data = vec![b'a'; MAX_CLIPBOARD_BYTES + 1];
        let mut offer = FakeOffer::new(ClipboardFormat::Text(TextFormat::Plain), &data);
        assert_eq!(
            ingest_offer(&db, &images_dir, &mut offer),
            IngestOutcome::Skipped(SkipReason::EntryTooLarge {
                limit: MAX_CLIPBOARD_BYTES
            })
        );
        cleanup_temp(&db_path);
    }
}
