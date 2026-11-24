use crate::config::HostConfig;
use crate::devcontainer::Messages;
use crate::git;
use crate::nfs;
use crate::paths::{self, Access, MountSet};
use crate::progress::{self, Bar};
use crate::shim;
use crate::wsl;
use crate::{Error, Result};
use mxc_sdk::v1::{
    self, configs::WslcConfig, ContainerRequest, Containment, FilesystemPolicy, NetworkAction,
    NetworkEgressPolicy, NetworkIngressPolicy, NetworkPolicy,
};
use std::path::{Path, PathBuf};
use std::time::Instant;

fn absolute(path: &Path) -> Result<String> {
    Ok(std::path::absolute(path)
        .map_err(|e| Error::io(format!("resolving {}", path.display()), e))?
        .to_string_lossy()
        .into_owned())
}

/// A WSL container image, run through MXC with MXC's default policy.
///
/// By default every run gets a fresh container from `image`, deleted when the run ends;
/// [`agents`](crate::agents) keep long-lived ones. Containers get **full
/// network access** (MXC's bridged networking). By default no host files are shared; use
/// [`working_dir`](Self::working_dir) and [`share`](Self::share) to share folders. A
/// shared host path appears at its WSL location (`C:\src\app` → `/mnt/c/src/app`, see
/// [`container_path`](crate::paths::container_path)), and the container sees only the shared
/// paths and the directories leading to them. Folders in a WSL distro appear at their path in
/// the distro, served from it over NFS ([`wsl`]). When anything is shared, git in the
/// container is configured for it: `GIT_CONFIG_*` variables mark all repositories safe
/// (shared files appear owned by root, which git would otherwise refuse as "dubious
/// ownership") and copy the host git's `core.autocrlf` (the distro's for a working directory
/// in a distro), so CRLF checkouts made by Git for Windows don't show up as modified.
#[derive(Debug, Clone)]
pub struct Sandbox {
    image: String,
    image_tar: Option<PathBuf>,
    working_dir: Option<PathBuf>,
    shares: Vec<(PathBuf, Access)>,
    ports: Vec<(u16, u16)>,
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

/// What a run needs besides its MXC request, from [`Sandbox::build_request`]: its NFS mounts,
/// made once MXC has started it ([`Run::mount`]), and what keeps the distros serving them
/// running until it's dropped.
pub(crate) struct Run {
    nfs: Option<nfs::Mounts>,
    _served: wsl::Served,
}

impl Run {
    /// Makes the run's NFS mounts in its started container.
    pub(crate) fn mount(&self) -> Result<()> {
        self.nfs.as_ref().map_or(Ok(()), nfs::Mounts::mount)
    }
}

impl Starting {
    /// Reports that the container started.
    pub(crate) fn started(self) {
        let grown = self.import.map_or(0, Bar::finish);
        let time = crate::devcontainer::elapsed(self.since);
        if self.new_store || grown >= IMPORT_NOTICED {
            self.messages.success(&format!("Imported the image and started the container in {time}"));
        } else {
            self.messages.success(&format!("Container started in {time}"));
        }
    }
}

impl Sandbox {
    /// A sandbox running `image` (an OCI reference such as `my-agent:1.0`).
    pub fn new(image: impl Into<String>) -> Self {
        Self {
            image: image.into(),
            image_tar: None,
            working_dir: None,
            shares: Vec::new(),
            ports: Vec::new(),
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

    /// Reports that `request` (with `run`'s NFS mounts) is about to start; [`Starting::started`]
    /// reports it started.
    pub(crate) fn announce(&self, request: &ContainerRequest, run: &Run) -> Option<Starting> {
        let messages = self.messages.clone()?;
        if let Some(fs) = &request.filesystem {
            let shim = paths::host_path(&shim::dir()).unwrap_or_default();
            let nfs = run.nfs.as_ref().map_or(&[][..], nfs::Mounts::mounts);
            let shares: Vec<String> = fs
                .readwrite_paths
                .iter()
                .map(|p| format!("{p} (read-write)"))
                .chain(fs.readonly_paths.iter().filter(|p| **p != shim).map(|p| format!("{p} (read-only)")))
                .chain(nfs.iter().map(|m| {
                    format!("{} (WSL, {})", m.container_path, if m.read_only { "read-only" } else { "read-write" })
                }))
                .collect();
            if !shares.is_empty() {
                messages.info(&format!("Sharing {}", shares.join(", ")));
            }
        }
        if let Containment::Wslc(WslcConfig { port_mappings, .. }) = &request.containment {
            if !port_mappings.is_empty() {
                let ports: Vec<String> =
                    port_mappings.iter().map(|p| crate::devcontainer::port_text(*p)).collect();
                messages.info(&format!(
                    "Forwarding {} (servers in the container must listen on 0.0.0.0, e.g. vite --host)",
                    ports.join(", ")
                ));
            }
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
    /// agency-dev-container's own variables. Host environment variables are never passed through.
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

    /// Forwards Windows `127.0.0.1:windows` to the container's port `container` (MXC's port
    /// mappings). Like Docker's `-p`, this reaches servers listening on all the container's
    /// interfaces (`0.0.0.0`), not ones listening on its `localhost` only. Fixed when an
    /// agent's container is created.
    pub fn forward_port(mut self, windows: u16, container: u16) -> Self {
        self.ports.push((windows, container));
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

    /// Builds the MXC request that runs `command` (a POSIX `sh -c` command line, started by
    /// the PTY shim), with the configured shares and working directory, also sharing
    /// `extra_rw` (normalized host paths) read-write and agency-dev-container's PTY-shim directory
    /// read-only. Shares in WSL distros are served from them ([`wsl::serve`]) and mounted over
    /// NFS ([`nfs`]): the returned [`Run`] mounts them once MXC has started the run.
    pub(crate) fn build_request(
        &self,
        command: impl Into<String>,
        extra_rw: &[String],
    ) -> Result<(ContainerRequest, Run)> {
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
        let shared = !mounts.is_empty();
        mounts.add(paths::host_path(&shim::dir())?, Access::ReadOnly);
        let (readwrite_paths, readonly_paths) = mounts.into_lists();
        let in_wsl = |p: &String| paths::wsl_path(p).is_some();
        let wsl_shares: Vec<(String, Access)> = readwrite_paths
            .iter()
            .filter(|p| in_wsl(p))
            .map(|p| (p.clone(), Access::ReadWrite))
            .chain(readonly_paths.iter().filter(|p| in_wsl(p)).map(|p| (p.clone(), Access::ReadOnly)))
            .collect();
        let (readwrite_paths, readonly_paths): (Vec<_>, Vec<_>) = (
            readwrite_paths.into_iter().filter(|p| !in_wsl(p)).collect(),
            readonly_paths.into_iter().filter(|p| !in_wsl(p)).collect(),
        );
        // MXC takes a Windows working directory, so a distro one is changed to by the command.
        let wsl_working_directory = working_directory.as_deref().and_then(paths::wsl_path).map(|(_, linux)| linux);
        let served = if wsl_shares.is_empty() && wsl_working_directory.is_none() {
            wsl::Served::default()
        } else {
            wsl::serve(&wsl_shares, working_directory.as_deref().filter(|_| wsl_working_directory.is_some()))?
        };
        if let Some(linux) = &wsl_working_directory {
            command = format!("cd {} || exit 1; ", shim::quote(linux)) + &command;
            working_directory = None;
        }
        // MXC names the run's session after its container, which the mounts are made through,
        // so a temporary run gets a name too.
        let mut container_name = None;
        let mounting = (!served.mounts.is_empty()).then(|| {
            let session = self.name.clone().unwrap_or_else(|| container_name.insert(nfs::run_name()).clone());
            nfs::Mounts::new(session, served.mounts.clone())
        });
        if let Some(mounting) = &mounting {
            command = mounting.wait() + &command;
        }
        let mut git_env = Vec::new();
        if shared {
            let autocrlf = if wsl_working_directory.is_some() {
                served.autocrlf.clone()
            } else {
                git::host_autocrlf(self.working_dir.as_deref())
            };
            git_env = git::environment(autocrlf);
        }
        let mut environment = Vec::new();
        for (key, value) in self.image_env.iter().chain(&git_env).chain(&config_env).chain(&self.env) {
            environment.retain(|(k, _)| k != key);
            environment.push((key.clone(), value.clone()));
        }
        let mut request = ContainerRequest::new(command);
        request.container_name = container_name;
        request.working_directory = working_directory;
        if !environment.is_empty() {
            request.environment = Some(environment);
        }
        request.filesystem = Some(FilesystemPolicy {
            readwrite_paths,
            readonly_paths,
            denied_paths: Vec::new(),
            clear_policy_on_exit: None,
        });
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
            port_mappings: self.port_mappings()?,
            ..Default::default()
        });
        Ok((request, Run { nfs: mounting, _served: served }))
    }

    /// The ports to forward. WSLC fails to start a container whose Windows port is taken, so
    /// that's checked first: a temporary container goes without the port, and an agent's
    /// container (whose ports are fixed) doesn't start.
    fn port_mappings(&self) -> Result<Vec<(u16, u16)>> {
        let mut mappings = Vec::new();
        for &(windows, container) in &self.ports {
            if std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, windows)).is_ok() {
                mappings.push((windows, container));
                continue;
            }
            let busy = format!("Windows port {windows} is in use (by another dev container or a program)");
            match (&self.name, &self.messages) {
                (Some(name), _) => {
                    return Err(Error::Agent(format!(
                        "{busy}, and container {name} forwards it (the definition's forwardPorts or \
                         appPort); stop what uses it and run again"
                    )))
                }
                (None, Some(messages)) => messages.warn(&format!("{busy}; not forwarding it")),
                (None, None) => {}
            }
        }
        Ok(mappings)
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
            "agent dev container '{name}' was created with different shares or ports ({}). They're fixed when \
             it's created: change the definition's mounts or forwardPorts (which recreates it), run with --rebuild, \
             or use --temporary",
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
