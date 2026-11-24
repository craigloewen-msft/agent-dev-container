//! A workspace's `devcontainer.json` (parsed by [`devcontainer_spec`]), checked against
//! what MXC can do: the workspace is shared at its WSL path, bind mounts become shares, and
//! container settings MXC owns are warned about and ignored.

use super::approval::{Dockerfile, Source};
use crate::paths::{self, Access};
use crate::{Error, Result};
use devcontainer_spec::{DevContainerConfig, Variables};
use std::path::{Path, PathBuf};

/// A workspace's dev container definition.
#[derive(Debug, Clone)]
pub struct Config {
    path: PathBuf,
    workspace: PathBuf,
    pub(crate) spec: DevContainerConfig,
    pub(crate) shares: Vec<(PathBuf, Access)>,
    /// The approved Dockerfile, when the definition came from a [`Source`].
    dockerfile: Option<Dockerfile>,
    warnings: Vec<String>,
}

impl Config {
    /// The definition in host folder `workspace` (`.devcontainer\devcontainer.json`, then
    /// `.devcontainer.json`), if it has one.
    pub fn find(workspace: &Path) -> Option<PathBuf> {
        devcontainer_spec::find_config(workspace)
    }

    /// The workspace folder for a run started in host directory `cwd`: the nearest folder
    /// (`cwd` or above) with a definition, else the root of the git repository `cwd` is in,
    /// else `cwd`.
    pub fn workspace_folder(cwd: &Path) -> Result<PathBuf> {
        Ok(devcontainer_spec::find_workspace(Path::new(&paths::host_path(cwd)?)))
    }

    /// Writes `contents` as the definition of `workspace` at `.devcontainer\devcontainer.json`,
    /// unless the folder already has one, and returns its path.
    pub fn create(workspace: &Path, contents: &str) -> Result<PathBuf> {
        Ok(devcontainer_spec::create_config(workspace, contents)?)
    }

    /// The definition (and Dockerfile) of `source`, for host folder `workspace`. The image is
    /// built from the Dockerfile text in `source`, not from the file on disk.
    pub(crate) fn from_source(source: &Source, workspace: &Path) -> Result<Config> {
        let mut config = Self::parse(&source.text, &source.config, workspace)?;
        config.dockerfile = source.dockerfile.clone();
        Ok(config)
    }

    /// Parses definition `text` (at `path`, for host folder `workspace`), substituting its
    /// variables, without checking what agency-dev-container supports.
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
            warn("initializeCommand is not run (agency-dev-container never runs definition commands on Windows)".into());
        }
        if let Some(folder) = spec.workspace_folder.as_deref().filter(|f| f.trim_end_matches('/') != container_workspace) {
            warn(format!("workspaceFolder {folder} is ignored: the workspace is always at {container_workspace}"));
        }
        let mut shares = Vec::new();
        for mount in &spec.mounts {
            let target = mount.target.as_deref().unwrap_or_default();
            let (true, Some(source)) = (mount.kind == "bind", &mount.source) else {
                warn(format!("mount at {target} is not a bind mount; only bind mounts are supported, ignored"));
                continue;
            };
            let source = PathBuf::from(paths::host_path(Path::new(source))?);
            if !source.exists() {
                return Err(invalid(format!("mount source {} does not exist", source.display())));
            }
            let at = paths::container_path(&source)?;
            if target.trim_end_matches('/') != at {
                warn(format!(
                    "mount {} is at {at}, not {target} (MXC shares host folders at their WSL path)",
                    source.display()
                ));
            }
            shares.push((source, if mount.read_only { Access::ReadOnly } else { Access::ReadWrite }));
        }
        Ok(Config { path: path.to_path_buf(), workspace, spec, shares, dockerfile: None, warnings })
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

    /// What in the definition agency-dev-container ignores or changes.
    pub fn warnings(&self) -> &[String] {
        &self.warnings
    }
}
