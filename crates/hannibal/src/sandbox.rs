use crate::agents::{REBUILD_FLAG, TEMPORARY_FLAG};
use crate::config::HostConfig;
use crate::devcontainer::Messages;
use crate::git;
use crate::paths::{self, Access, MountSet};
use crate::progress::{self, Bar};
use crate::shim;
use crate::{Error, Result};
use mxc_sdk::v1::{
    self, configs::WslcConfig, ContainerRequest, Containment, FilesystemPolicy, MxcProcess, NetworkAction,
    NetworkEgressPolicy, NetworkIngressPolicy, NetworkPolicy, WaitResult,
};
use std::path::{Path, PathBuf};
use std::time::Instant;

fn absolute(path: &Path) -> Result<String> {
    Ok(std::path::absolute(path)
        .map_err(|e| Error::io(format!("resolving {}", path.display()), e))?
        .to_string_lossy()
        .into_owned())
}

/// Captured result of [`Sandbox::run`].
#[derive(Debug, Clone)]
pub struct RunOutput {
    pub exit_code: i32,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    /// Warnings reported by MXC.
    pub warnings: Vec<String>,
}

/// A WSL container image, run through MXC with MXC's default policy.
///
/// By default every run gets a fresh container from `image`, deleted when the run ends;
/// [`agents`](crate::agents) keep long-lived ones. Containers get **full
/// network access** (MXC's bridged networking). By default no host files are shared; use
/// [`working_dir`](Self::working_dir) and [`share`](Self::share) to share folders. A
/// shared host path appears at its WSL location (`C:\src\app` → `/mnt/c/src/app`, see
/// [`container_path`](crate::container_path)), and the container sees only the shared
/// paths and the directories leading to them.
///
/// ```no_run
/// use hannibal::Sandbox;
///
/// let code = Sandbox::new("my-agent:1.0")
///     .image_tar(r"C:\my-app\my-agent.tar")
///     .working_dir(std::env::current_dir().unwrap())
///     .run_interactive(&["my-agent"])?;
/// # Ok::<_, hannibal::Error>(())
/// ```
#[derive(Debug, Clone)]
pub struct Sandbox {
    image: String,
    image_tar: Option<PathBuf>,
    working_dir: Option<PathBuf>,
    shares: Vec<(PathBuf, Access)>,
    translate_path_args: bool,
    git_interop: bool,
    env: Vec<(String, String)>,
    name: Option<String>,
    configs: Vec<HostConfig>,
    image_env: Vec<(String, String)>,
    setup: String,
    messages: Option<Messages>,
    start_message: Option<String>,
    new_store: bool,
}

/// Image bytes taken as MXC importing the image into a store that might have had it.
const IMPORT_NOTICED: u64 = 32 << 20;

/// The disk of the WSLC store MXC runs container `name` (or a fresh container) in.
fn store_disk(name: Option<&str>) -> PathBuf {
    let dir = match name {
        Some(name) => std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .unwrap_or_default()
            .join(r"Microsoft\MXC\wslc\named-containers\stores")
            .join(name),
        None => std::env::temp_dir().join("mxc-wslc-sessions"),
    };
    dir.join("storage.vhdx")
}

/// A container being started, from [`Sandbox::announce`].
pub(crate) struct Starting {
    messages: Messages,
    since: Instant,
    import: Option<Bar>,
    new_store: bool,
}

impl Starting {
    /// Reports that the container started.
    pub(crate) fn started(self) {
        let grown = self.import.map_or(0, Bar::finish);
        let time = crate::devcontainer::elapsed(self.since);
        if self.new_store || grown >= IMPORT_NOTICED {
            self.messages.info(&format!("imported the image and started the container in {time}"));
        } else {
            self.messages.info(&format!("container started in {time}"));
        }
    }
}

impl Sandbox {
    pub(crate) fn translates_path_args(&self) -> bool {
        self.translate_path_args
    }

    /// A sandbox running `image` (an OCI reference such as `my-agent:1.0`).
    pub fn new(image: impl Into<String>) -> Self {
        Self {
            image: image.into(),
            image_tar: None,
            working_dir: None,
            shares: Vec::new(),
            translate_path_args: true,
            git_interop: true,
            env: Vec::new(),
            name: None,
            configs: Vec::new(),
            image_env: Vec::new(),
            setup: String::new(),
            messages: None,
            start_message: None,
            new_store: false,
        }
    }

    /// Reports starting the container to `messages`: the shares, then `start`, then (with a
    /// progress bar) MXC importing the image, which it does when the container's store
    /// doesn't have it yet. `new_store`: it certainly doesn't (a new named container).
    pub(crate) fn progress(mut self, messages: Messages, start: impl Into<String>, new_store: bool) -> Self {
        self.messages = Some(messages);
        self.start_message = Some(start.into());
        self.new_store = new_store;
        self
    }

    /// Reports that `request` is about to start; [`Starting::started`] reports it started.
    pub(crate) fn announce(&self, request: &ContainerRequest) -> Option<Starting> {
        let messages = self.messages.clone()?;
        if let Some(fs) = &request.filesystem {
            let shim = paths::host_path(&shim::dir()).unwrap_or_default();
            let shares: Vec<String> = fs
                .readwrite_paths
                .iter()
                .map(|p| format!("{p} (read-write)"))
                .chain(fs.readonly_paths.iter().filter(|p| **p != shim).map(|p| format!("{p} (read-only)")))
                .collect();
            messages.info(&format!("sharing {}", shares.join(", ")));
        }
        if let Some(start) = &self.start_message {
            messages.info(start);
        }
        // MXC reports no import progress, so it's estimated from the store's disk growing,
        // which ends up about twice the tar's size.
        let import = self.image_tar.as_ref().map(|tar| {
            let disk = store_disk(self.name.as_deref());
            let base = progress::file_size(&disk);
            let show_from = if self.new_store { 0 } else { IMPORT_NOTICED };
            Bar::start(progress::file_size(tar), show_from, move || {
                progress::file_size(&disk).saturating_sub(base) / 2
            })
        });
        Some(Starting { messages, since: Instant::now(), import, new_store: self.new_store })
    }

    /// Shares the user's config `config` with the container, live and read-write: the
    /// container uses the same files as Windows, so a sign-in or setting made on either side
    /// is there for every run, in fresh containers and agents alike. See [`HostConfig`].
    ///
    /// Like any share it is fixed when an agent's container is created.
    pub fn config(mut self, config: HostConfig) -> Self {
        self.configs.push(config);
        self
    }

    /// Runs in the long-lived container `name` instead of a fresh one, created on the first
    /// run and kept (stopped) afterwards. Its image and shares are fixed at creation; a later
    /// run with different ones fails listing the differences. Used by [`agents`](crate::agents).
    pub(crate) fn name(mut self, name: impl Into<String>) -> Self {
        self.name = Some(name.into());
        self
    }

    /// The image's `ENV`, which MXC drops once any variable is set: set under everything else.
    pub(crate) fn image_env(mut self, env: Vec<(String, String)>) -> Self {
        self.image_env = env;
        self
    }

    /// Shell code run before the command (after `HOME`, `PATH`, tools and configs are set up).
    pub(crate) fn setup(mut self, script: String) -> Self {
        self.setup = script;
        self
    }

    /// Sets environment variable `key` in the container, over the image's `ENV` and
    /// hannibal's own variables. Host environment variables are never passed through.
    pub fn env(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.env.push((key.into(), value.into()));
        self
    }

    /// Shares host folder `dir` read-write and starts the command in it (at its container
    /// path, e.g. `/mnt/c/src/app`). Typically the user's current directory.
    pub fn working_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.working_dir = Some(dir.into());
        self
    }

    /// Shares host folder or file `path` with the container, mounted at its WSL location.
    ///
    /// Overlapping shares are combined: a share inside another one with the same access
    /// is dropped, and one with different access (e.g. a read-only folder inside a
    /// read-write one) overrides it for that subtree.
    pub fn share(mut self, path: impl Into<PathBuf>, access: Access) -> Self {
        self.shares.push((path.into(), access));
        self
    }

    /// Whether [`run_interactive`](Self::run_interactive) rewrites Windows paths in its
    /// arguments (default `true`). An argument that is an absolute drive path (`C:\x`,
    /// `c:/x`), or a `--flag=` with one as its value, is replaced by its container path,
    /// and shared read-write when it exists. Other arguments, including paths embedded
    /// in longer text, are passed as-is.
    pub fn translate_path_args(mut self, enabled: bool) -> Self {
        self.translate_path_args = enabled;
        self
    }

    /// Whether to configure the container's git for shared repositories (default `true`).
    ///
    /// When anything is shared, hannibal sets `GIT_CONFIG_*` environment variables that
    /// mark all repositories safe (shared files appear owned by root, which git would
    /// otherwise refuse as "dubious ownership") and copy the host git's `core.autocrlf`,
    /// so CRLF checkouts made by Git for Windows don't show up as modified.
    pub fn git_interop(mut self, enabled: bool) -> Self {
        self.git_interop = enabled;
        self
    }

    /// Import the image from a `docker save`/`wslc save` tar when it isn't cached yet.
    ///
    /// If `image` is already cached the tar is not re-imported, so give each build a
    /// unique tag.
    pub fn image_tar(mut self, tar: impl Into<PathBuf>) -> Self {
        self.image_tar = Some(tar.into());
        self
    }

    pub fn image(&self) -> &str {
        &self.image
    }

    /// Builds the MXC request that runs `command` (a POSIX `sh -c` command line), with the
    /// configured shares and working directory.
    pub fn request(&self, command: impl Into<String>) -> Result<ContainerRequest> {
        self.build_request(command, &[], false)
    }

    /// Like [`request`](Self::request), also sharing `extra_rw` (normalized host paths)
    /// read-write and, when `with_shim` is set or the sandbox is named, hannibal's PTY-shim
    /// directory read-only.
    pub(crate) fn build_request(
        &self,
        command: impl Into<String>,
        extra_rw: &[String],
        with_shim: bool,
    ) -> Result<ContainerRequest> {
        if self.image.trim().is_empty() {
            return Err(Error::Config("an image is required".into()));
        }
        let image_tar_path = self.image_tar.as_deref().map(absolute).transpose()?;
        let mut command = command.into();

        let mut mounts = MountSet::default();
        let mut working_directory = None;
        if let Some(dir) = &self.working_dir {
            let host = paths::host_path(dir)?;
            if !Path::new(&host).is_dir() {
                return Err(Error::Config(format!("working directory {host} is not an existing folder")));
            }
            mounts.add(host.clone(), Access::ReadWrite);
            working_directory = Some(host);
        }
        for (path, access) in &self.shares {
            let host = paths::host_path(path)?;
            if !Path::new(&host).exists() {
                return Err(Error::Config(format!("cannot share {host}: it does not exist")));
            }
            mounts.add(host, *access);
        }
        for host in extra_rw {
            mounts.add(host.clone(), Access::ReadWrite);
        }
        let mut config_env = Vec::new();
        let mut links = Vec::new();
        for config in &self.configs {
            let prepared = config.prepare()?;
            mounts.add(prepared.host, prepared.access);
            config_env.extend(prepared.env);
            links.extend(prepared.links);
        }
        if !self.configs.is_empty() || !self.setup.is_empty() {
            command = prelude(&links) + &self.setup + &command;
        }
        let mut git_env = Vec::new();
        if self.git_interop && !mounts.is_empty() {
            git_env = git::environment(self.working_dir.as_deref());
        }
        let mut environment = Vec::new();
        for (key, value) in self.image_env.iter().chain(&git_env).chain(&config_env).chain(&self.env) {
            environment.retain(|(k, _)| k != key);
            environment.push((key.clone(), value.clone()));
        }
        let mut request = ContainerRequest::new(command);
        request.working_directory = working_directory;
        if !environment.is_empty() {
            request.environment = Some(environment);
        }
        // A named container's mounts are fixed when it is created, so it always gets the
        // shim directory: run, spawn and run_interactive can then all reuse it.
        if with_shim || self.name.is_some() {
            if !with_shim {
                shim::install()?;
            }
            mounts.add(paths::host_path(&shim::dir())?, Access::ReadOnly);
        }
        if !mounts.is_empty() {
            let (readwrite_paths, readonly_paths) = mounts.into_lists();
            request.filesystem = Some(FilesystemPolicy {
                readwrite_paths,
                readonly_paths,
                denied_paths: Vec::new(),
                clear_policy_on_exit: None,
            });
        }
        // Full network: MXC isolates WSLC containers unless egress, ingress and host
        // loopback are all allowed, which gives the container bridged networking.
        request.network = Some(NetworkPolicy {
            egress: Some(NetworkEgressPolicy { default: Some(NetworkAction::Allow), ..Default::default() }),
            ingress: Some(NetworkIngressPolicy {
                default: Some(NetworkAction::Allow),
                host_loopback: Some(NetworkAction::Allow),
            }),
            runtime_config: None,
        });
        request.containment = Containment::Wslc(WslcConfig {
            image: self.image.clone(),
            image_tar_path,
            name: self.name.clone(),
            ..Default::default()
        });
        Ok(request)
    }

    /// Runs `command` to completion and captures its output.
    pub fn run(&self, command: impl Into<String>) -> Result<RunOutput> {
        let request = self.request(command)?;
        // The bar (if any) is cleared when the run ends.
        let _starting = self.announce(&request);
        let result = v1::run(request, Default::default()).map_err(|e| self.mxc_error(e))?;
        match result.outcome {
            WaitResult::Exited(exit_code) => {
                Ok(RunOutput { exit_code, stdout: result.stdout, stderr: result.stderr, warnings: result.warnings })
            }
            _ => Err(Error::TimedOut),
        }
    }

    /// Starts `command` with piped stdio and returns the live MXC process.
    ///
    /// Drain stdout/stderr promptly: MXC's output queues are bounded.
    pub fn spawn(&self, command: impl Into<String>) -> Result<MxcProcess> {
        let request = self.request(command)?;
        let starting = self.announce(&request);
        let process = v1::spawn(request, Default::default()).map_err(|e| self.mxc_error(e))?;
        if let Some(starting) = starting {
            starting.started();
        }
        Ok(process)
    }

    /// Explains MXC's "created with different settings" for an agent's container in agent
    /// terms instead of MXC's (whose fix would delete the agent).
    pub(crate) fn mxc_error(&self, e: v1::Error) -> Error {
        let message = e.to_string();
        let (Some(name), Some((_, details))) = (&self.name, message.split_once("was created with different settings:"))
        else {
            return e.into();
        };
        let differences: Vec<&str> = details
            .lines()
            .map(str::trim)
            .take_while(|l| !l.starts_with("Remove it"))
            .filter(|l| !l.is_empty())
            .collect();
        Error::Agent(format!(
            "agent dev container '{name}' was created with different shares ({}). Its shares are fixed when \
             it's created: add folders to the definition's mounts (which recreates it), run with {REBUILD_FLAG}, \
             or use {TEMPORARY_FLAG}",
            differences.join("; ")
        ))
    }
}

/// Shell code run before the command when configs or setup are used. MXC replaces the
/// image's environment once any variable is set, so `HOME` (from `/etc/passwd`) and `PATH`
/// get defaults; then config links are made in `$HOME`.
fn prelude(links: &[(String, String)]) -> String {
    let mut prelude = String::from(
        "[ -n \"$HOME\" ] || HOME=$(awk -F: -v u=\"$(id -u)\" '$3==u{print $6;exit}' /etc/passwd 2>/dev/null); \
         export HOME=\"${HOME:-/}\"; \
         PATH=\"${PATH:-/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin}\"; export PATH; ",
    );
    for (rel, target) in links {
        prelude += &crate::config::link_command(rel, target);
    }
    prelude
}
