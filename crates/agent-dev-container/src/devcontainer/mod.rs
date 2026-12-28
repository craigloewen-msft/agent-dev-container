//! Dev containers on MXC: [`devcontainer_spec`] reads the definition (`devcontainer.json`)
//! and its features; this module builds them into an image with `wslc build` and runs it.
//!
//! A [`Config`] (the definition, checked against what MXC can do) is built into a
//! [`DevContainer`]: the image (the definition's image or Dockerfile, plus its features),
//! and everything needed to run it — environment, shares, volumes, lifecycle commands.
//! [`agents`](crate::agents) runs a fresh container from it for every run. A definition is
//! only built once the user approved it ([`approval`]).

pub(crate) mod approval;
mod build;
pub(crate) mod config;
mod context;
mod inputs;

pub(crate) use approval::{Approvals, Checked, Source};
pub(crate) use build::{dockerfile_id, remove_interrupted_builds};
pub use config::Config;

use crate::paths::{self, Access};
use crate::{Result, Sandbox};
use devcontainer_spec::{shell_quote, LifecycleStage};
use owo_colors::OwoColorize;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Set in every dev container to the container path of its definition, so the agent can
/// find (and propose changes to) its own environment.
pub const CONFIG_ENV: &str = "AGENT_DEV_CONTAINER_CONFIG";

/// `%LOCALAPPDATA%\agent-dev-container`.
pub(crate) fn data_dir() -> PathBuf {
    std::env::var_os("LOCALAPPDATA").map(PathBuf::from).unwrap_or_else(std::env::temp_dir).join("agent-dev-container")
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
    /// The definition's last rebuild: this one with `rebuild`, else the recorded one, if any.
    pub rebuilt: Option<&'a crate::images::Rebuilt>,
    /// The MXC store the image is for, built straight into it when it exists.
    pub store: Option<&'a crate::images::Store>,
    pub messages: &'a Messages,
}

/// A lifecycle command and the stage (e.g. `postCreateCommand`) it's from.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Command {
    stage: String,
    command: String,
}

/// A built dev container definition: what a container needs to run it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DevContainer {
    image: String,
    /// The image it's built on.
    base: String,
    /// Its tar for MXC to import, when the store doesn't have it.
    image_tar: Option<PathBuf>,
    user: String,
    /// The image's `ENV`, which MXC drops once any variable is set, so it's set explicitly.
    image_env: Vec<(String, String)>,
    /// `containerEnv` and `remoteEnv`.
    env: Vec<(String, String)>,
    workspace: PathBuf,
    config: PathBuf,
    shares: Vec<(PathBuf, Access)>,
    volumes: Vec<config::Volume>,
    /// The `(uid, gid)` new volumes are owned by: the image's user's.
    volume_owner: Option<(u32, u32)>,
    /// `(windows port, container port)` forwards.
    ports: Vec<(u16, u16)>,
    create_commands: Vec<Command>,
    start_commands: Vec<Command>,
}

/// Builds `config`'s image (or reuses it) and resolves everything else needed to run it.
pub(crate) fn build(config: &Config, options: &BuildOptions) -> Result<DevContainer> {
    let copies = build::BuildFolder::new();
    let features = build::features(config, options.rebuild, copies.path(), options.messages)?;
    let mut image = build::image(config, &features, options)?;
    let volume_owner = if config.volumes.is_empty() { None } else { build::owner(&mut image, options.messages) };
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
        base: image.base,
        image_tar: image.tar,
        user: image.user,
        image_env: environment.image,
        env: environment.env,
        workspace: config.workspace().to_path_buf(),
        config: config.path().to_path_buf(),
        shares: config.shares.clone(),
        volumes: config.volumes.clone(),
        volume_owner,
        ports: config.ports.clone(),
        create_commands,
        start_commands,
    })
}

impl DevContainer {
    /// The image it runs (`agent-dev-container:<id>`).
    pub fn image(&self) -> &str {
        &self.image
    }

    /// The image it's built on: the definition's `image`, or the one built from its Dockerfile.
    pub fn base_image(&self) -> &str {
        &self.base
    }

    /// Its definition file.
    pub fn config(&self) -> &Path {
        &self.config
    }

    /// A sandbox running it in a fresh container, starting in `cwd` when that's inside the
    /// workspace and in the workspace otherwise.
    pub(crate) fn sandbox(&self, cwd: &Path) -> Result<Sandbox> {
        let cwd = PathBuf::from(paths::host_path(cwd)?);
        let start = if cwd.starts_with(&self.workspace) { cwd } else { self.workspace.clone() };
        let mut sandbox = Sandbox::new(&self.image)
            .image_env(self.image_env.clone())
            .share(&self.workspace, Access::ReadWrite)
            .working_dir(start);
        if let Some(tar) = &self.image_tar {
            sandbox = sandbox.image_tar(tar);
        }
        for (path, access) in &self.shares {
            sandbox = sandbox.share(path, *access);
        }
        for volume in &self.volumes {
            sandbox = sandbox.volume(&volume.name, &volume.target, volume.read_only, self.volume_owner);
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
        Ok(sandbox.env(CONFIG_ENV, paths::container_path(&self.config)?).setup(&self.setup_script()?))
    }

    /// Shell code running the lifecycle commands: the create commands (stopping the run if
    /// one fails), then the start commands (warning if one fails). Every run is in a fresh
    /// container, so both run every time. Their output goes to stderr and they get no input.
    fn setup_script(&self) -> Result<String> {
        let workspace = shell_quote(&paths::container_path(&self.workspace)?);
        let run = |c: &Command, on_failure: &str| {
            format!(
                "printf '%s\\n' {} >&2; (cd {workspace} && {}) </dev/null >&2 || {on_failure}; ",
                shell_quote(&format!("Running {}: {}", c.stage, c.command)),
                c.command
            )
        };
        let mut script = String::new();
        for command in &self.create_commands {
            let message = format!("error: {} failed; fix it in {} and run again", command.stage, self.config.display());
            script += &run(command, &format!("{{ printf '%s\\n' {} >&2; exit 1; }}", shell_quote(&message)));
        }
        for command in &self.start_commands {
            let message = format!("warning: {} failed", command.stage);
            script += &run(command, &format!("printf '%s\\n' {} >&2", shell_quote(&message)));
        }
        Ok(script)
    }
}

/// A forwarded port, e.g. `localhost:3000` or `localhost:8080 -> container port 80`.
pub(crate) fn port_text((windows, container): (u16, u16)) -> String {
    if windows == container {
        format!("localhost:{windows}")
    } else {
        format!("localhost:{windows} -> container port {container}")
    }
}
