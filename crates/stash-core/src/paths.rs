use std::path::PathBuf;

/// Platform-resolved locations used by the core. The core itself never reads
/// environment variables or assumes a particular OS directory convention.
#[derive(Debug, Clone)]
pub struct Paths {
    pub db: PathBuf,
    pub images_dir: PathBuf,
}
