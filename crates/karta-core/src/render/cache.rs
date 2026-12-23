use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use crate::config::{Config, atomic_write};
use crate::error::{RenderError, RenderResult};

/// Save a rendered card to the cache directory.
///
/// The name is a hash of the image itself, so two different cards can never
/// share a file, and rendering the same card again reuses it.
pub(crate) async fn save_png_to_cache(data: Vec<u8>, data_path: &Path) -> RenderResult<PathBuf> {
    let cache_dir = Config::cache_dir(data_path);
    tokio::task::spawn_blocking(move || {
        let digest = Sha256::digest(&data);
        let name: String = digest[..16].iter().map(|b| format!("{b:02x}")).collect();
        let path = cache_dir.join(format!("{name}_card.png"));

        // Written to a file of its own first: another task may be saving or
        // sending the same card right now.
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let unique = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let staged = cache_dir.join(format!("{name}_card.{unique}.part"));

        std::fs::create_dir_all(&cache_dir)?;
        atomic_write(&staged, &data)?;
        std::fs::rename(&staged, &path)?;
        Ok(path)
    })
    .await
    .map_err(|e| RenderError::Other(e.to_string()))?
}
