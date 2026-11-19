//! Locating `hannibal-pty-shim` and building the command that starts it in the container.

use crate::paths::{container_path, exe_dir, shell_join, shell_quote};
use crate::{Error, Result};
use std::path::{Path, PathBuf};

/// File name of the Linux shim binary.
pub const SHIM_FILE_NAME: &str = "hannibal-pty-shim";

/// Environment variable that overrides where [`PtyShim::locate`] looks.
pub const SHIM_ENV_VAR: &str = "HANNIBAL_PTY_SHIM";

const MUSL_TARGET: &str = if cfg!(target_arch = "aarch64") {
    "aarch64-unknown-linux-musl"
} else {
    "x86_64-unknown-linux-musl"
};

/// The Linux PTY shim on the Windows host. hannibal mounts its directory read-only into
/// the container and starts the agent through it, so any image gets a real terminal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PtyShim {
    path: PathBuf,
}

impl PtyShim {
    /// Uses the shim binary at `path`.
    pub fn at(path: impl Into<PathBuf>) -> Result<Self> {
        let path = path.into();
        if path.is_file() {
            Ok(Self { path })
        } else {
            Err(Error::Missing { what: "hannibal-pty-shim", searched: vec![path] })
        }
    }

    /// Finds the shim: `%HANNIBAL_PTY_SHIM%`, then `<exe dir>\linux\hannibal-pty-shim`,
    /// `<exe dir>\hannibal-pty-shim`, then (for `cargo run`) the musl build output in an
    /// enclosing `target` directory.
    pub fn locate() -> Result<Self> {
        let candidates = Self::candidates();
        candidates
            .iter()
            .find(|p| p.is_file())
            .map(|p| Self { path: p.clone() })
            .ok_or(Error::Missing { what: "hannibal-pty-shim", searched: candidates })
    }

    fn candidates() -> Vec<PathBuf> {
        let mut out = Vec::new();
        if let Some(p) = std::env::var_os(SHIM_ENV_VAR) {
            out.push(PathBuf::from(p));
        }
        if let Ok(dir) = exe_dir() {
            out.push(dir.join("linux").join(SHIM_FILE_NAME));
            out.push(dir.join(SHIM_FILE_NAME));
            for ancestor in dir.ancestors().take(4) {
                for profile in ["release", "debug"] {
                    out.push(ancestor.join(MUSL_TARGET).join(profile).join(SHIM_FILE_NAME));
                }
            }
        }
        out
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The directory to mount read-only into the container.
    pub fn mount_dir(&self) -> &Path {
        self.path.parent().unwrap_or(Path::new("."))
    }

    /// A `sh -c` command line that runs `argv` on a pseudo-terminal of `cols`×`rows`.
    ///
    /// Mounted host files may lack the exec bit (or sit on a `noexec` mount), so the shim
    /// is copied to `/tmp` first when it isn't directly executable.
    pub fn command<S: AsRef<str>>(&self, argv: &[S], cols: u16, rows: u16, term: &str) -> Result<String> {
        if argv.is_empty() {
            return Err(Error::Config("the command to run is empty".into()));
        }
        let shim = shell_quote(&container_path(&self.path)?);
        Ok(format!(
            "s={shim}; if [ ! -x \"$s\" ]; then t=/tmp/.hannibal-pty-shim-$$ && cp \"$s\" \"$t\" && chmod 755 \"$t\" && s=\"$t\"; fi; \
             exec \"$s\" --cols {cols} --rows {rows} --term {term} -- {cmd}",
            term = shell_quote(term),
            cmd = shell_join(argv),
        ))
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn command_wraps_argv() {
        let shim = PtyShim { path: PathBuf::from(r"C:\app\linux\hannibal-pty-shim") };
        assert_eq!(shim.mount_dir(), Path::new(r"C:\app\linux"));
        let cmd = shim.command(&["claude", "--model", "a b"], 120, 40, "xterm-256color").unwrap();
        assert!(cmd.starts_with("s=/mnt/c/app/linux/hannibal-pty-shim;"), "{cmd}");
        assert!(cmd.ends_with("--cols 120 --rows 40 --term xterm-256color -- claude --model 'a b'"), "{cmd}");
        assert!(shim.command::<&str>(&[], 1, 1, "x").is_err());
    }
}
