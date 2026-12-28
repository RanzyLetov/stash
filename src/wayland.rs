use crate::db;
use redb::Database;
use signal_hook::consts::{SIGINT, SIGTERM};
use signal_hook::iterator::Signals;
use std::collections::HashSet;
use std::error::Error;
use std::io::Read;
use std::path::Path;
use std::thread;
use wl_clipboard_rs::paste::{Error as PasteError, Seat};
use wl_clipboard_rs::watch::{ClipboardEvent, ClipboardType, Offer, Watcher};

const MAX_CLIPBOARD_BYTES: usize = 1024 * 1024; // 1 MiB
const MAX_IMAGE_BYTES: usize = 20 * 1024 * 1024; // 20 MiB

const IMAGE_MIMES: [(&str, &str); 4] = [
    ("image/png", "png"),
    ("image/jpeg", "jpg"),
    ("image/webp", "webp"),
    ("image/bmp", "bmp"),
];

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

fn read_offer(offer: &mut Offer<'_>, mime: &str, limit: usize) -> Result<Option<Vec<u8>>, String> {
    let mut pipe = offer
        .receive(mime)
        .map_err(|e| format!("failed to request '{mime}' data from the clipboard: {e}"))?;
    read_limited(&mut pipe, limit)
        .map_err(|e| format!("failed to read clipboard pipe ('{mime}'): {e}"))
}

fn base_mime(mime: &str) -> &str {
    mime.split(';').next().unwrap_or(mime).trim()
}

fn matching_mime<'a>(mime_types: &'a [String], wanted: &str) -> Option<&'a str> {
    mime_types
        .iter()
        .find(|mime| base_mime(mime).eq_ignore_ascii_case(wanted))
        .map(String::as_str)
}

fn select_uri_mime(mime_types: &[String]) -> Option<(&str, bool)> {
    if let Some(mime) = matching_mime(mime_types, "text/uri-list") {
        Some((mime, false))
    } else {
        matching_mime(mime_types, "x-special/gnome-copied-files").map(|mime| (mime, true))
    }
}

fn select_image_mime(mime_types: &[String]) -> Option<(&str, &'static str)> {
    IMAGE_MIMES
        .iter()
        .find_map(|&(mime, ext)| matching_mime(mime_types, mime).map(|found| (found, ext)))
}

/// Selects a text MIME type: UTF-8 first, then plain text/plain.
fn select_text_mime(mime_types: &[String]) -> Option<&str> {
    mime_types
        .iter()
        .find(|mime| mime.eq_ignore_ascii_case("text/plain;charset=utf-8"))
        .map(String::as_str)
        .or_else(|| matching_mime(mime_types, "text/plain"))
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

fn image_matches_signature(ext: &str, data: &[u8]) -> bool {
    match ext {
        "png" => data.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]),
        "jpg" => data.starts_with(&[0xFF, 0xD8, 0xFF]),
        "webp" => data.len() >= 12 && &data[0..4] == b"RIFF" && &data[8..12] == b"WEBP",
        "bmp" => data.starts_with(b"BM"),
        _ => false,
    }
}

enum ImageSaveOutcome {
    Saved(usize),
    Duplicate,
    TooLarge,
    InvalidSignature,
}

fn save_image_offer(
    db: &Database,
    offer: &mut Offer<'_>,
    mime: &str,
    ext: &str,
    limit: usize,
    images_dir: &Path,
) -> Result<ImageSaveOutcome, String> {
    let mut pipe = offer
        .receive(mime)
        .map_err(|e| format!("failed to request '{mime}' data from the clipboard: {e}"))?;

    // Read just enough bytes to check the format signature before touching disk.
    let mut prefix = [0u8; 12];
    let mut prefix_len = 0;
    while prefix_len < prefix.len() {
        let read = pipe
            .read(&mut prefix[prefix_len..])
            .map_err(|e| format!("failed to read clipboard pipe ('{mime}'): {e}"))?;
        if read == 0 {
            break;
        }
        prefix_len += read;
        if prefix_len > limit {
            return Ok(ImageSaveOutcome::TooLarge);
        }
    }
    if !image_matches_signature(ext, &prefix[..prefix_len]) {
        return Ok(ImageSaveOutcome::InvalidSignature);
    }

    let mut staged = db::StagedImage::create(images_dir, ext)
        .map_err(|e| format!("Failed to create image file: {e}"))?;
    staged
        .write(&prefix[..prefix_len])
        .map_err(|e| format!("Failed to write image file: {e}"))?;
    let mut total = prefix_len;

    let mut buf = [0u8; 64 * 1024];
    loop {
        let read = pipe
            .read(&mut buf)
            .map_err(|e| format!("failed to read clipboard pipe ('{mime}'): {e}"))?;
        if read == 0 {
            break;
        }
        total += read;
        if total > limit {
            return Ok(ImageSaveOutcome::TooLarge);
        }
        staged
            .write(&buf[..read])
            .map_err(|e| format!("Failed to write image file: {e}"))?;
    }

    match staged
        .finish(db)
        .map_err(|e| format!("Failed to save image entry to the database: {e}"))?
    {
        true => Ok(ImageSaveOutcome::Saved(total)),
        false => Ok(ImageSaveOutcome::Duplicate),
    }
}

fn watcher_start_error(err: PasteError) -> Box<dyn Error> {
    match err {
        PasteError::MissingProtocol { name, version } => format!(
            "the Wayland compositor does not support the required protocol {name} (version {version}); \
             wlr-data-control or ext-data-control is required"
        )
        .into(),
        PasteError::NoSeats => "no seat (input device) found in the Wayland session".into(),
        PasteError::SeatNotFound => "the specified seat was not found".into(),
        PasteError::WaylandConnection(e) => {
            format!("failed to connect to the Wayland compositor: {e}").into()
        }
        PasteError::SocketOpenError(e) => format!("failed to open the Wayland socket: {e}").into(),
        other => format!("failed to start clipboard watching: {other}").into(),
    }
}

pub fn watch_clipboard(db: &Database, db_path: &Path) -> Result<(), Box<dyn Error>> {
    let mut watcher =
        Watcher::new(ClipboardType::Regular, Seat::Unspecified).map_err(watcher_start_error)?;
    let cancel_handle = watcher.cancel_handle();
    let images_dir = db::images_dir();

    // signal-hook catches Ctrl+C/SIGTERM and wakes the watcher via the cancel pipe,
    // so next_event() returns Ok(None).
    let mut signals = Signals::new([SIGINT, SIGTERM])
        .map_err(|e| format!("failed to install signal handler: {e}"))?;
    let signal_cancel = cancel_handle.clone();
    thread::spawn(move || {
        if signals.forever().next().is_some() {
            signal_cancel.cancel();
        }
    });

    println!(
        "Watching the Wayland clipboard... Press Ctrl+C to stop. Database: {}",
        db_path.display()
    );

    while let Some(event) = watcher
        .next_event()
        .map_err(|e| format!("Wayland error while waiting for a clipboard event: {e}"))?
    {
        match event {
            ClipboardEvent::Changed {
                mime_types,
                mut offer,
                ..
            } => {
                // Copied files: text/uri-list (standard) or GNOME's custom format.
                if let Some((mime, gnome_format)) = select_uri_mime(&mime_types) {
                    match read_offer(&mut offer, mime, MAX_CLIPBOARD_BYTES) {
                        Ok(Some(bytes)) => {
                            if let Ok(text) = String::from_utf8(bytes) {
                                let paths = parse_uri_list(&text, gnome_format);
                                if !paths.is_empty() {
                                    match db::create_files_entry(db, &paths) {
                                        Ok(true) => println!(
                                            "Saved file list entry ({} file(s))",
                                            paths.len()
                                        ),
                                        Ok(false) => {}
                                        Err(e) => eprintln!(
                                            "Failed to save file list entry to the database: {e}"
                                        ),
                                    }
                                    continue;
                                }
                            }
                        }
                        Ok(None) => {
                            eprintln!(
                                "Skipped clipboard entry: exceeds maximum size of {MAX_CLIPBOARD_BYTES} bytes"
                            );
                            continue;
                        }
                        Err(e) => {
                            eprintln!("{e}");
                            continue;
                        }
                    }
                }

                // Images and screenshots.
                if let Some((mime, ext)) = select_image_mime(&mime_types) {
                    match save_image_offer(db, &mut offer, mime, ext, MAX_IMAGE_BYTES, &images_dir)
                    {
                        Ok(ImageSaveOutcome::Saved(bytes)) => {
                            println!("Saved image entry ({bytes} bytes)");
                        }
                        Ok(ImageSaveOutcome::Duplicate) => {}
                        Ok(ImageSaveOutcome::TooLarge) => eprintln!(
                            "Skipped image entry: exceeds maximum size of {MAX_IMAGE_BYTES} bytes"
                        ),
                        Ok(ImageSaveOutcome::InvalidSignature) => {
                            eprintln!("Skipped image entry: payload does not match '{mime}'");
                        }
                        Err(e) => eprintln!("{e}"),
                    }
                    continue;
                }

                // Plain text.
                let Some(mime) = select_text_mime(&mime_types) else {
                    continue;
                };

                let bytes = match read_offer(&mut offer, mime, MAX_CLIPBOARD_BYTES) {
                    Ok(Some(bytes)) => bytes,
                    Ok(None) => {
                        eprintln!(
                            "Skipped clipboard entry: exceeds maximum size of {MAX_CLIPBOARD_BYTES} bytes"
                        );
                        continue;
                    }
                    Err(e) => {
                        eprintln!("{e}");
                        continue;
                    }
                };

                // Invalid UTF-8 is treated as binary data and skipped.
                let Ok(content) = String::from_utf8(bytes) else {
                    continue;
                };

                // Skip empty strings and whitespace-only strings.
                if content.trim().is_empty() {
                    continue;
                }

                match db::create_entry(db, &content) {
                    Ok(true) => println!("Saved text entry ({} bytes)", content.len()),
                    Ok(false) => {} // Duplicate of the latest entry — skip.
                    Err(e) => eprintln!("Failed to save entry to the database: {e}"),
                }
            }
            ClipboardEvent::Cleared { .. } => {}
        }
    }

    println!("Watcher stopped.");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn mimes(values: &[&str]) -> Vec<String> {
        values.iter().map(|v| (*v).to_owned()).collect()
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
    fn selects_mime_types() {
        let offered = mimes(&[
            "text/plain",
            "text/uri-list;charset=utf-8",
            "image/png",
            "image/jpeg",
        ]);
        assert_eq!(
            select_uri_mime(&offered),
            Some(("text/uri-list;charset=utf-8", false))
        );
        assert_eq!(select_image_mime(&offered), Some(("image/png", "png")));
        assert_eq!(select_text_mime(&offered), Some("text/plain"));

        let png_only = mimes(&["image/png", "text/html"]);
        assert!(select_uri_mime(&png_only).is_none());
        assert_eq!(select_image_mime(&png_only), Some(("image/png", "png")));
    }

    #[test]
    fn selects_gnome_copied_files_mime() {
        let offered = mimes(&["x-special/gnome-copied-files", "text/plain"]);
        assert_eq!(
            select_uri_mime(&offered),
            Some(("x-special/gnome-copied-files", true))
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
        assert!(image_matches_signature("png", b"\x89PNG\r\n\x1a\nrest"));
        assert!(!image_matches_signature("png", b"not png"));
        assert!(image_matches_signature("jpg", &[0xFF, 0xD8, 0xFF, 0xE0]));
        assert!(image_matches_signature("webp", b"RIFF1234WEBPdata"));
        assert!(image_matches_signature("bmp", b"BMdata"));
        assert!(!image_matches_signature("webp", b"RIFF1234WAVE"));
    }
}
