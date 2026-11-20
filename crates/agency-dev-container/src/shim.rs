//! The embedded `agency-dev-container-pty-shim` and the command line that starts it in the container.
//!
//! The shim is a static Linux binary built by `build.rs` and embedded in agency-dev-container.exe. At
//! run time it is written to `%LOCALAPPDATA%\agency-dev-container\pty-shim\agency-dev-container-pty-shim-<hash>`,
//! the directory is mounted read-only into the container, and the shim is started as the
//! container's command, so any image gets a real terminal. The directory is the same for
//! every agency-dev-container version (only the file name changes), so a named container, whose mounts
//! are fixed when it is created, keeps working after agency-dev-container is upgraded.

use crate::{Error, Result};
use std::path::{Path, PathBuf};

const SHIM: &[u8] = include_bytes!(env!("AGENCY_DEV_CONTAINER_PTY_SHIM"));
const SHIM_FILE_PREFIX: &str = "agency-dev-container-pty-shim";

/// The directory the shim is installed in; mounted read-only into containers.
pub(crate) fn dir() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
    base.join("agency-dev-container").join("pty-shim")
}

/// Writes the embedded shim to [`dir`] (once per shim version) and returns its path.
pub(crate) fn install() -> Result<PathBuf> {
    let dir = dir();
    let path = dir.join(format!("{SHIM_FILE_PREFIX}-{:016x}", fnv1a(SHIM)));
    if std::fs::metadata(&path).is_ok_and(|m| m.len() == SHIM.len() as u64) {
        return Ok(path);
    }
    std::fs::create_dir_all(&dir).map_err(|e| Error::io(format!("creating {}", dir.display()), e))?;
    // Write under a unique name and rename, so concurrent runs never see a partial file.
    let tmp = dir.join(format!("{SHIM_FILE_PREFIX}.{}.tmp", std::process::id()));
    std::fs::write(&tmp, SHIM).map_err(|e| Error::io(format!("writing {}", tmp.display()), e))?;
    if std::fs::rename(&tmp, &path).is_err() {
        let _ = std::fs::remove_file(&tmp);
        if !path.is_file() {
            return Err(Error::io(format!("writing {}", path.display()), std::io::Error::other("rename failed")));
        }
    }
    Ok(path)
}

/// A `sh -c` command line that runs `argv` on a pseudo-terminal of `cols`×`rows`, using
/// the shim at host path `shim` (inside the mounted [`dir`]).
///
/// Mounted host files may lack the exec bit, so the shim is copied to `/tmp` first when
/// it isn't directly executable.
pub(crate) fn command<S: AsRef<str>>(shim: &Path, argv: &[S], cols: u16, rows: u16, term: &str) -> Result<String> {
    if argv.is_empty() {
        return Err(Error::Config("the command to run is empty".into()));
    }
    let shim = quote(&crate::paths::container_path(shim)?);
    let argv: Vec<String> = argv.iter().map(|a| quote(a.as_ref())).collect();
    Ok(format!(
        "s={shim}; if [ ! -x \"$s\" ]; then t=/tmp/.agency-dev-container-pty-shim-$$ && cp \"$s\" \"$t\" && chmod 755 \"$t\" && s=\"$t\"; fi; \
         exec \"$s\" --cols {cols} --rows {rows} --term {} -- {}",
        quote(term),
        argv.join(" "),
    ))
}

/// Quotes `arg` for a POSIX shell.
pub(crate) fn quote(arg: &str) -> String {
    let safe = !arg.is_empty() && arg.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_./=:,+@%".contains(&b));
    if safe {
        arg.to_string()
    } else {
        format!("'{}'", arg.replace('\'', r"'\''"))
    }
}

fn fnv1a(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |h, &b| (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3))
}
