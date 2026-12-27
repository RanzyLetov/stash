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

                let mut bytes = Vec::new();
                if let Err(e) = pipe.read_to_end(&mut bytes) {
                    eprintln!("Failed to read clipboard pipe ('{mime}'): {e}");
                    continue;
                }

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
