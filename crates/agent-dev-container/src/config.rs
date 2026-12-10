//! Host configuration shared live with the container: the agent in the container uses
//! the same config files as the tool on Windows, on every run and in every container.

use crate::guard::{Check, Snapshot};
use crate::paths;
use crate::shim::quote;
use crate::{Error, Result};
use std::path::{Path, PathBuf};

/// A host config folder or file that the container uses directly, shared read-write: what
/// the agent changes (a sign-in, settings, history) is saved on Windows right away and is
/// there for the next run, in any container. Concurrent runs share it the way concurrent
/// processes on Windows do. With [`writable_only`](Self::writable_only), only the named
/// data in a folder is writable and the rest (settings that run programs) is read-only.
///
/// The path is created when it doesn't exist yet (a folder, or a file with the given
/// initial content), so a first-time setup done in the container is saved on Windows. In the
/// container it is reached through a symlink under the user's `$HOME` (for
/// [`home_dir`](Self::home_dir) and [`home_file`](Self::home_file)), an environment variable
/// set to its container path ([`env`](Self::env)), or both.
#[derive(Debug, Clone)]
pub struct HostConfig {
    host: HostPath,
    initial: Option<Vec<u8>>,
    links: Vec<String>,
    env: Vec<String>,
    /// For a folder: the top-level entries shared read-write, the settings entries created
    /// when missing, and the advice ([`writable_only`](Self::writable_only)).
    writable: Option<(&'static [&'static str], &'static [&'static str], &'static str)>,
    /// Files checked when the run ends ([`watch`](Self::watch)): `(path, parts, advice)`.
    watched: Vec<(&'static str, Parts, &'static str)>,
}

/// Reads the parts of a config file to check.
type Parts = fn(&Path) -> Snapshot;

#[derive(Debug, Clone)]
enum HostPath {
    /// Relative to `%USERPROFILE%`.
    Home(String),
    Path(PathBuf),
}

impl HostConfig {
    /// Folder `rel` in the Windows user profile (`%USERPROFILE%\<rel>`), linked at
    /// `$HOME/<rel>` in the container.
    pub fn home_dir(rel: impl Into<String>) -> Self {
        let rel = rel.into();
        Self { links: vec![rel.clone()], ..Self::new(HostPath::Home(rel)) }
    }

    /// File `rel` in the Windows user profile, linked at `$HOME/<rel>` in the container.
    /// When it doesn't exist it is created with `initial`.
    pub fn home_file(rel: impl Into<String>, initial: impl Into<Vec<u8>>) -> Self {
        Self { initial: Some(initial.into()), ..Self::home_dir(rel) }
    }

    /// Host folder `path`, not linked into `$HOME`: name it in the environment with
    /// [`env`](Self::env), or link it with [`link`](Self::link).
    pub fn dir(path: impl Into<PathBuf>) -> Self {
        Self::new(HostPath::Path(path.into()))
    }

    /// Also links `$HOME/<rel>` in the container to it (unless the image has a real file or
    /// folder there). A folder can be linked at several places, e.g. where a tool on Linux
    /// keeps the config and data that it keeps in one folder on Windows.
    pub fn link(mut self, rel: impl Into<String>) -> Self {
        self.links.push(rel.into());
        self
    }

    fn new(host: HostPath) -> Self {
        Self { host, initial: None, links: Vec::new(), env: Vec::new(), writable: None, watched: Vec::new() }
    }

    /// Also sets environment variable `var` in the container to its container path.
    pub fn env(mut self, var: impl Into<String>) -> Self {
        self.env.push(var.into());
        self
    }

    /// Shares only the folder's data, its top-level entries named `names` (a name starting with
    /// `*` matches every entry ending with the rest, e.g. `*.lock`), read-write: every
    /// other entry there when the run starts is read-only, so the container can't change
    /// settings, hooks or plugins that the tool on Windows would run. The folder itself stays
    /// writable, as tools make short-lived entries in it (Claude Code's sign-in refresh lock
    /// folder) and save data by writing a new file and renaming it into place. So that the
    /// container can't add settings the tool on Windows would follow, the `settings` entries (a
    /// folder when the name ends in `/`, else a file, a JSON one as `{}`) are created first
    /// when missing. A settings entry can also be inside a data folder (`cli/plugins/`): it's
    /// read-only too. (In a WSL distro, shared over NFS, which only shares folders, only the
    /// other folders are read-only.) A new top-level entry, or a change to one, is warned about
    /// with `advice` when the run ends.
    pub fn writable_only(
        mut self,
        names: &'static [&'static str],
        settings: &'static [&'static str],
        advice: &'static str,
    ) -> Self {
        self.writable = Some((names, settings, advice));
        self
    }

    /// Warns with `advice` when the run ends if `parts` of file `rel` (in the folder, or `""`
    /// for this file) changed: for a file that must stay writable but has settings that the
    /// tool on Windows would run.
    pub fn watch(mut self, rel: &'static str, parts: Parts, advice: &'static str) -> Self {
        self.watched.push((rel, parts, advice));
        self
    }

    /// The host path, resolved (`%USERPROFILE%` for the `home_*` constructors).
    pub fn host_path(&self) -> Result<PathBuf> {
        match &self.host {
            HostPath::Path(path) => Ok(path.clone()),
            HostPath::Home(rel) => {
                let profile = std::env::var_os("USERPROFILE")
                    .filter(|p| !p.is_empty())
                    .ok_or_else(|| Error::Config("USERPROFILE is not set, so the home config can't be found".into()))?;
                Ok(Path::new(&profile).join(relative(rel)?.replace('/', "\\")))
            }
        }
    }

    /// Creates the host path if needed and returns what a run needs: the normalized host
    /// path to share, the environment to set and the `$HOME` links to make.
    pub(crate) fn prepare(&self) -> Result<Prepared> {
        let path = self.host_path()?;
        match &self.initial {
            None => std::fs::create_dir_all(&path).map_err(|e| Error::io(format!("creating {}", path.display()), e))?,
            Some(initial) if !path.exists() => {
                if let Some(parent) = path.parent() {
                    std::fs::create_dir_all(parent)
                        .map_err(|e| Error::io(format!("creating {}", parent.display()), e))?;
                }
                create_file(&path, initial)?;
            }
            Some(_) if path.is_dir() => {
                return Err(Error::Config(format!("config file {} is a folder", path.display())));
            }
            Some(_) => {}
        }
        let host = paths::host_path(&path)?;
        let container = paths::container_path(&host)?;
        let links = self.links.iter().map(|rel| Ok((relative(rel)?, container.clone()))).collect::<Result<_>>()?;
        let env = self.env.iter().map(|var| (var.clone(), container.clone())).collect();
        let mut readonly = Vec::new();
        let mut checks = Vec::new();
        if let Some((names, settings, advice)) = self.writable {
            for &entry in settings {
                create_entry(&path, entry)?;
            }
            // Distro folders are shared over NFS, which only shares folders, so only the
            // folders in them can be read-only.
            let files_too = paths::wsl_path(&host).is_none();
            for entry in protected(&path, names) {
                // An entry the user can't read can't be shared read-only (MXC refuses to
                // delegate it), and the container, running as the user, can't read it either.
                if (files_too || entry.is_dir()) && readable(&entry) {
                    // The entry itself, not what it links to.
                    readonly.push(Path::new(&host).join(name(&entry)).to_string_lossy().into_owned());
                }
            }
            // Settings inside data folders, which the loop above leaves writable.
            for &entry in settings {
                let rel = entry.trim_end_matches('/');
                let Some((top, _)) = rel.split_once('/') else { continue };
                if names.iter().any(|n| matches(n, top)) && (files_too || entry.ends_with('/')) {
                    readonly.push(Path::new(&host).join(rel.replace('/', "\\")).to_string_lossy().into_owned());
                }
            }
            let dir = path.clone();
            checks.push(Check::new(host.clone(), advice, move || {
                protected(&dir, names).iter().map(|p| (name(p), stamp(p))).collect()
            }));
        }
        for &(rel, parts, advice) in &self.watched {
            let file = if rel.is_empty() { path.clone() } else { path.join(rel) };
            checks.push(Check::new(file.to_string_lossy().into_owned(), advice, move || parts(&file)));
        }
        Ok(Prepared { host, env, links, readonly, checks })
    }
}

pub(crate) struct Prepared {
    /// The normalized host path, shared read-write.
    pub host: String,
    pub env: Vec<(String, String)>,
    /// `($HOME-relative link, container path it points to)`.
    pub links: Vec<(String, String)>,
    /// Host paths in it to share read-only.
    pub readonly: Vec<String>,
    pub checks: Vec<Check>,
}

/// Creates file `path` with `initial` unless something is there (never clobbering a file
/// another process created meanwhile).
fn create_file(path: &Path, initial: &[u8]) -> Result<()> {
    match std::fs::OpenOptions::new().write(true).create_new(true).open(path) {
        Ok(mut file) => std::io::Write::write_all(&mut file, initial)
            .map_err(|e| Error::io(format!("writing {}", path.display()), e)),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(e) => Err(Error::io(format!("creating {}", path.display()), e)),
    }
}

/// Creates entry `entry` of folder `dir` (a folder when it ends in `/`, else a file, a JSON
/// one as `{}`) when it's missing.
fn create_entry(dir: &Path, entry: &str) -> Result<()> {
    let path = dir.join(entry.trim_end_matches('/'));
    if path.exists() {
        return Ok(());
    }
    if entry.ends_with('/') {
        std::fs::create_dir_all(&path).map_err(|e| Error::io(format!("creating {}", path.display()), e))
    } else {
        create_file(&path, if entry.ends_with(".json") { b"{}" } else { b"" })
    }
}

/// The top-level entries of folder `dir` not named in `writable`.
fn protected(dir: &Path, writable: &[&str]) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else { return Vec::new() };
    let mut found: Vec<PathBuf> =
        entries.flatten().map(|e| e.path()).filter(|p| !writable.iter().any(|w| matches(w, &name(p)))).collect();
    found.sort();
    found
}

/// Whether entry `name` is the one `pattern` names (ignoring case and a trailing `/`), or ends
/// with what follows a leading `*`.
fn matches(pattern: &str, name: &str) -> bool {
    let pattern = pattern.trim_end_matches('/');
    match pattern.strip_prefix('*') {
        Some(suffix) => name.to_ascii_lowercase().ends_with(&suffix.to_ascii_lowercase()),
        None => pattern.eq_ignore_ascii_case(name),
    }
}

/// Whether the user can read entry `path` (list it, for a folder). A link is shared as itself.
fn readable(path: &Path) -> bool {
    if path.symlink_metadata().is_ok_and(|m| m.file_type().is_symlink()) {
        return true;
    }
    match std::fs::read_dir(path) {
        Ok(_) => true,
        Err(_) if path.is_dir() => false,
        Err(_) => std::fs::File::open(path).is_ok(),
    }
}

fn name(path: &Path) -> String {
    path.file_name().unwrap_or_default().to_string_lossy().into_owned()
}

/// A file's size and modified time. Read-only folders can't change, so a folder is just there.
fn stamp(path: &Path) -> String {
    match std::fs::metadata(path) {
        Ok(meta) if meta.is_dir() => "folder".into(),
        Ok(meta) => format!("{} bytes, modified {:?}", meta.len(), meta.modified().ok()),
        Err(_) => "gone".into(),
    }
}

/// `rel` as a clean `/`-separated relative path, or an error.
fn relative(rel: &str) -> Result<String> {
    let parts: Vec<&str> = rel.split(['/', '\\']).filter(|p| !p.is_empty() && *p != ".").collect();
    let absolute = rel.starts_with(['/', '\\']) || rel.as_bytes().get(1) == Some(&b':');
    if parts.is_empty() || absolute || parts.contains(&"..") {
        return Err(Error::Config(format!("{rel:?} must be a path relative to the home folder")));
    }
    Ok(parts.join("/"))
}

/// Shell code that writes `contents` to `$HOME/<rel>`, replacing what's there (a symlink
/// itself, not what it points to), or warns when it can't.
pub(crate) fn write_command(rel: &str, contents: &str) -> Result<String> {
    Ok(format!(
        "f=\"$HOME\"/{rel}; {{ mkdir -p \"${{f%/*}}\" && rm -f \"$f\" && printf '%s' {contents} > \"$f\"; }} 2>/dev/null \
         || echo \"agent-dev-container: couldn't write $f\" >&2; ",
        rel = quote(&relative(rel)?),
        contents = quote(contents),
    ))
}

/// Shell code that links `$HOME/<rel>` to `target` unless a real file or folder is there.
pub(crate) fn link_command(rel: &str, target: &str) -> String {
    format!(
        "l=\"$HOME\"/{rel}; if [ -L \"$l\" ] || [ ! -e \"$l\" ]; then mkdir -p \"${{l%/*}}\" && ln -sfn {target} \"$l\"; \
         else echo \"agent-dev-container: $l already exists in the container, so it doesn't use the shared {target}\" >&2; fi; ",
        rel = quote(rel),
        target = quote(target),
    )
}
