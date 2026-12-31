use std::fmt;
use std::io::Read;
use std::sync::Arc;

/// Semantic text formats the core knows how to store.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TextFormat {
    Utf8,
    Plain,
}

/// File-list serializations the core knows how to parse.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FileListFormat {
    UriList,
    GnomeCopiedFiles,
}

/// Image formats the core accepts and stores.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ImageFormat {
    Png,
    Jpeg,
    Webp,
    Bmp,
}

impl ImageFormat {
    pub fn extension(self) -> &'static str {
        match self {
            Self::Png => "png",
            Self::Jpeg => "jpg",
            Self::Webp => "webp",
            Self::Bmp => "bmp",
        }
    }

    pub fn mime(self) -> &'static str {
        match self {
            Self::Png => "image/png",
            Self::Jpeg => "image/jpeg",
            Self::Webp => "image/webp",
            Self::Bmp => "image/bmp",
        }
    }
}

/// Neutral clipboard format descriptor. Platform adapters map native formats
/// (Wayland MIME types, X11 targets, macOS UTIs, Windows clipboard formats)
/// onto these values.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ClipboardFormat {
    Text(TextFormat),
    Files(FileListFormat),
    Image(ImageFormat),
}

impl ClipboardFormat {
    /// Human-readable format name used in diagnostics.
    pub fn mime(self) -> &'static str {
        match self {
            Self::Text(TextFormat::Utf8) => "text/plain;charset=utf-8",
            Self::Text(TextFormat::Plain) => "text/plain",
            Self::Files(FileListFormat::UriList) => "text/uri-list",
            Self::Files(FileListFormat::GnomeCopiedFiles) => "x-special/gnome-copied-files",
            Self::Image(image) => image.mime(),
        }
    }
}

/// An error returned by a platform clipboard backend.
#[derive(Debug, Clone)]
pub struct BackendError(String);

impl BackendError {
    pub fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

impl fmt::Display for BackendError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for BackendError {}

/// One clipboard change. The offer borrows from the watch session and is valid
/// until the next call to [`ClipboardWatch::next_event`].
pub enum ClipboardEvent<'a> {
    Changed(Box<dyn ClipboardOffer + 'a>),
    Cleared,
}

/// Access to the payloads advertised by a single clipboard change.
///
/// The adapter exposes formats and opens lazy byte streams; the core decides
/// which format to use and applies size limits, validation, and storage.
pub trait ClipboardOffer {
    fn formats(&self) -> Vec<ClipboardFormat>;

    fn receive(&mut self, format: ClipboardFormat) -> Result<Box<dyn Read + '_>, BackendError>;
}

/// A running clipboard watch session.
pub trait ClipboardWatch {
    /// Blocks until the next clipboard event. Returns `Ok(None)` after
    /// [`CancelToken::cancel`] has been called.
    fn next_event(&mut self) -> Result<Option<ClipboardEvent<'_>>, BackendError>;

    fn cancel_token(&self) -> Arc<dyn CancelToken>;
}

/// Handle that wakes a blocked clipboard watch.
pub trait CancelToken: Send + Sync {
    fn cancel(&self);
}

/// Platform-specific clipboard implementation.
pub trait ClipboardBackend {
    /// Human-readable backend name for status messages.
    fn name(&self) -> &'static str;

    fn start(&self) -> Result<Box<dyn ClipboardWatch>, BackendError>;
}
