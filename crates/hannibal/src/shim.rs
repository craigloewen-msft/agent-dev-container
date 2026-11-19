//! The embedded `hannibal-pty-shim` and the command line that starts it in the container.
//!
//! The shim is a static Linux binary built by `build.rs` and embedded in the library. At
//! run time it is written to a per-version host directory, mounted read-only into the
//! container, and started as the container's command, so any image gets a real terminal.

use crate::{Error, Result};
use std::path::{Path, PathBuf};

const SHIM: &[u8] = include_bytes!(env!("HANNIBAL_PTY_SHIM"));
const SHIM_FILE_NAME: &str = "hannibal-pty-shim";

/// Writes the embedded shim to the host (once per shim version) and returns its directory.
pub(crate) fn install() -> Result<PathBuf> {
    let base = std::env::var_os("LOCALAPPDATA").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
    let dir = base.join("hannibal").join("pty-shim").join(format!("{:016x}", fnv1a(SHIM)));
    let path = dir.join(SHIM_FILE_NAME);
    if std::fs::metadata(&path).is_ok_and(|m| m.len() == SHIM.len() as u64) {
        return Ok(dir);
    }
    std::fs::create_dir_all(&dir).map_err(|e| Error::io(format!("creating {}", dir.display()), e))?;
    // Write under a unique name and rename, so concurrent runs never see a partial file.
    let tmp = dir.join(format!("{SHIM_FILE_NAME}.{}.tmp", std::process::id()));
    std::fs::write(&tmp, SHIM).map_err(|e| Error::io(format!("writing {}", tmp.display()), e))?;
    if std::fs::rename(&tmp, &path).is_err() {
        let _ = std::fs::remove_file(&tmp);
        if !path.is_file() {
            return Err(Error::io(format!("writing {}", path.display()), std::io::Error::other("rename failed")));
        }
    }
    Ok(dir)
}

/// A `sh -c` command line that runs `argv` on a pseudo-terminal of `cols`×`rows`, using
/// the shim mounted from `shim_dir`.
///
/// Mounted host files may lack the exec bit, so the shim is copied to `/tmp` first when
/// it isn't directly executable.
pub(crate) fn command<S: AsRef<str>>(shim_dir: &Path, argv: &[S], cols: u16, rows: u16, term: &str) -> Result<String> {
    if argv.is_empty() {
        return Err(Error::Config("the command to run is empty".into()));
    }
    let shim = quote(&format!("{}/{SHIM_FILE_NAME}", container_path(shim_dir)?));
    let argv: Vec<String> = argv.iter().map(|a| quote(a.as_ref())).collect();
    Ok(format!(
        "s={shim}; if [ ! -x \"$s\" ]; then t=/tmp/.hannibal-pty-shim-$$ && cp \"$s\" \"$t\" && chmod 755 \"$t\" && s=\"$t\"; fi; \
         exec \"$s\" --cols {cols} --rows {rows} --term {} -- {}",
        quote(term),
        argv.join(" "),
    ))
}

/// Where MXC mounts host path `path` (`C:\x\y` → `/mnt/c/x/y`).
fn container_path(path: &Path) -> Result<String> {
    let host = std::path::absolute(path).map_err(|e| Error::io(format!("resolving {}", path.display()), e))?;
    let host = host.to_string_lossy();
    let host = host.strip_prefix(r"\\?\").unwrap_or(&host);
    let bytes = host.as_bytes();
    if bytes.len() < 2 || !bytes[0].is_ascii_alphabetic() || bytes[1] != b':' {
        return Err(Error::Config(format!("{host} is not on a drive letter, so it can't be mounted")));
    }
    let drive = bytes[0].to_ascii_lowercase() as char;
    Ok(format!("/mnt/{drive}{}", host[2..].replace('\\', "/").trim_end_matches('/')))
}

/// Quotes `arg` for a POSIX shell.
fn quote(arg: &str) -> String {
    let safe = !arg.is_empty()
        && arg.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_./=:,+@%".contains(&b));
    if safe {
        arg.to_string()
    } else {
        format!("'{}'", arg.replace('\'', r"'\''"))
    }
}

fn fnv1a(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |h, &b| (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3))
}
