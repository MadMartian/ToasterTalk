//! Atomic, durable file replacement shared by the room store and the keyring.

use std::path::{Path, PathBuf};
use tracing::debug;

/// Replace `path` with `contents` **atomically**: write a sibling temp file, `fsync`
/// it, then `rename` it over the real path.
///
/// A plain `fs::write` truncates the target before writing, so a crash, kill, or full
/// disk mid-write leaves a truncated or empty file — which the next startup cannot
/// parse. `rename` within the same directory is atomic on POSIX, so a reader either
/// sees the whole previous file or the whole new one, never a partial write. The
/// `fsync` on the temp file orders its contents before the rename; the directory
/// `fsync` afterward makes the rename itself durable across power loss.
///
/// On an error the previous file is untouched. Runs on the blocking pool.
pub async fn replace(path: PathBuf, contents: String) -> std::io::Result<()> {
    tokio::task::spawn_blocking(move || replace_blocking(&path, &contents))
        .await
        .map_err(std::io::Error::other)?
}

fn replace_blocking(path: &Path, contents: &str) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }

    // Temp file must be a sibling: `rename` is only atomic within one filesystem.
    let mut tmp_name = path
        .file_name()
        .ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("path has no file name: {}", path.display()),
            )
        })?
        .to_os_string();
    tmp_name.push(".tmp");
    let tmp_path = path.with_file_name(tmp_name);

    let written = (|| {
        let mut f = std::fs::File::create(&tmp_path)?;
        std::io::Write::write_all(&mut f, contents.as_bytes())?;
        f.sync_all()?;
        drop(f);
        std::fs::rename(&tmp_path, path)
    })();
    if written.is_err() {
        // Leave the previous file untouched; drop the partial temp file.
        let _ = std::fs::remove_file(&tmp_path);
        return written;
    }

    // Durably record the rename itself. Not all platforms support opening a directory
    // for fsync (Windows notably does not), so a failure here is logged and tolerated:
    // the rename has already happened and is visible.
    if let Some(parent) = path.parent() {
        if let Err(e) = std::fs::File::open(parent).and_then(|dir| dir.sync_all()) {
            debug!(
                path = %parent.display(),
                error = %e,
                "could not fsync directory; rename is visible but may not survive power loss"
            );
        }
    }
    Ok(())
}
