use stash_core::backend::{
    BackendError, CancelToken, ClipboardBackend, ClipboardEvent, ClipboardFormat, ClipboardOffer,
    ClipboardWatch, FileListFormat, ImageFormat, TextFormat,
};
use std::io::Read;
use std::sync::Arc;
use wl_clipboard_rs::paste::{Error as PasteError, Seat};
use wl_clipboard_rs::watch::{
    CancelHandle, ClipboardEvent as WaylandEvent, ClipboardType, Offer as WaylandOffer, Watcher,
};

/// Wayland clipboard backend based on the wlr/ext data-control protocols.
#[derive(Debug, Default)]
pub struct WaylandBackend;

impl WaylandBackend {
    pub fn new() -> Self {
        Self
    }
}

impl ClipboardBackend for WaylandBackend {
    fn name(&self) -> &'static str {
        "Wayland clipboard"
    }

    fn start(&self) -> Result<Box<dyn ClipboardWatch>, BackendError> {
        let watcher =
            Watcher::new(ClipboardType::Regular, Seat::Unspecified).map_err(watcher_start_error)?;
        Ok(Box::new(WaylandWatch { watcher }))
    }
}

struct WaylandWatch {
    watcher: Watcher,
}

impl ClipboardWatch for WaylandWatch {
    fn next_event(&mut self) -> Result<Option<ClipboardEvent<'_>>, BackendError> {
        match self.watcher.next_event().map_err(|e| {
            BackendError::new(format!(
                "Wayland error while waiting for a clipboard event: {e}"
            ))
        })? {
            Some(WaylandEvent::Changed {
                mime_types, offer, ..
            }) => {
                let formats = map_mimes(&mime_types);
                Ok(Some(ClipboardEvent::Changed(Box::new(
                    WaylandClipboardOffer { offer, formats },
                ))))
            }
            Some(WaylandEvent::Cleared { .. }) => Ok(Some(ClipboardEvent::Cleared)),
            None => Ok(None),
        }
    }

    fn cancel_token(&self) -> Arc<dyn CancelToken> {
        Arc::new(WaylandCancel(self.watcher.cancel_handle()))
    }
}

struct WaylandCancel(CancelHandle);

impl CancelToken for WaylandCancel {
    fn cancel(&self) {
        self.0.cancel();
    }
}

struct WaylandClipboardOffer<'a> {
    offer: WaylandOffer<'a>,
    formats: Vec<(ClipboardFormat, String)>,
}

impl ClipboardOffer for WaylandClipboardOffer<'_> {
    fn formats(&self) -> Vec<ClipboardFormat> {
        self.formats.iter().map(|(format, _)| *format).collect()
    }

    fn receive(&mut self, format: ClipboardFormat) -> Result<Box<dyn Read + '_>, BackendError> {
        let Some((_, mime)) = self
            .formats
            .iter()
            .find(|(candidate, _)| *candidate == format)
        else {
            return Err(BackendError::new(format!(
                "format '{}' is not offered by the clipboard",
                format.mime()
            )));
        };
        let pipe = self.offer.receive(mime).map_err(|e| {
            BackendError::new(format!(
                "failed to request '{mime}' data from the clipboard: {e}"
            ))
        })?;
        Ok(Box::new(pipe))
    }
}

fn base_mime(mime: &str) -> &str {
    mime.split(';').next().unwrap_or(mime).trim()
}

fn classify_mime(mime: &str) -> Option<ClipboardFormat> {
    if mime.eq_ignore_ascii_case("text/plain;charset=utf-8") {
        return Some(ClipboardFormat::Text(TextFormat::Utf8));
    }
    let base = base_mime(mime);
    if base.eq_ignore_ascii_case("text/uri-list") {
        return Some(ClipboardFormat::Files(FileListFormat::UriList));
    }
    if base.eq_ignore_ascii_case("x-special/gnome-copied-files") {
        return Some(ClipboardFormat::Files(FileListFormat::GnomeCopiedFiles));
    }
    if base.eq_ignore_ascii_case("text/plain") {
        return Some(ClipboardFormat::Text(TextFormat::Plain));
    }
    let images = [
        (ImageFormat::Png, "image/png"),
        (ImageFormat::Jpeg, "image/jpeg"),
        (ImageFormat::Webp, "image/webp"),
        (ImageFormat::Bmp, "image/bmp"),
    ];
    images
        .iter()
        .find(|(_, wanted)| base.eq_ignore_ascii_case(wanted))
        .map(|(format, _)| ClipboardFormat::Image(*format))
}

/// Maps offered Wayland MIME types to neutral formats, keeping the native
/// MIME string that must be used to request the payload.
fn map_mimes(mime_types: &[String]) -> Vec<(ClipboardFormat, String)> {
    let mut formats: Vec<(ClipboardFormat, String)> = Vec::new();
    for mime in mime_types {
        if let Some(format) = classify_mime(mime)
            && !formats.iter().any(|(existing, _)| *existing == format)
        {
            formats.push((format, mime.clone()));
        }
    }
    formats
}

fn watcher_start_error(err: PasteError) -> BackendError {
    let message = match err {
        PasteError::MissingProtocol { name, version } => format!(
            "the Wayland compositor does not support the required protocol {name} (version {version}); \
             wlr-data-control or ext-data-control is required"
        ),
        PasteError::NoSeats => "no seat (input device) found in the Wayland session".to_owned(),
        PasteError::SeatNotFound => "the specified seat was not found".to_owned(),
        PasteError::WaylandConnection(e) => {
            format!("failed to connect to the Wayland compositor: {e}")
        }
        PasteError::SocketOpenError(e) => format!("failed to open the Wayland socket: {e}"),
        other => format!("failed to start clipboard watching: {other}"),
    };
    BackendError::new(message)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mimes(values: &[&str]) -> Vec<String> {
        values.iter().map(|v| (*v).to_owned()).collect()
    }

    fn formats(values: &[&str]) -> Vec<ClipboardFormat> {
        map_mimes(&mimes(values))
            .into_iter()
            .map(|(format, _)| format)
            .collect()
    }

    #[test]
    fn maps_mime_types_to_neutral_formats() {
        assert_eq!(
            formats(&[
                "text/plain",
                "text/uri-list;charset=utf-8",
                "image/png",
                "image/jpeg",
            ]),
            vec![
                ClipboardFormat::Text(TextFormat::Plain),
                ClipboardFormat::Files(FileListFormat::UriList),
                ClipboardFormat::Image(ImageFormat::Png),
                ClipboardFormat::Image(ImageFormat::Jpeg),
            ]
        );

        assert_eq!(
            formats(&["image/png", "text/html"]),
            vec![ClipboardFormat::Image(ImageFormat::Png)]
        );
        assert_eq!(
            formats(&["text/plain;charset=utf-8", "text/plain"]),
            vec![
                ClipboardFormat::Text(TextFormat::Utf8),
                ClipboardFormat::Text(TextFormat::Plain),
            ]
        );
    }

    #[test]
    fn maps_gnome_copied_files_mime() {
        assert_eq!(
            formats(&["x-special/gnome-copied-files", "text/plain"]),
            vec![
                ClipboardFormat::Files(FileListFormat::GnomeCopiedFiles),
                ClipboardFormat::Text(TextFormat::Plain),
            ]
        );
    }

    #[test]
    fn keeps_native_mime_for_receive() {
        let mapped = map_mimes(&mimes(&["text/uri-list;charset=utf-8", "text/plain"]));
        assert_eq!(
            mapped[0],
            (
                ClipboardFormat::Files(FileListFormat::UriList),
                "text/uri-list;charset=utf-8".to_owned()
            )
        );
    }
}
