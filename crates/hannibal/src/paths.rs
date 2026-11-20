//! Sharing host folders: Windows paths, where they appear in the container, and the set
//! of mounts a run needs.
//!
//! MXC mounts each shared host path at the WSL location for it (`C:\src\app` →
//! `/mnt/c/src/app`), so the container sees only the shared folders and the directories
//! leading to them.

use crate::{Error, Result};
use std::path::Path;

/// How a shared host path is mounted into the container.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Access {
    ReadOnly,
    ReadWrite,
}

/// Where host `path` appears inside the container when it (or a folder containing it) is
/// shared: `C:\src\app` → `/mnt/c/src/app`.
///
/// Relative paths are resolved against the current directory, and existing paths are
/// resolved to their real location (symlinks, junctions and letter case), matching how
/// hannibal mounts them. The path doesn't need to exist. Only paths on a drive letter can
/// be shared, so UNC paths are an error.
pub fn container_path(path: impl AsRef<Path>) -> Result<String> {
    let host = host_path(path.as_ref())?;
    Ok(drive_to_mnt(&host).expect("host_path only returns drive paths"))
}

/// The normalized host spelling hannibal mounts `path` under: absolute, resolved to the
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

/// Whether `outer` is `inner` or one of its ancestors (case-insensitive, per component).
fn contains(outer: &str, inner: &str) -> bool {
    let mut inner = components(inner);
    components(outer).all(|o| inner.next().is_some_and(|i| o.to_lowercase() == i.to_lowercase()))
}

fn same_path(a: &str, b: &str) -> bool {
    depth(a) == depth(b) && contains(a, b)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lists(entries: &[(&str, Access)]) -> (Vec<String>, Vec<String>) {
        let mut set = MountSet::default();
        for (path, access) in entries {
            set.add(*path, *access);
        }
        set.into_lists()
    }

    #[test]
    fn container_paths_follow_the_wsl_convention() {
        assert_eq!(drive_to_mnt(r"C:\src\app").as_deref(), Some("/mnt/c/src/app"));
        assert_eq!(drive_to_mnt("D:/data/").as_deref(), Some("/mnt/d/data"));
        assert_eq!(drive_to_mnt(r"C:\").as_deref(), Some("/mnt/c"));
        assert_eq!(drive_to_mnt(r"\\server\share"), None);
        assert_eq!(drive_to_mnt("C:relative"), None);
        assert_eq!(strip_verbatim(r"\\?\C:\x"), r"C:\x");
        assert_eq!(strip_verbatim(r"\\?\UNC\server\share"), r"\\?\UNC\server\share");
    }

    #[test]
    fn unc_paths_cannot_be_shared() {
        assert!(matches!(container_path(r"\\localhost\hannibal-no-such-share\x"), Err(Error::Config(_))));
    }

    #[test]
    fn existing_paths_resolve_to_their_real_case() {
        let dir = std::env::temp_dir().join("hannibal-paths-test-Case");
        std::fs::create_dir_all(&dir).unwrap();
        let upper = dir.to_string_lossy().to_uppercase();
        assert_eq!(container_path(&upper).unwrap(), container_path(&dir).unwrap());
        assert!(container_path(&dir).unwrap().ends_with("/hannibal-paths-test-Case"));
    }

    #[test]
    fn args_with_windows_paths_are_translated_and_existing_ones_mounted() {
        let dir = std::env::temp_dir().join("hannibal-paths-test-args");
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("settings.json");
        std::fs::write(&file, "{}").unwrap();
        let missing = dir.join("missing");
        let (dir_s, file_s, missing_s) = (
            dir.to_string_lossy().into_owned(),
            file.to_string_lossy().into_owned(),
            missing.to_string_lossy().into_owned(),
        );
        let argv = [
            "claude",
            "--add-dir",
            dir_s.as_str(),
            &format!("--settings={file_s}"),
            missing_s.as_str(),
            "relative\\path",
            "https://example.com/x",
            "--model=sonnet",
            "-p",
            "explain C:\\x",
        ];
        let (out, mounts) = translate_args(&argv).unwrap();
        let (dir_c, file_c, missing_c) =
            (container_path(&dir).unwrap(), container_path(&file).unwrap(), container_path(&missing).unwrap());
        assert!(dir_c.starts_with("/mnt/"));
        assert_eq!(
            out,
            [
                "claude",
                "--add-dir",
                &dir_c,
                &format!("--settings={file_c}"),
                &missing_c,
                "relative\\path",
                "https://example.com/x",
                "--model=sonnet",
                "-p",
                "explain C:\\x",
            ]
        );
        assert_eq!(mounts, [host_path(&dir).unwrap(), host_path(&file).unwrap()]);
    }

    #[test]
    fn duplicate_and_nested_mounts_with_the_same_access_are_dropped() {
        let (rw, ro) = lists(&[
            (r"C:\proj\sub", Access::ReadWrite),
            (r"C:\proj", Access::ReadWrite),
            (r"c:\PROJ", Access::ReadWrite),
            (r"C:\proj\sub\file.txt", Access::ReadWrite),
            (r"C:\project2", Access::ReadWrite),
        ]);
        assert_eq!(rw, [r"C:\proj", r"C:\project2"]);
        assert!(ro.is_empty());
    }

    #[test]
    fn read_write_wins_for_the_same_path() {
        let (rw, ro) = lists(&[(r"C:\proj", Access::ReadOnly), (r"C:\PROJ", Access::ReadWrite)]);
        assert_eq!(rw, [r"C:\PROJ"]);
        assert!(ro.is_empty());
    }

    #[test]
    fn nested_mounts_with_different_access_are_kept_as_carve_outs() {
        let (rw, ro) = lists(&[
            (r"C:\a", Access::ReadWrite),
            (r"C:\a\b", Access::ReadOnly),
            (r"C:\a\b\c", Access::ReadWrite),
            (r"C:\a\b\c\d", Access::ReadWrite),
            (r"C:\a\b\e", Access::ReadOnly),
        ]);
        assert_eq!(rw, [r"C:\a", r"C:\a\b\c"]);
        assert_eq!(ro, [r"C:\a\b"]);
    }
}
