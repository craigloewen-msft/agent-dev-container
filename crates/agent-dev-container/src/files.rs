//! Writing files that other runs may be reading.

use crate::{Error, Result};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

/// Writes `path` under a unique name beside it and renames that, so a reader never sees a
/// partial file. Its folder must exist.
pub(crate) fn write_whole(path: &Path, contents: impl AsRef<[u8]>) -> Result<()> {
    static WRITES: AtomicU64 = AtomicU64::new(0);
    let n = WRITES.fetch_add(1, Ordering::Relaxed);
    let partial = path.with_extension(format!("{}.{n}.partial", std::process::id()));
    std::fs::write(&partial, contents)
        .map_err(|e| Error::io(format!("writing {}", partial.display()), e))
        .and_then(|()| std::fs::rename(&partial, path).map_err(|e| Error::io(format!("writing {}", path.display()), e)))
        .inspect_err(|_| {
            let _ = std::fs::remove_file(&partial);
        })
}
