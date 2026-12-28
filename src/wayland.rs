use crate::db;
use redb::Database;
use signal_hook::consts::{SIGINT, SIGTERM};
use signal_hook::iterator::Signals;
use std::error::Error;
use std::io::Read;
use std::path::Path;
use std::thread;
use wl_clipboard_rs::paste::{Error as PasteError, Seat};
use wl_clipboard_rs::watch::{ClipboardEvent, ClipboardType, Watcher};

const MAX_CLIPBOARD_BYTES: usize = 1024 * 1024; // 1 MiB

/// Reads the clipboard payload, returning `None` if it exceeds `limit` bytes.
fn read_limited(reader: impl Read, limit: usize) -> std::io::Result<Option<Vec<u8>>> {
    let mut bytes = Vec::with_capacity(limit.saturating_add(1));
    reader
        .take((limit as u64).saturating_add(1))
        .read_to_end(&mut bytes)?;
    if bytes.len() > limit {
        Ok(None)
    } else {
        Ok(Some(bytes))
    }
}

/// Selects a text MIME type: UTF-8 first, then plain text/plain.
fn select_text_mime(mime_types: &[String]) -> Option<&str> {
    mime_types
        .iter()
        .find(|mime| mime.eq_ignore_ascii_case("text/plain;charset=utf-8"))
        .or_else(|| {
            mime_types
                .iter()
                .find(|mime| mime.eq_ignore_ascii_case("text/plain"))
        })
        .map(String::as_str)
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
                // Ignore images, binary data, and other non-text MIME types.
                let Some(mime) = select_text_mime(&mime_types) else {
                    continue;
                };

                let mut pipe = match offer.receive(mime) {
                    Ok(pipe) => pipe,
                    Err(e) => {
                        eprintln!("Failed to request '{mime}' data from the clipboard: {e}");
                        continue;
                    }
                };

                let bytes = match read_limited(&mut pipe, MAX_CLIPBOARD_BYTES) {
                    Ok(Some(bytes)) => bytes,
                    Ok(None) => {
                        eprintln!(
                            "Skipped clipboard entry: exceeds maximum size of {MAX_CLIPBOARD_BYTES} bytes"
                        );
                        continue;
                    }
                    Err(e) => {
                        eprintln!("Failed to read clipboard pipe ('{mime}'): {e}");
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
                    Ok(true) => println!("Saved entry ({} chars)", content.chars().count()),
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
}
