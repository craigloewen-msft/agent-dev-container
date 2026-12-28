//! Sharing host folders: Windows paths, where they appear in the container, and the set
//! of mounts a run needs.
//!
//! MXC mounts each shared host path at the WSL location for it (`C:\src\app` →
//! `/mnt/c/src/app`), so the container sees only the shared folders and the directories
//! leading to them. Folders in a WSL distro (`\\wsl.localhost\Debian\home\me\app`) appear
//! at their path in the distro (`/home/me/app`), served from the distro ([`crate::wsl`]).

use crate::{Error, Result};
use std::path::{Path, PathBuf};

/// How a shared host path is mounted into the container.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Access {
    ReadOnly,
    ReadWrite,
}

/// Where host `path` appears inside the container when it (or a folder containing it) is
/// shared: `C:\src\app` → `/mnt/c/src/app`, `\\wsl.localhost\Debian\home\me\app` →
/// `/home/me/app`.
///
/// Relative paths are resolved against the current directory, and existing paths are
/// resolved to their real location (symlinks, junctions and letter case), matching how
/// agent-dev-container mounts them. The path doesn't need to exist. Only paths on a drive letter or
/// in a WSL distro can be shared, so other UNC paths are an error.
pub fn container_path(path: impl AsRef<Path>) -> Result<String> {
    let host = host_path(path.as_ref())?;
    Ok(to_container(&host).expect("host_path only returns mountable paths"))
}

/// The normalized host spelling agent-dev-container mounts `path` under: absolute, resolved to the
/// real location when it exists, without a `\\?\` prefix, and on a drive letter or in a WSL
/// distro (as `\\wsl.localhost\<distro>\...`; a distro's `/mnt/<drive>` folders are given as
/// the drive path they are). Other paths are refused before anything is opened, but links are
/// followed wherever they lead: see [`refuse_network`].
pub(crate) fn host_path(path: &Path) -> Result<String> {
    let absolute = absolute(path).map_err(|e| Error::io(format!("resolving {}", path.display()), e))?;
    if to_container(&absolute).is_none() {
        return Err(Error::Config(format!(
            "{absolute} is not on a drive letter or in a WSL distro, so it can't be shared with the container"
        )));
    }
    // Canonicalizing resolves links and the on-disk letter case, so different spellings of
    // one folder share one mount. A mapped network drive canonicalizes to a UNC path,
    // which can't be mounted, so keep the drive spelling then.
    let real = std::fs::canonicalize(&absolute).ok().map(|real| normalize(&strip_verbatim(&real.to_string_lossy())));
    Ok(real.filter(|real| to_container(real).is_some()).unwrap_or(absolute))
}

/// `path` as an absolute path, by its text alone: without `.`, `..` or a `\\?\` prefix, and
/// [normalized](normalize).
fn absolute(path: &Path) -> std::io::Result<String> {
    let plain = strip_verbatim(&std::path::absolute(path)?.to_string_lossy());
    Ok(normalize(&std::path::absolute(plain)?.to_string_lossy()))
}

/// The network share (or device) that opening `path` would reach, found without contacting
/// it: Windows can sign in to a server it opens a path on, so a path from a definition that
/// isn't approved is checked with this first. Mapped drives don't count, since the user chose
/// their server, and nor do links leading to folder `chosen` (see [`chosen_folder`]).
pub(crate) fn network_target(path: &Path, chosen: &Path) -> Option<String> {
    /// The most links Windows follows in one path.
    const MAX_LINKS: usize = 63;
    let mut path = absolute(path).ok()?;
    for _ in 0..=MAX_LINKS {
        if wsl_path(&path).is_some() {
            return None;
        }
        if to_container(&path).is_none() {
            return Some(path.trim_end_matches('\\').to_string());
        }
        // The outermost link is replaced first, so looking at the next one doesn't follow it.
        // Without a trailing `\`, which would follow the last one.
        let full: PathBuf = Path::new(&path).components().collect();
        let mut folders: Vec<&Path> = full.ancestors().filter(|f| !is_within(f, chosen)).collect();
        folders.reverse();
        let followed = folders.into_iter().find_map(|link| {
            if !link.symlink_metadata().ok()?.is_symlink() {
                return None;
            }
            let target = std::fs::read_link(link).ok()?;
            // A disk mounted in a folder, not a path on one.
            if target.to_string_lossy().strip_prefix(r"\\?\Volume{").is_some_and(|id| id.ends_with(r"}\")) {
                return None;
            }
            Some(link.parent()?.join(target).join(full.strip_prefix(link).ok()?))
        })?;
        path = absolute(&followed).ok()?;
    }
    None
}

/// An error if opening `path` would reach the network (see [`network_target`]).
pub(crate) fn refuse_network(path: &Path, chosen: &Path) -> Result<()> {
    match network_target(path, chosen) {
        Some(target) => Err(Error::DevContainer(format!(
            "{} is on a network share or device ({target}), which isn't opened for a dev container definition; \
             copy it to a local folder or use a mapped drive",
            path.display()
        ))),
        None => Ok(()),
    }
}

/// The folder the user chose by running definition `config` in `workspace`: the workspace, or
/// the definition's folder if it's elsewhere (`--config`). The links leading to it are theirs.
pub(crate) fn chosen_folder<'a>(config: &'a Path, workspace: &'a Path) -> &'a Path {
    match config.parent() {
        Some(folder) if !is_within(workspace, config) => folder,
        _ => workspace,
    }
}

fn strip_verbatim(path: &str) -> String {
    if let Some(unc) = path.strip_prefix(r"\\?\UNC\") {
        return format!(r"\\{unc}");
    }
    match path.strip_prefix(r"\\?\") {
        Some(rest) if is_drive_path(rest) || rest.len() == 2 => rest.to_string(),
        _ => path.to_string(),
    }
}

/// Spells a WSL path `\\wsl.localhost\<distro>\...` (also for `\\wsl$`), or, for a distro's
/// `/mnt/<drive>/...`, as that drive path. Other paths are returned as they are.
fn normalize(path: &str) -> String {
    let Some((distro, linux)) = wsl_path(path) else {
        return path.to_string();
    };
    let mut parts = linux.splitn(4, '/').skip(1);
    if let (Some("mnt"), Some(drive)) = (parts.next(), parts.next()) {
        if drive.len() == 1 && drive.as_bytes()[0].is_ascii_alphabetic() {
            return format!(r"{}:\{}", drive.to_ascii_uppercase(), parts.next().unwrap_or("").replace('/', r"\"));
        }
    }
    format!(r"\\wsl.localhost\{distro}{}", linux.replace('/', r"\"))
}

/// `\\wsl.localhost\<distro>\x\y` or `\\wsl$\<distro>\x\y` (either slash) → the distro and
/// `/x/y`; `None` for other paths.
pub(crate) fn wsl_path(path: &str) -> Option<(String, String)> {
    let path = path.replace('/', r"\");
    let lower = path.to_ascii_lowercase();
    let rest = [r"\\wsl.localhost\", r"\\wsl$\"]
        .iter()
        .find(|prefix| lower.starts_with(*prefix))
        .map(|prefix| &path[prefix.len()..])?;
    let (distro, linux) = rest.split_once('\\').unwrap_or((rest, ""));
    if ["", ".", ".."].contains(&distro) {
        return None;
    }
    let linux: Vec<&str> = linux.split('\\').filter(|c| !c.is_empty()).collect();
    Some((distro.to_string(), format!("/{}", linux.join("/"))))
}

/// Where `path`, from a definition for host folder `workspace`, is on the host: for a
/// workspace in a WSL distro, an absolute Linux path (`/home/me/x`) is in that distro.
pub(crate) fn definition_path(path: &str, workspace: &Path) -> PathBuf {
    match wsl_path(&workspace.to_string_lossy()) {
        Some((distro, _)) if path.starts_with('/') => {
            PathBuf::from(format!(r"\\wsl.localhost\{distro}{}", path.replace('/', r"\")))
        }
        _ => PathBuf::from(path),
    }
}

/// Where normalized host path `host` appears in the container; `None` if it can't be shared.
fn to_container(host: &str) -> Option<String> {
    drive_to_mnt(host).or_else(|| wsl_path(host).map(|(_, linux)| linux))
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
        Ok(to_container(&host).expect("host_path only returns mountable paths"))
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
#[derive(Debug, Default, Clone)]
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

/// Whether `outer` is `inner` or one of its ancestors (per component; case-insensitive
/// except in WSL distros, whose files are case-sensitive).
fn contains(outer: &str, inner: &str) -> bool {
    let fold = wsl_path(outer).is_none() && wsl_path(inner).is_none();
    let mut inner = components(inner);
    components(outer)
        .all(|o| inner.next().is_some_and(|i| if fold { o.to_lowercase() == i.to_lowercase() } else { o == i }))
}

fn same_path(a: &str, b: &str) -> bool {
    depth(a) == depth(b) && contains(a, b)
}
