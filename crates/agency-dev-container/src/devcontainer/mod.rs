//! Dev containers on MXC: [`devcontainer_spec`] reads the definition (`devcontainer.json`)
//! and its features; this module builds them into an image with `wslc build` and runs it.
//!
//! A [`Config`] (the definition, checked against what MXC can do) is built into a
//! [`DevContainer`]: the image (the definition's image or Dockerfile, plus its features),
//! and everything needed to run it — environment, shares, lifecycle commands.
//! [`agents`](crate::agents) keeps one long-lived container per workspace from it and
//! recreates the container when the definition changes. A definition is only built once
//! the user approved it ([`approval`]).

pub(crate) mod approval;
mod build;
pub(crate) mod config;

pub(crate) use approval::{Approvals, Checked, Source};
pub use config::Config;

use crate::paths::{self, Access};
use crate::shim::quote;
use crate::{Result, Sandbox};
use devcontainer_spec::LifecycleStage;
use owo_colors::OwoColorize;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Set in every dev container to the container path of its definition, so the agent can
/// find (and propose changes to) its own environment.
pub const CONFIG_ENV: &str = "AGENCY_DEV_CONTAINER_CONFIG";

/// Where a container records that its create commands ran.
const CREATED_MARKER: &str = "$HOME/.local/state/agency-dev-container/devcontainer-created";

/// `%LOCALAPPDATA%\agency-dev-container`.
pub(crate) fn data_dir() -> PathBuf {
    std::env::var_os("LOCALAPPDATA").map(PathBuf::from).unwrap_or_else(std::env::temp_dir).join("agency-dev-container")
}

/// Where progress messages go.
#[derive(Clone)]
pub(crate) struct Messages(Arc<dyn Fn(&str) + Send + Sync>);

impl Messages {
    pub fn new(f: impl Fn(&str) + Send + Sync + 'static) -> Self {
        Self(Arc::new(f))
    }

    pub fn info(&self, message: &str) {
        (self.0)(message)
    }

    /// Something that finished well, in green.
    pub fn success(&self, message: &str) {
        (self.0)(&message.green().to_string())
    }

    pub fn warn(&self, message: &str) {
        (self.0)(&format!("{} {message}", "warning:".yellow().bold()))
    }
}

/// How long since `start`, e.g. `4.2s` or `1m 05s`.
pub(crate) fn elapsed(start: std::time::Instant) -> String {
    let secs = start.elapsed().as_secs_f64();
    if secs < 60.0 {
        format!("{secs:.1}s")
    } else {
        let secs = secs as u64;
        format!("{}m {:02}s", secs / 60, secs % 60)
    }
}

impl std::fmt::Debug for Messages {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Messages")
    }
}

pub(crate) struct BuildOptions<'a> {
    /// Images are tagged `<image_name>:<content id>`.
    pub image_name: &'a str,
    /// Pull the base image and fetch the features again.
    pub rebuild: bool,
    pub messages: &'a Messages,
}

/// A lifecycle command and the stage (e.g. `postCreateCommand`) it's from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Command {
    stage: String,
    command: String,
}

/// A built dev container definition: what a container needs to run it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DevContainer {
    image: String,
    image_tar: PathBuf,
    user: String,
    /// The image's `ENV`, which MXC drops once any variable is set, so it's set explicitly.
    image_env: Vec<(String, String)>,
    /// `containerEnv` and `remoteEnv`.
    env: Vec<(String, String)>,
    workspace: PathBuf,
    config: PathBuf,
    shares: Vec<(PathBuf, Access)>,
    /// `(windows port, container port)` forwards; agents recorded before ports had none.
    #[serde(default)]
    ports: Vec<(u16, u16)>,
    create_commands: Vec<Command>,
    start_commands: Vec<Command>,
}

/// Builds `config`'s image (or reuses it) and resolves everything else needed to run it.
pub(crate) fn build(config: &Config, options: &BuildOptions) -> Result<DevContainer> {
    let features = build::features(config, options.rebuild, options.messages)?;
    let image = build::image(config, &features, options.image_name, options.rebuild, options.messages)?;
    let environment = image.merged.environment(&image.env);

    let (mut create_commands, mut start_commands) = (Vec::new(), Vec::new());
    for stage in LifecycleStage::ALL {
        let commands = if stage.on_create() { &mut create_commands } else { &mut start_commands };
        for command in image.merged.commands(stage).iter().flat_map(|c| c.to_shell()) {
            commands.push(Command { stage: stage.property().to_string(), command });
        }
    }

    Ok(DevContainer {
        image: image.tag,
        image_tar: image.tar,
        user: image.user,
        image_env: environment.image,
        env: environment.env,
        workspace: config.workspace().to_path_buf(),
        config: config.path().to_path_buf(),
        shares: config.shares.clone(),
        ports: config.ports.clone(),
        create_commands,
        start_commands,
    })
}

impl DevContainer {
    /// The image it runs (`agency-dev-container:<id>`).
    pub fn image(&self) -> &str {
        &self.image
    }

    /// Its definition file.
    pub fn config(&self) -> &Path {
        &self.config
    }

    /// The folders in WSL distros its containers share (as normalized host paths), which are
    /// served from the distros ([`crate::wsl`]).
    pub(crate) fn wsl_shares(&self) -> Vec<(String, Access)> {
        let mut mounts = paths::MountSet::default();
        let mut add = |path: &Path, access| {
            if let Ok(host) = paths::host_path(path) {
                mounts.add(host, access);
            }
        };
        add(&self.workspace, Access::ReadWrite);
        for (path, access) in &self.shares {
            add(path, *access);
        }
        if let Some(dir) = self.config.parent().filter(|_| !self.config.starts_with(&self.workspace)) {
            add(dir, Access::ReadOnly);
        }
        let (rw, ro) = mounts.into_lists();
        rw.into_iter()
            .map(|p| (p, Access::ReadWrite))
            .chain(ro.into_iter().map(|p| (p, Access::ReadOnly)))
            .filter(|(p, _)| paths::wsl_path(p).is_some())
            .collect()
    }

    /// A sandbox running it, in container `name` (or a fresh one), starting in `cwd` when
    /// that's inside the workspace and in the workspace otherwise.
    pub(crate) fn sandbox(&self, cwd: &Path, name: Option<&str>) -> Result<Sandbox> {
        let cwd = PathBuf::from(paths::host_path(cwd)?);
        let start = if cwd.starts_with(&self.workspace) { cwd } else { self.workspace.clone() };
        let mut sandbox = Sandbox::new(&self.image)
            .image_tar(&self.image_tar)
            .image_env(self.image_env.clone())
            .share(&self.workspace, Access::ReadWrite)
            .working_dir(start);
        for (path, access) in &self.shares {
            sandbox = sandbox.share(path, *access);
        }
        for (windows, container) in &self.ports {
            sandbox = sandbox.forward_port(*windows, *container);
        }
        if !self.config.starts_with(&self.workspace) {
            if let Some(dir) = self.config.parent() {
                sandbox = sandbox.share(dir, Access::ReadOnly);
            }
        }
        for (key, value) in &self.env {
            sandbox = sandbox.env(key, value);
        }
        sandbox = sandbox.env(CONFIG_ENV, paths::container_path(&self.config)?).setup(self.setup_script()?);
        if let Some(name) = name {
            sandbox = sandbox.name(name);
        }
        Ok(sandbox)
    }

    /// Shell code running the lifecycle commands: the create commands once per container
    /// (stopping the run if one fails), then the start commands on every run (warning if one
    /// fails). Their output goes to stderr and they get no input.
    fn setup_script(&self) -> Result<String> {
        let workspace = quote(&paths::container_path(&self.workspace)?);
        let run = |c: &Command, on_failure: &str| {
            format!(
                "echo {} >&2; (cd {workspace} && {}) </dev/null >&2 || {on_failure}; ",
                quote(&format!("Running {}: {}", c.stage, c.command)),
                c.command
            )
        };
        let mut script = String::new();
        if !self.create_commands.is_empty() {
            script += &format!("if [ ! -e \"{CREATED_MARKER}\" ]; then ");
            for command in &self.create_commands {
                let message = format!(
                    "error: {} failed; fix it in {} and run again",
                    command.stage,
                    self.config.display()
                );
                script += &run(command, &format!("{{ echo {} >&2; exit 1; }}", quote(&message)));
            }
            script += &format!("mkdir -p \"$(dirname \"{CREATED_MARKER}\")\" && touch \"{CREATED_MARKER}\"; fi; ");
        }
        for command in &self.start_commands {
            let message = format!("warning: {} failed", command.stage);
            script += &run(command, &format!("echo {} >&2", quote(&message)));
        }
        Ok(script)
    }
}

/// What differs between `old` and `new` that needs the container recreated, mounts first.
/// The environment and the start commands apply on the next run without that.
pub(crate) fn changes(old: &DevContainer, new: &DevContainer) -> Vec<String> {
    let access = |a: &Access| if *a == Access::ReadOnly { "read-only" } else { "read-write" };
    let mut out = Vec::new();
    for share in &new.shares {
        if !old.shares.contains(share) {
            out.push(format!("+ mount {} ({})", share.0.display(), access(&share.1)));
        }
    }
    for share in &old.shares {
        if !new.shares.contains(share) {
            out.push(format!("- mount {} ({})", share.0.display(), access(&share.1)));
        }
    }
    if old.workspace != new.workspace {
        out.push(format!("workspace {} -> {}", old.workspace.display(), new.workspace.display()));
    }
    for port in new.ports.iter().filter(|p| !old.ports.contains(p)) {
        out.push(format!("+ forward {}", port_text(*port)));
    }
    for port in old.ports.iter().filter(|p| !new.ports.contains(p)) {
        out.push(format!("- forward {}", port_text(*port)));
    }
    if old.image != new.image {
        out.push(format!("image {} -> {} (image, Dockerfile, features or user changed)", old.image, new.image));
    }
    if old.create_commands != new.create_commands {
        out.push("create commands changed (onCreateCommand, updateContentCommand, postCreateCommand)".into());
    }
    out
}

/// A forwarded port, e.g. `localhost:3000` or `localhost:8080 -> container port 80`.
pub(crate) fn port_text((windows, container): (u16, u16)) -> String {
    if windows == container {
        format!("localhost:{windows}")
    } else {
        format!("localhost:{windows} -> container port {container}")
    }
}
