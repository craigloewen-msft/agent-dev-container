//! Path and shell helpers shared by the rest of the crate.

use crate::{Error, Result};
use std::path::{Path, PathBuf};

/// Turns `path` into an absolute local Windows path string (drive letter form, no
/// `\\?\` prefix), which is the form MXC accepts for mounts and working directories.
pub fn host_path(path: &Path) -> Result<String> {
    let abs = std::path::absolute(path)
        .map_err(|e| Error::io(format!("resolving {}", path.display()), e))?;
    let s = abs.to_string_lossy();
    let s = s.strip_prefix(r"\\?\").unwrap_or(&s);
    let b = s.as_bytes();
    let is_drive_path = b.len() >= 2
        && b[0].is_ascii_alphabetic()
        && b[1] == b':'
        && (b.len() == 2 || b[2] == b'\\' || b[2] == b'/');
    if !is_drive_path || s.starts_with(r"UNC\") {
        return Err(Error::Config(format!(
            "{} is not on a local drive; WSL containers can only mount drive-letter paths",
            path.display()
        )));
    }
    Ok(s.to_string())
}

/// Where `path` (a Windows host path) appears inside the container when mounted:
/// `C:\Users\me\src` → `/mnt/c/Users/me/src`. Matches MXC's mapping.
pub fn container_path(path: &Path) -> Result<String> {
    let host = host_path(path)?;
    let drive = host.as_bytes()[0].to_ascii_lowercase() as char;
    let rest = host[2..].replace('\\', "/");
    let rest = if rest.len() > 1 { rest.trim_end_matches('/') } else { &rest };
    Ok(format!("/mnt/{drive}{rest}"))
}

/// Quotes `arg` for a POSIX shell.
pub fn shell_quote(arg: &str) -> String {
    let safe = !arg.is_empty()
        && arg.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_./=:,+@%".contains(&b));
    if safe {
        arg.to_string()
    } else {
        format!("'{}'", arg.replace('\'', r"'\''"))
    }
}

/// Joins `argv` into a single POSIX shell command line.
pub fn shell_join<S: AsRef<str>>(argv: &[S]) -> String {
    argv.iter().map(|a| shell_quote(a.as_ref())).collect::<Vec<_>>().join(" ")
}

/// Directory containing the running executable.
pub fn exe_dir() -> Result<PathBuf> {
    let exe = std::env::current_exe().map_err(|e| Error::io("locating the running executable", e))?;
    Ok(exe.parent().map(Path::to_path_buf).unwrap_or_default())
}

/// hannibal's per-user data directory: `%LOCALAPPDATA%\hannibal`.
pub fn data_dir() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    base.join("hannibal")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn maps_drive_paths_like_mxc() {
        assert_eq!(container_path(Path::new(r"C:\Users\Me\src")).unwrap(), "/mnt/c/Users/Me/src");
        assert_eq!(container_path(Path::new(r"\\?\D:\data\")).unwrap(), "/mnt/d/data");
        assert_eq!(container_path(Path::new(r"E:\")).unwrap(), "/mnt/e/");
        assert!(container_path(Path::new(r"\\server\share\x")).is_err());
    }

    #[test]
    fn quotes_for_posix_shells() {
        assert_eq!(shell_quote("claude"), "claude");
        assert_eq!(shell_quote("--model=opus"), "--model=opus");
        assert_eq!(shell_quote(""), "''");
        assert_eq!(shell_quote("it's $HOME"), r"'it'\''s $HOME'");
        assert_eq!(shell_join(&["echo", "a b", ";rm"]), "echo 'a b' ';rm'");
    }
}
