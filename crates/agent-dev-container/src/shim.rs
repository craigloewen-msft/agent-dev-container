//! The embedded `agent-dev-container-pty-shim` and the command line that starts it in the container.
//!
//! The shim is a static Linux binary built by `build.rs` and embedded in agent-dev-container.exe. At
//! run time it is written to `%LOCALAPPDATA%\agent-dev-container\pty-shim\agent-dev-container-pty-shim-<hash>`,
//! the directory is mounted read-only into the container, and the shim is started as the
//! container's command, so any image gets a real terminal. The directory is the same for
//! every agent-dev-container version (only the file name changes). A shim's modification time is
//! when a run last used it, so the ones of other versions can be removed ([`remove_old`]).

use crate::{attach, images, Error, Result};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

const SHIM: &[u8] = include_bytes!(env!("AGENT_DEV_CONTAINER_PTY_SHIM"));
const SHIM_FILE_PREFIX: &str = "agent-dev-container-pty-shim";

/// The directory the shim is installed in; mounted read-only into containers.
pub(crate) fn dir() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
    base.join("agent-dev-container").join("pty-shim")
}

/// The name of the embedded shim's file.
fn file_name() -> String {
    format!("{SHIM_FILE_PREFIX}-{:016x}", fnv1a(SHIM))
}

/// Writes the embedded shim to [`dir`] (once per shim version), or marks it as used now, and
/// returns its path.
pub(crate) fn install() -> Result<PathBuf> {
    let dir = dir();
    let path = dir.join(file_name());
    if std::fs::metadata(&path).is_ok_and(|m| m.len() == SHIM.len() as u64) {
        let _ = touch(&path);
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

/// Sets `path`'s modification time to now. A container may have the file open, which rules out
/// opening it for writing, so only its attributes are.
fn touch(path: &Path) -> std::io::Result<()> {
    use std::os::windows::fs::OpenOptionsExt;
    const FILE_WRITE_ATTRIBUTES: u32 = 0x100;
    std::fs::OpenOptions::new().access_mode(FILE_WRITE_ATTRIBUTES).open(path)?.set_modified(SystemTime::now())
}

/// Removes other versions' shims (and leftovers of interrupted writes) not used for
/// [`images::KEEP_DAYS`], unless a run is live: its container may use one.
pub(crate) fn remove_old() {
    let Ok(entries) = std::fs::read_dir(dir()) else { return };
    let unused = Duration::from_secs(images::KEEP_DAYS * 86_400);
    let current = file_name();
    let old: Vec<PathBuf> = entries
        .flatten()
        .filter(|entry| {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            name.starts_with(SHIM_FILE_PREFIX)
                && name != current
                && entry.metadata().is_ok_and(|meta| images::age(&meta) > unused)
        })
        .map(|entry| entry.path())
        .collect();
    if old.is_empty() || attach::any_running() {
        return;
    }
    for path in old {
        let _ = std::fs::remove_file(path);
    }
}

/// A `sh -c` command line that runs `argv` on a pseudo-terminal of `cols`×`rows`, using
/// the shim at host path `shim` (inside the mounted [`dir`]).
pub(crate) fn command<S: AsRef<str>>(shim: &Path, argv: &[S], cols: u16, rows: u16, term: &str) -> Result<String> {
    if argv.is_empty() {
        return Err(Error::Config("the command to run is empty".into()));
    }
    let argv: Vec<String> = argv.iter().map(|a| quote(a.as_ref())).collect();
    start(shim, &format!("--cols {cols} --rows {rows} --term {} -- {}", quote(term), argv.join(" ")))
}

/// A `sh -c` script that runs its arguments with the environment of the container's first
/// process, using the shim at host path `shim`.
pub(crate) fn attach_script(shim: &Path) -> Result<String> {
    start(shim, "--attach -- \"$@\"")
}

/// Shell code that becomes the shim at host path `shim`, with `args` (shell code too).
///
/// Mounted host files may lack the exec bit, so the shim is copied to `/tmp` first when
/// it isn't directly executable.
fn start(shim: &Path, args: &str) -> Result<String> {
    let shim = quote(&crate::paths::container_path(shim)?);
    Ok(format!(
        "s={shim}; if [ ! -x \"$s\" ]; then t=/tmp/.agent-dev-container-pty-shim-$$ && cp \"$s\" \"$t\" && chmod 755 \"$t\" && s=\"$t\"; fi; \
         exec \"$s\" {args}"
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
