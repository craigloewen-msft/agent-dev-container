//! A workspace's `devcontainer.json` (parsed by [`devcontainer_spec`]), checked against
//! what MXC can do: the workspace is shared at its WSL path, bind mounts become shares, named
//! volume mounts become MXC named volumes, and container settings MXC owns are warned about
//! and ignored.

use super::approval::{Dockerfile, Source};
use super::inputs::Input;
use crate::paths::{self, Access};
use crate::{Error, Result};
use devcontainer_spec::{DevContainerConfig, Variables};
use serde_json::Value;
use std::path::{Path, PathBuf};

/// A workspace's dev container definition.
#[derive(Debug, Clone)]
pub struct Config {
    path: PathBuf,
    workspace: PathBuf,
    pub(crate) spec: DevContainerConfig,
    pub(crate) shares: Vec<(PathBuf, Access)>,
    /// Named volumes (`type=volume` mounts), which last across runs.
    pub(crate) volumes: Vec<Volume>,
    /// Ports forwarded from Windows `localhost`, as `(windows port, container port)`, sorted.
    pub(crate) ports: Vec<(u16, u16)>,
    /// The approved Dockerfile, when the definition came from a [`Source`].
    dockerfile: Option<Dockerfile>,
    /// The approved files the image build reads.
    inputs: Vec<Input>,
    warnings: Vec<String>,
}

/// A named volume: a disk in the run's image store, created empty on first use (then filled
/// with what the image has at `target`) and kept across runs, e.g. for `node_modules`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Volume {
    pub name: String,
    /// The absolute container path, without a trailing `/`.
    pub target: String,
    pub read_only: bool,
}

/// Whether `name` is a valid volume name (as Docker's: `[A-Za-z0-9][A-Za-z0-9_.-]*`).
fn is_volume_name(name: &str) -> bool {
    name.chars().next().is_some_and(|c| c.is_ascii_alphanumeric())
        && name.chars().all(|c| c.is_ascii_alphanumeric() || "_.-".contains(c))
}

impl Config {
    /// The definition in host folder `workspace` (`.devcontainer\devcontainer.json`, then
    /// `.devcontainer.json`), if it has one.
    pub fn find(workspace: &Path) -> Option<PathBuf> {
        devcontainer_spec::find_config(workspace)
    }

    /// The workspace folder for a run started in host directory `cwd`: the nearest folder
    /// (`cwd` or above) with a definition, else the root of the git repository `cwd` is in,
    /// else `cwd`. It's an error if looking for them would reach the network.
    pub fn workspace_folder(cwd: &Path) -> Result<PathBuf> {
        let cwd = PathBuf::from(paths::host_path(cwd)?);
        for folder in cwd.ancestors() {
            for location in devcontainer_spec::CONFIG_LOCATIONS {
                paths::refuse_network(&folder.join(location), folder)?;
            }
            if Self::find(folder).is_some() {
                break;
            }
            paths::refuse_network(&folder.join(".git"), folder)?;
        }
        Ok(devcontainer_spec::find_workspace(&cwd))
    }

    /// Writes `contents` as the definition of `workspace` at `.devcontainer\devcontainer.json`,
    /// unless the folder already has one, and returns its path. In a WSL distro it's written
    /// as the distro user, so it's theirs to edit.
    pub fn create(workspace: &Path, contents: &str) -> Result<PathBuf> {
        let host = paths::host_path(workspace)?;
        if paths::wsl_path(&host).is_none() {
            return Ok(devcontainer_spec::create_config(workspace, contents)?);
        }
        if let Some(existing) = devcontainer_spec::find_config(workspace) {
            return Ok(existing);
        }
        let path = devcontainer_spec::default_config_path(workspace);
        crate::wsl::create_file(&paths::host_path(&path)?, contents)?;
        Ok(path)
    }

    /// The definition (and Dockerfile) of `source`, for host folder `workspace`. The image is
    /// built from the Dockerfile text and the files in `source`, not from what's on disk.
    pub(crate) fn from_source(source: &Source, workspace: &Path) -> Result<Config> {
        let mut config = Self::parse(&source.text, &source.config, workspace)?;
        config.dockerfile = source.dockerfile.clone();
        config.inputs = source.inputs.clone();
        Ok(config)
    }

    /// Parses definition `text` (at `path`, for host folder `workspace`), substituting its
    /// variables, without checking what agent-dev-container supports.
    pub(crate) fn parse_spec(text: &str, path: &Path, workspace: &Path) -> Result<DevContainerConfig> {
        let workspace = PathBuf::from(paths::host_path(workspace)?);
        let variables = Variables::new(&workspace, paths::container_path(&workspace)?, path);
        DevContainerConfig::parse(text, &variables).map_err(|e| Error::DevContainer(format!("{}: {e}", path.display())))
    }

    /// Parses `text`, the definition at `path`, for host folder `workspace`.
    pub fn parse(text: &str, path: &Path, workspace: &Path) -> Result<Config> {
        let invalid = |e: String| Error::DevContainer(format!("{}: {e}", path.display()));
        let spec = Self::parse_spec(text, path, workspace)?;
        let workspace = PathBuf::from(paths::host_path(workspace)?);
        let container_workspace = paths::container_path(&workspace)?;

        let mut warnings = Vec::new();
        let mut warn = |w: String| warnings.push(format!("{}: {w}", path.display()));
        for key in spec.other.keys().filter(|k| *k != "$schema") {
            if devcontainer_spec::is_spec_property(key) {
                warn(format!("{key} is not supported (MXC manages the container); ignored"));
            } else {
                warn(format!("unknown property {key}; ignored"));
            }
        }
        if let Some(build) = &spec.build {
            for key in build.other.keys() {
                warn(format!("build.{key} is not supported; ignored"));
            }
        }
        if spec.image.is_none() && spec.dockerfile().is_none() {
            return Err(invalid(if spec.other.contains_key("dockerComposeFile") {
                "Docker Compose definitions are not supported; use image or build.dockerfile".into()
            } else {
                "set image or build.dockerfile".into()
            }));
        }
        if spec.initialize_command.is_some() {
            warn("initializeCommand is not run (agent-dev-container never runs definition commands on Windows)".into());
        }
        if let Some(folder) =
            spec.workspace_folder.as_deref().filter(|f| f.trim_end_matches('/') != container_workspace)
        {
            warn(format!("workspaceFolder {folder} is ignored: the workspace is always at {container_workspace}"));
        }
        let mut shares = Vec::new();
        let mut volumes: Vec<Volume> = Vec::new();
        for mount in &spec.mounts {
            let target = mount.target.as_deref().unwrap_or_default();
            if mount.kind == "volume" {
                let Some(name) = mount.source.as_deref().filter(|s| !s.is_empty()) else {
                    warn(format!(
                        "volume mount at {target} has no source; name it (e.g. source=${{devcontainerId}}-cache) \
                         to keep it across runs, ignored"
                    ));
                    continue;
                };
                if !is_volume_name(name) {
                    return Err(invalid(format!(
                        "invalid volume name {name}: use letters, digits, _, . and - (starting with a letter or digit)"
                    )));
                }
                if !target.starts_with('/') || target.trim_end_matches('/').is_empty() {
                    return Err(invalid(format!(
                        "volume {name} must be mounted at an absolute path other than /, not {target:?}"
                    )));
                }
                let target = target.trim_end_matches('/');
                volumes.push(Volume {
                    // WSLC keeps a volume in a file named after it, and Windows file names
                    // ignore case, so volume names do too.
                    name: name.to_ascii_lowercase(),
                    target: target.to_string(),
                    read_only: mount.read_only,
                });
                continue;
            }
            let (true, Some(source)) = (mount.kind == "bind", &mount.source) else {
                warn(format!(
                    "mount at {target} is a {} mount; only bind and volume mounts are supported, ignored",
                    mount.kind
                ));
                continue;
            };
            let source = paths::definition_path(source, &workspace);
            paths::refuse_network(&source, &workspace)?;
            let source = PathBuf::from(paths::host_path(&source)?);
            if !source.exists() {
                return Err(invalid(format!("mount source {} does not exist", source.display())));
            }
            let at = paths::container_path(&source)?;
            if target.trim_end_matches('/') != at {
                warn(format!(
                    "mount {} is at {at}, not {target} (MXC shares host folders at their WSL path, and \
                     folders in a WSL distro at their path in it)",
                    source.display()
                ));
            }
            shares.push((source, if mount.read_only { Access::ReadOnly } else { Access::ReadWrite }));
        }
        let ports = ports(&spec, &mut warn).map_err(invalid)?;
        Ok(Config {
            path: path.to_path_buf(),
            workspace,
            spec,
            shares,
            volumes,
            ports,
            dockerfile: None,
            inputs: Vec::new(),
            warnings,
        })
    }

    /// The Dockerfile the base image is built from, if any: its path and the text to build
    /// (the approved one, which may differ from the file on disk).
    pub(crate) fn dockerfile(&self) -> Result<Option<Dockerfile>> {
        let Some((file, _)) = self.spec.dockerfile() else {
            return Ok(None);
        };
        let path = self.dir().join(file);
        if let Some(approved) = self.dockerfile.as_ref().filter(|d| d.path == path) {
            return Ok(Some(approved.clone()));
        }
        let text = std::fs::read_to_string(&path)
            .map_err(|e| Error::io(format!("reading Dockerfile {}", path.display()), e))?;
        Ok(Some(Dockerfile { path, text }))
    }

    /// The approved files of local feature `feature`, or with `None`, those the Dockerfile uses
    /// from its build context (`None` if it uses none).
    pub(crate) fn input(&self, feature: Option<&str>) -> Option<&Input> {
        self.inputs.iter().find(|i| i.feature.as_deref() == feature)
    }

    /// The host files and folders the image build reads, described: the Dockerfile, its
    /// build context and local features.
    pub(crate) fn build_inputs(&self) -> Vec<(String, PathBuf)> {
        let mut inputs = Vec::new();
        if let Some((file, build)) = self.spec.dockerfile() {
            inputs.push(("Dockerfile".to_string(), self.dir().join(file)));
            inputs.push(("build context".to_string(), self.dir().join(build.context.as_deref().unwrap_or("."))));
        }
        for request in self.spec.feature_requests().unwrap_or_default() {
            if let devcontainer_spec::FeatureSource::Local(dir) = &request.source {
                inputs.push((format!("local feature {}", request.reference), self.dir().join(dir)));
            }
        }
        inputs
    }

    /// The definition file.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The folder the definition is relative to (its own folder).
    pub(crate) fn dir(&self) -> &Path {
        self.path.parent().unwrap_or(&self.workspace)
    }

    /// The host folder the dev container works in.
    pub fn workspace(&self) -> &Path {
        &self.workspace
    }

    /// What in the definition agent-dev-container ignores or changes.
    pub fn warnings(&self) -> &[String] {
        &self.warnings
    }
}

/// `spec`'s `forwardPorts` and `appPort`, as `(windows port, container port)`, sorted. Both
/// forward from Windows `localhost` to the container's `localhost`. Forms MXC can't forward
/// (another host's port, UDP) are passed to `warn` and ignored.
fn ports(spec: &DevContainerConfig, warn: &mut impl FnMut(String)) -> std::result::Result<Vec<(u16, u16)>, String> {
    let port = |text: &str| text.trim().parse::<u16>().ok().filter(|p| *p != 0);
    let is_local = |host: &str| matches!(host, "localhost" | "127.0.0.1");
    let mut ports = Vec::new();
    for entry in &spec.forward_ports {
        let text = match entry {
            Value::Number(n) => n.to_string(),
            Value::String(s) => s.clone(),
            other => return Err(format!("forwardPorts: invalid entry {other}")),
        };
        let number = match text.rsplit_once(':') {
            None => text.as_str(),
            Some((host, number)) if is_local(host) => number,
            Some(_) => {
                warn(format!(
                    "forwardPorts entry {text} is another host's port (a Docker Compose service); only the \
                     container's own ports are forwarded, ignored"
                ));
                continue;
            }
        };
        let number = port(number).ok_or_else(|| format!("forwardPorts: invalid port {text}"))?;
        ports.push((number, number));
    }
    let app_ports = match &spec.app_port {
        None => Vec::new(),
        Some(Value::Array(entries)) => entries.clone(),
        Some(entry) => vec![entry.clone()],
    };
    for entry in app_ports {
        let text = match &entry {
            Value::Number(n) => n.to_string(),
            Value::String(s) => s.clone(),
            other => return Err(format!("appPort: invalid entry {other}")),
        };
        // Docker's `-p` form: `[address:]windows:container[/protocol]`.
        let (spec, protocol) = text.split_once('/').unwrap_or((&text, "tcp"));
        if !protocol.eq_ignore_ascii_case("tcp") {
            warn(format!("appPort {text}: only TCP ports are forwarded, ignored"));
            continue;
        }
        let parts: Vec<&str> = spec.split(':').collect();
        let (windows, container) = match parts[..] {
            [number] => (number, number),
            [windows, container] => (windows, container),
            [address, windows, container] if is_local(address) => (windows, container),
            _ => {
                warn(format!("appPort {text}: ports are forwarded on Windows localhost only, ignored"));
                continue;
            }
        };
        match (port(windows), port(container)) {
            (Some(windows), Some(container)) => ports.push((windows, container)),
            _ => return Err(format!("appPort: invalid port {text}")),
        }
    }
    ports.sort_unstable();
    ports.dedup();
    if let Some(w) = ports.windows(2).find(|w| w[0].0 == w[1].0) {
        return Err(format!(
            "Windows port {} is forwarded to container ports {} and {}; forward it to one",
            w[0].0, w[0].1, w[1].1
        ));
    }
    Ok(ports)
}
