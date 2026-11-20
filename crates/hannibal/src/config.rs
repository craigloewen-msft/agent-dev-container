//! Host configuration shared live with the container: the agent in the container uses
//! the same config files as the tool on Windows, on every run and in every container.

use crate::paths::{self, Access};
use crate::shim::quote;
use crate::{Error, Result};
use std::path::{Path, PathBuf};

/// A host config folder or file that the container uses directly, shared read-write: what
/// the agent changes (a sign-in, settings, history) is saved on Windows right away and is
/// there for the next run, in any container. Concurrent runs share it the way concurrent
/// processes on Windows do.
///
/// The path is created when it doesn't exist yet (a folder, or a file with the given
/// initial content), so a first-time setup done in the container is saved on Windows. In the
/// container it is reached through a symlink under the user's `$HOME` ([`link`](Self::link),
/// the default for [`home_dir`](Self::home_dir) and [`home_file`](Self::home_file)), an
/// environment variable set to its container path ([`env`](Self::env)), or both.
///
/// ```no_run
/// use hannibal::{HostConfig, Sandbox};
///
/// Sandbox::new("my-agent:1.0")
///     .config(HostConfig::home_dir(".my-agent"))                // %USERPROFILE%\.my-agent ↔ ~/.my-agent
///     .config(HostConfig::home_file(".my-agent.json", "{}"))    // %USERPROFILE%\.my-agent.json ↔ ~/.my-agent.json
///     .run_interactive(&["my-agent"])?;
/// # Ok::<_, hannibal::Error>(())
/// ```
#[derive(Debug, Clone)]
pub struct HostConfig {
    host: HostPath,
    initial: Option<Vec<u8>>,
    links: Vec<String>,
    env: Vec<String>,
}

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
        Self { host: HostPath::Home(rel.clone()), initial: None, links: vec![rel], env: Vec::new() }
    }

    /// File `rel` in the Windows user profile, linked at `$HOME/<rel>` in the container.
    /// When it doesn't exist it is created with `initial`.
    pub fn home_file(rel: impl Into<String>, initial: impl Into<Vec<u8>>) -> Self {
        Self { initial: Some(initial.into()), ..Self::home_dir(rel) }
    }

    /// Host folder `path`. It is neither linked nor named in the environment unless you add
    /// [`link`](Self::link) or [`env`](Self::env).
    pub fn dir(path: impl Into<PathBuf>) -> Self {
        Self { host: HostPath::Path(path.into()), initial: None, links: Vec::new(), env: Vec::new() }
    }

    /// Host file `path`, created with `initial` when it doesn't exist.
    pub fn file(path: impl Into<PathBuf>, initial: impl Into<Vec<u8>>) -> Self {
        Self { initial: Some(initial.into()), ..Self::dir(path) }
    }

    /// Also links it at `$HOME/<rel>` in the container (`rel` is relative, `/`-separated).
    ///
    /// The link is made at the start of every run. When `$HOME/<rel>` is a real file or
    /// folder (e.g. one the image or an earlier run created) it is left alone, with a warning
    /// on stderr.
    pub fn link(mut self, rel: impl Into<String>) -> Self {
        self.links.push(rel.into());
        self
    }

    /// Also sets environment variable `var` in the container to its container path.
    pub fn env(mut self, var: impl Into<String>) -> Self {
        self.env.push(var.into());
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

    /// Whether the host path exists yet (before a run creates it).
    pub fn exists(&self) -> Result<bool> {
        Ok(self.host_path()?.exists())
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
                // create_new: never clobber a file another process created meanwhile.
                match std::fs::OpenOptions::new().write(true).create_new(true).open(&path) {
                    Ok(mut file) => std::io::Write::write_all(&mut file, initial)
                        .map_err(|e| Error::io(format!("writing {}", path.display()), e))?,
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                    Err(e) => return Err(Error::io(format!("creating {}", path.display()), e)),
                }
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
        Ok(Prepared { host, access: Access::ReadWrite, env, links })
    }
}

pub(crate) struct Prepared {
    pub host: String,
    pub access: Access,
    pub env: Vec<(String, String)>,
    /// `($HOME-relative link, container path it points to)`.
    pub links: Vec<(String, String)>,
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

/// Shell code that links `$HOME/<rel>` to `target` unless a real file or folder is there.
pub(crate) fn link_command(rel: &str, target: &str) -> String {
    format!(
        "l=\"$HOME\"/{rel}; if [ -L \"$l\" ] || [ ! -e \"$l\" ]; then mkdir -p \"${{l%/*}}\" && ln -sfn {target} \"$l\"; \
         else echo \"hannibal: $l already exists in the container, so it doesn't use the shared {target}\" >&2; fi; ",
        rel = quote(rel),
        target = quote(target),
    )
}
