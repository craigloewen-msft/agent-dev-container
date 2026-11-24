//! Sharing host folders: Windows paths, where they appear in the container, and the set
//! of mounts a run needs.
//!
//! MXC mounts each shared host path at the WSL location for it (`C:\src\app` →
//! `/mnt/c/src/app`), so the container sees only the shared folders and the directories
//! leading to them.

use crate::{Error, Result};
use std::path::Path;

/// How a shared host path is mounted into the container.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Access {
    ReadOnly,
    ReadWrite,
}

/// Where host `path` appears inside the container when it (or a folder containing it) is
/// shared: `C:\src\app` → `/mnt/c/src/app`.
///
/// Relative paths are resolved against the current directory, and existing paths are
/// resolved to their real location (symlinks, junctions and letter case), matching how
/// agency-dev-container mounts them. The path doesn't need to exist. Only paths on a drive letter can
/// be shared, so UNC paths are an error.
pub fn container_path(path: impl AsRef<Path>) -> Result<String> {
    let host = host_path(path.as_ref())?;
    Ok(drive_to_mnt(&host).expect("host_path only returns drive paths"))
}

/// The normalized host spelling agency-dev-container mounts `path` under: absolute, resolved to the
/// real location when it exists, without a `\\?\` prefix, and on a drive letter.
pub(crate) fn host_path(path: &Path) -> Result<String> {
    let absolute = std::path::absolute(path).map_err(|e| Error::io(format!("resolving {}", path.display()), e))?;
    let absolute = strip_verbatim(&absolute.to_string_lossy()).to_string();
    // Canonicalizing resolves links and the on-disk letter case, so different spellings of
    // one folder share one mount. A mapped network drive canonicalizes to a UNC path,
    // which can't be mounted, so keep the drive spelling then.
    let host = match std::fs::canonicalize(path) {
        Ok(real) => {
            let real = strip_verbatim(&real.to_string_lossy()).to_string();
            if drive_to_mnt(&real).is_some() {
                real
            } else {
                absolute
            }
        }
        Err(_) => absolute,
    };
    if drive_to_mnt(&host).is_none() {
        return Err(Error::Config(format!(
            "{host} is not on a drive letter, so it can't be shared with the container"
        )));
    }
    Ok(host)
}

fn strip_verbatim(path: &str) -> &str {
    match path.strip_prefix(r"\\?\") {
        Some(rest) if is_drive_path(rest) || rest.len() == 2 => rest,
        _ => path,
    }
}

/// `C:\x\y` (or `C:/x/y`) → `/mnt/c/x/y`; `None` unless `path` starts with a drive letter.
fn drive_to_mnt(path: &str) -> Option<String> {
    let bytes = path.as_bytes();
    if bytes.len() < 2 || !bytes[0].is_ascii_alphabetic() || bytes[1] != b':' {
        return None;
    }
    let rest = &path[2..];
    if !(rest.is_empty() || rest.starts_with(['\\', '/'])) {
        return None;
    }
    let drive = bytes[0].to_ascii_lowercase() as char;
    Some(format!("/mnt/{drive}{}", rest.replace('\\', "/").trim_end_matches('/')))
}

/// An absolute path on a drive letter, like `C:\x` or `c:/x`.
fn is_drive_path(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && (b[2] == b'\\' || b[2] == b'/')
}

/// Rewrites Windows paths in `argv` to their container paths and returns the rewritten
/// argv plus the host paths that exist and so must be mounted.
///
/// An argument is a path when it is an absolute drive path (`C:\x`, `c:/x`) or a
/// `-flag=` / `--flag=` whose value is one. Everything else is passed through untouched.
pub(crate) fn translate_args<S: AsRef<str>>(argv: &[S]) -> Result<(Vec<String>, Vec<String>)> {
    let mut out = Vec::with_capacity(argv.len());
    let mut mounts = Vec::new();
    let mut translate = |value: &str| -> Result<String> {
        let host = host_path(Path::new(value))?;
        if Path::new(&host).exists() {
            mounts.push(host.clone());
        }
        Ok(drive_to_mnt(&host).expect("host_path only returns drive paths"))
    };
    for arg in argv {
        let arg = arg.as_ref();
        if is_drive_path(arg) {
            out.push(translate(arg)?);
            continue;
        }
        if arg.starts_with('-') {
            if let Some((flag, value)) = arg.split_once('=') {
                if is_drive_path(value) {
                    out.push(format!("{flag}={}", translate(value)?));
                    continue;
                }
            }
        }
        out.push(arg.to_string());
    }
    Ok((out, mounts))
}

/// The host paths to mount for one run, kept minimal: duplicates (in any letter case) and
/// paths already covered by a containing mount with the same access are dropped. A
/// containing mount with different access is kept as a carve-out, e.g. a read-only folder
/// inside a read-write one. When one path is requested both ways, read-write wins.
#[derive(Debug, Default)]
pub(crate) struct MountSet {
    entries: Vec<(String, Access)>,
}

impl MountSet {
    /// Adds normalized host path `host` (from [`host_path`]).
    pub(crate) fn add(&mut self, host: impl Into<String>, access: Access) {
        self.entries.push((host.into(), access));
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// The minimal mounts as `(read-write, read-only)` path lists.
    pub(crate) fn into_lists(self) -> (Vec<String>, Vec<String>) {
        let mut entries = self.entries;
        // Outer paths first, and read-write before read-only for the same path, so each
        // entry is checked against the mounts that will contain it.
        entries.sort_by_key(|(path, access)| (depth(path), *access == Access::ReadOnly));
        let mut kept: Vec<(String, Access)> = Vec::new();
        for (path, access) in entries {
            let nearest = kept.iter().filter(|(outer, _)| contains(outer, &path)).max_by_key(|(outer, _)| depth(outer));
            let redundant = match nearest {
                Some((outer, outer_access)) => same_path(outer, &path) || *outer_access == access,
                None => false,
            };
            if !redundant {
                kept.push((path, access));
            }
        }
        let (rw, ro): (Vec<_>, Vec<_>) = kept.into_iter().partition(|(_, a)| *a == Access::ReadWrite);
        (rw.into_iter().map(|(p, _)| p).collect(), ro.into_iter().map(|(p, _)| p).collect())
    }
}

fn components(path: &str) -> impl Iterator<Item = &str> {
    path.split(['\\', '/']).filter(|c| !c.is_empty())
}

fn depth(path: &str) -> usize {
    components(path).count()
}

/// Whether normalized host path `inner` is `outer` or inside it (case-insensitive).
pub(crate) fn is_within(outer: &Path, inner: &Path) -> bool {
    contains(&outer.to_string_lossy(), &inner.to_string_lossy())
}

/// Whether `outer` is `inner` or one of its ancestors (case-insensitive, per component).
fn contains(outer: &str, inner: &str) -> bool {
    let mut inner = components(inner);
    components(outer).all(|o| inner.next().is_some_and(|i| o.to_lowercase() == i.to_lowercase()))
}

fn same_path(a: &str, b: &str) -> bool {
    depth(a) == depth(b) && contains(a, b)
}
