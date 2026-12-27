use crate::config::HostConfig;
use crate::devcontainer::Messages;
use crate::git;
use crate::guard;
use crate::nfs;
use crate::paths::{self, Access, MountSet};
use crate::progress::{self, Bar};
use crate::shim;
use crate::wsl;
use crate::{Error, Result};
use mxc_sdk::v1::{
    configs::{WslcConfig, WslcNamedVolume},
    ContainerRequest, Containment, FilesystemPolicy, NetworkAction, NetworkEgressPolicy, NetworkIngressPolicy,
    NetworkPeerPolicy, NetworkPolicy, NetworkPortPolicy, NetworkProtocol, NetworkRulePolicy,
};
use std::net::{IpAddr, Ipv4Addr, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;
use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
use windows_sys::Win32::System::Threading::{GetActiveProcessorCount, ALL_PROCESSOR_GROUPS};

fn absolute(path: &Path) -> Result<String> {
    Ok(std::path::absolute(path)
        .map_err(|e| Error::io(format!("resolving {}", path.display()), e))?
        .to_string_lossy()
        .into_owned())
}

fn host_resources() -> Result<(u32, u64)> {
    // SAFETY: this queries the host's active processors across all processor groups.
    let cpus = unsafe { GetActiveProcessorCount(ALL_PROCESSOR_GROUPS) };
    if cpus == 0 {
        return Err(Error::io("querying host CPU count", std::io::Error::last_os_error()));
    }
    // SAFETY: MEMORYSTATUSEX is plain data; the API requires its size before filling it.
    let mut memory: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
    memory.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
    if unsafe { GlobalMemoryStatusEx(&mut memory) } == 0 {
        return Err(Error::io("querying host memory", std::io::Error::last_os_error()));
    }
    Ok((cpus, memory.ullTotalPhys / 2 / (1024 * 1024)))
}

/// A WSL container image, run through MXC with MXC's default policy.
///
/// Every run gets a fresh container from `image`, deleted when the run ends. Containers use
/// all host logical CPUs and half the host's total physical RAM. Containers get **network
/// access only to [`ALLOWED_HOSTS`]** on port 443 (through MXC's filtering proxy, so only
/// proxy-aware TCP clients reach out), also when forwarding ports. By default no host files are shared; use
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
    /// The image store to use, leased before the image was built into it.
    store: Option<Arc<crate::images::Store>>,
    working_dir: Option<PathBuf>,
    shares: Vec<(PathBuf, Access)>,
    volumes: Vec<WslcNamedVolume>,
    ports: Vec<(u16, u16)>,
    env: Vec<(String, String)>,
    configs: Vec<HostConfig>,
    image_env: Vec<(String, String)>,
    setup: String,
    /// `($HOME-relative path, contents)` of files written when the container starts.
    home_files: Vec<(String, String)>,
    /// Hosts the container can reach besides [`ALLOWED_HOSTS`].
    hosts: Vec<&'static str>,
    messages: Option<Messages>,
    start_message: Option<String>,
    /// The workspace and agent the run is recorded for, for `--attach`.
    attachable: Option<(PathBuf, &'static str)>,
}

/// The hosts the container can reach (on port 443): Claude Code, GitHub and npm. MXC filters
/// by IPv4 address, so they're resolved on Windows when the run starts ([`allowed_egress`]).
const ALLOWED_HOSTS: &[&str] = &[
    "api.anthropic.com",
    "claude.ai",
    "platform.claude.com",
    "console.anthropic.com",
    "github.com",
    "api.github.com",
    "codeload.github.com",
    "raw.githubusercontent.com",
    "objects.githubusercontent.com",
    "release-assets.githubusercontent.com",
    "registry.npmjs.org",
    "packagefeedproxy.microsoft.io",
    // packagefeedproxy.microsoft.io redirects package downloads to Azure Artifacts.
    "pkgs.dev.azure.com",
    "pkgs.visualstudio.com",
    "vsblob.vsassets.io",
];

/// IPv4 ranges of the allowed hosts, besides [`GITHUB_RANGES`]. MXC's proxy resolves names
/// itself, and github.com and the npm feed proxy rotate between addresses, so a host can
/// resolve differently in the container than it did on Windows when the run started.
/// Anthropic's ranges are published at
/// <https://platform.claude.com/docs/en/api/ip-addresses>.
/// packagefeedproxy.microsoft.io's are the Azure Front Door blocks it rotates within, and
/// those of the Azure Artifacts hosts it redirects package downloads to
/// (`ms-feed-*.pkgs.visualstudio.com`, `*.vsblob.vsassets.io`, all on `bx-msedge.net`).
#[rustfmt::skip]
const ALLOWED_RANGES: &[&str] = &[
    // Anthropic
    "160.79.104.0/23", "153.61.224.0/22",
    // packagefeedproxy.microsoft.io, and the Azure Artifacts hosts it redirects to
    "150.171.109.0/24", "150.171.110.0/24", "150.171.73.0/24", "150.171.74.0/24",
];

/// GitHub's IPv4 `web`, `api` and `git` ranges from <https://api.github.com/meta>
/// (2026-12-27, collapsed), allowed like [`ALLOWED_RANGES`]. Refresh them if git in the
/// container fails with "CONNECT tunnel failed, response 403"; to compare them with the
/// published ones, run
/// `cargo test -p agent-dev-container github_ranges_are_current -- --ignored`.
#[rustfmt::skip]
const GITHUB_RANGES: &[&str] = &[
    "4.149.56.144/28", "4.149.173.80/28", "4.158.254.48/28", "4.159.108.160/28", "4.159.197.192/28",
    "4.163.8.144/28", "4.186.157.192/28", "4.187.247.160/28", "4.195.217.80/28", "4.196.32.112/28",
    "4.207.215.240/28", "4.208.26.193/32", "4.208.26.197/32", "4.208.26.198/32", "4.208.26.200/32",
    "4.209.111.112/28", "4.209.112.0/28", "4.225.11.194/32", "4.225.11.199/32", "4.225.11.200/31",
    "4.225.187.240/28", "4.225.189.240/28", "4.228.31.144/31", "4.228.31.149/32", "4.228.31.150/32",
    "4.232.238.80/28", "4.232.238.192/27", "4.234.31.32/28", "4.234.31.128/28", "4.234.47.112/28",
    "4.236.95.112/28", "4.237.22.34/32", "4.237.22.36/32", "4.237.22.38/32", "4.237.22.40/32",
    "4.249.131.163/32", "4.249.131.164/32", "4.249.131.166/32", "9.235.28.112/28", "9.235.30.16/28",
    "9.235.30.32/28", "9.235.83.0/28", "9.235.100.0/28", "20.6.7.16/28", "20.26.58.32/28", "20.26.68.64/28",
    "20.26.156.210/32", "20.26.156.213/32", "20.26.156.214/31", "20.27.163.208/28", "20.27.177.113/32",
    "20.27.177.116/32", "20.27.177.118/31", "20.29.134.17/32", "20.29.134.19/32", "20.29.134.22/31",
    "20.64.190.224/28", "20.87.245.0/32", "20.87.245.2/32", "20.87.245.4/32", "20.87.245.6/32",
    "20.169.109.160/28", "20.172.24.160/28", "20.175.192.146/31", "20.175.192.149/32", "20.199.39.227/32",
    "20.199.39.228/32", "20.199.39.232/32", "20.200.245.244/31", "20.200.245.247/32", "20.200.245.248/32",
    "20.205.243.160/31", "20.205.243.166/32", "20.205.243.168/32", "20.207.73.81/32", "20.207.73.82/31",
    "20.207.73.85/32", "20.208.89.80/28", "20.208.91.0/28", "20.215.35.144/28", "20.215.35.160/27",
    "20.215.35.192/27", "20.217.135.0/31", "20.217.135.4/31", "20.233.83.145/32", "20.233.83.146/32",
    "20.233.83.148/31", "20.247.166.64/28", "20.250.119.67/32", "20.250.119.68/32", "20.250.119.72/32",
    "20.254.76.112/28", "40.121.125.32/28", "40.121.125.128/26", "40.121.125.192/27", "48.200.82.112/28",
    "48.202.10.80/28", "48.202.91.176/28", "48.202.248.38/31", "48.202.248.40/32", "48.204.201.2/32",
    "48.204.201.5/32", "48.204.201.6/32", "57.155.223.240/28", "57.166.80.144/28", "74.158.248.0/28",
    "74.161.57.176/28", "74.161.79.192/28", "134.33.86.160/28", "134.112.42.64/28", "134.112.58.144/28",
    "134.112.58.160/27", "135.235.149.144/28", "140.82.112.0/20", "143.55.64.0/20", "172.130.18.192/28",
    "172.130.45.112/28", "172.130.99.48/28", "172.130.153.16/28", "172.130.201.80/28", "172.131.120.80/28",
    "172.134.53.0/28", "172.134.120.128/28", "172.139.64.112/28", "172.170.96.144/28", "172.182.252.130/32",
    "172.182.252.133/32", "172.182.252.135/32", "172.182.252.137/32", "172.194.155.208/28",
    "172.194.218.192/28", "172.213.77.160/28", "185.199.108.0/22", "192.30.252.0/22",
];

/// Image bytes taken as MXC importing the image into a store that might have had it.
const IMPORT_NOTICED: u64 = 32 << 20;

/// A container being started, from [`Sandbox::announce`].
pub(crate) struct Starting {
    messages: Messages,
    since: Instant,
    import: Option<Bar>,
}

/// What a run needs besides its MXC request, from [`Sandbox::build_request`]: its NFS mounts,
/// made once MXC has started it ([`Run::mount`]), and what keeps the distros serving them
/// running until it's dropped.
pub(crate) struct Run {
    /// The run's MXC session, named after its container.
    session: String,
    /// The image store the run uses, held until it ends.
    store: Arc<crate::images::Store>,
    nfs: Option<nfs::Mounts>,
    /// Reports what the container left that git on Windows would run (see [`guard`]).
    pub(crate) guard: guard::Guard,
    _served: wsl::Served,
    /// Records the run for `--attach` while it runs.
    _record: Option<crate::attach::Record>,
}

impl Run {
    /// Makes the run's NFS mounts in its started container.
    pub(crate) fn mount(&self) -> Result<()> {
        self.nfs.as_ref().map_or(Ok(()), nfs::Mounts::mount)
    }

    /// Removes the images no definition uses anymore from MXC's store, in the background,
    /// through the run's live session.
    pub(crate) fn prune_images(&self) {
        let session = self.session.clone();
        let store = self.store.clone();
        std::thread::spawn(move || {
            crate::images::prune_store(Some(&session), Some(store.dir()), &crate::images::retained())
        });
    }
}

impl Starting {
    /// Reports that the container started.
    pub(crate) fn started(self) {
        let grown = self.import.map_or(0, Bar::finish);
        let time = crate::devcontainer::elapsed(self.since);
        if grown >= IMPORT_NOTICED {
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
            store: None,
            working_dir: None,
            shares: Vec::new(),
            volumes: Vec::new(),
            ports: Vec::new(),
            env: Vec::new(),
            configs: Vec::new(),
            image_env: Vec::new(),
            setup: String::new(),
            home_files: Vec::new(),
            hosts: Vec::new(),
            messages: None,
            start_message: None,
            attachable: None,
        }
    }

    /// Reports starting the container to `messages`: the shares, then `start`, then (with a
    /// progress bar) MXC importing the image, which it does when the store doesn't have it yet.
    pub(crate) fn progress(mut self, messages: Messages, start: impl Into<String>) -> Self {
        self.messages = Some(messages);
        self.start_message = Some(start.into());
        self
    }

    /// Reports that `request` (with `run`'s NFS mounts) is about to start; [`Starting::started`]
    /// reports it started.
    pub(crate) fn announce(&self, request: &ContainerRequest, run: &Run) -> Option<Starting> {
        let messages = self.messages.clone()?;
        if let Some(fs) = &request.filesystem {
            let shim = paths::host_path(&shim::dir()).unwrap_or_default();
            let nfs = run.nfs.as_ref().map_or(&[][..], nfs::Mounts::mounts);
            // A path in a share of the other access is listed with it, relative to it.
            let rw: Vec<&str> = fs.readwrite_paths.iter().map(String::as_str).collect();
            let ro: Vec<&str> = fs.readonly_paths.iter().map(String::as_str).filter(|p| *p != shim).collect();
            let outer = |p: &str, shares: &[&str]| {
                shares
                    .iter()
                    .enumerate()
                    .find_map(|(i, s)| Path::new(p).strip_prefix(s).ok().map(|rel| (i, rel.display().to_string())))
            };
            let mut except: Vec<Vec<String>> = vec![Vec::new(); rw.len() + ro.len()];
            let mut nested = vec![false; rw.len() + ro.len()];
            for (i, p) in ro.iter().enumerate() {
                if let Some((j, rel)) = outer(p, &rw) {
                    except[j].push(rel);
                    nested[rw.len() + i] = true;
                }
            }
            for (i, p) in rw.iter().enumerate() {
                if let Some((j, rel)) = outer(p, &ro) {
                    except[rw.len() + j].push(rel);
                    nested[i] = true;
                }
            }
            let shares: Vec<String> = rw
                .iter()
                .map(|p| (p, "read-write", "read-only"))
                .chain(ro.iter().map(|p| (p, "read-only", "read-write")))
                .zip(except)
                .zip(nested)
                .filter(|(_, nested)| !nested)
                .map(|(((p, access, other), except), _)| match except.is_empty() {
                    true => format!("{p} ({access})"),
                    false => format!("{p} ({access}, but {} {other})", except.join(", ")),
                })
                .chain(nfs.iter().map(|m| {
                    format!("{} (WSL, {})", m.container_path, if m.read_only { "read-only" } else { "read-write" })
                }))
                .collect();
            if !shares.is_empty() {
                messages.info(&format!("Sharing {}", shares.join(", ")));
            }
        }
        if let Containment::Wslc(WslcConfig { port_mappings, named_volumes, .. }) = &request.containment {
            if !named_volumes.is_empty() {
                let volumes: Vec<String> = named_volumes
                    .iter()
                    .map(|v| {
                        let new = if run.store.has_volume(&v.name) { "" } else { "new " };
                        let ro = if v.read_only { ", read-only" } else { "" };
                        format!("{} ({new}volume {}{ro})", v.container_path, v.name)
                    })
                    .collect();
                messages.info(&format!("Keeping {} in {}", volumes.join(", "), run.store.dir().display()));
            }
            if !port_mappings.is_empty() {
                let ports: Vec<String> = port_mappings.iter().map(|p| crate::devcontainer::port_text(*p)).collect();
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
            let disk = run.store.disk();
            let base = progress::file_size(&disk);
            Bar::start(progress::file_size(tar), IMPORT_NOTICED, move || {
                progress::file_size(&disk).saturating_sub(base) / 2
            })
        });
        Some(Starting { messages, since: Instant::now(), import })
    }

    /// Records each run, while its container runs, as `agent`'s for host folder `workspace`,
    /// so `agent-dev-container <agent> --attach` can open a shell in it ([`crate::attach`]).
    pub(crate) fn attachable(mut self, workspace: impl Into<PathBuf>, agent: &'static str) -> Self {
        self.attachable = Some((workspace.into(), agent));
        self
    }

    /// Shares the user's config `config` with the container, live and read-write: the
    /// container uses the same files as Windows, so a sign-in or setting made on either side
    /// is there for every run. See [`HostConfig`].
    pub fn config(mut self, config: HostConfig) -> Self {
        self.configs.push(config);
        self
    }

    /// The image's `ENV`, which MXC drops once any variable is set: set under everything else.
    pub(crate) fn image_env(mut self, env: Vec<(String, String)>) -> Self {
        self.image_env = env;
        self
    }

    /// Shell code run before the command (after `HOME`, `PATH`, tools and configs are set up,
    /// and the setup code added before).
    pub(crate) fn setup(mut self, script: &str) -> Self {
        self.setup += script;
        self
    }

    /// Writes `contents` to `$HOME/<rel>` in the container when it starts (after the config
    /// links, so not under one of them: that would write it on Windows), e.g. instructions
    /// for an agent that reads them from a file.
    pub fn home_file(mut self, rel: impl Into<String>, contents: impl Into<String>) -> Self {
        self.home_files.push((rel.into(), contents.into()));
        self
    }

    /// Also lets the container reach `hosts` (on port 443), resolved like [`ALLOWED_HOSTS`].
    pub fn allow_hosts(mut self, hosts: &[&'static str]) -> Self {
        self.hosts.extend_from_slice(hosts);
        self
    }

    /// Sets environment variable `key` in the container, over the image's `ENV` and
    /// agent-dev-container's own variables. Host environment variables are never passed through.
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

    /// Mounts named volume `name` at container path `target`. A volume is a disk in the run's
    /// image store that lasts across runs, made the first time a run uses it (owned by
    /// `owner`, a `(uid, gid)`, or root) and filled with what the image has at `target`. Use
    /// it for folders that should be kept but not shared, e.g. `node_modules`. Runs prefer the
    /// store that has their volumes; a run in another store gets new, empty ones.
    pub(crate) fn volume(
        mut self,
        name: impl Into<String>,
        target: impl Into<String>,
        read_only: bool,
        owner: Option<(u32, u32)>,
    ) -> Self {
        self.volumes.push(WslcNamedVolume { name: name.into(), container_path: target.into(), read_only, owner });
        self
    }

    /// Forwards Windows `127.0.0.1:windows` to the container's port `container` (MXC's port
    /// mappings). Like Docker's `-p`, this reaches servers listening on all the container's
    /// interfaces (`0.0.0.0`), not ones listening on its `localhost` only.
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

    /// Runs in image store `store` (leased already, e.g. to build the image into it) instead
    /// of leasing one for each run.
    pub(crate) fn store(mut self, store: Arc<crate::images::Store>) -> Self {
        self.store = Some(store);
        self
    }

    /// Builds the MXC request that runs `command` (a POSIX `sh -c` command line, started by
    /// the PTY shim), with the configured shares and working directory, also sharing
    /// `extra_rw` (normalized host paths) read-write and agent-dev-container's PTY-shim directory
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
        let (cpu_count, memory_mb) = host_resources()?;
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
        let mut checks = Vec::new();
        for config in &self.configs {
            let prepared = config.prepare()?;
            mounts.add(prepared.host, Access::ReadWrite);
            for path in prepared.readonly {
                mounts.add(path, Access::ReadOnly);
            }
            config_env.extend(prepared.env);
            links.extend(prepared.links);
            checks.extend(prepared.checks);
        }
        if !self.configs.is_empty() || !self.setup.is_empty() || !self.home_files.is_empty() {
            command = prelude(&links, &self.home_files)? + &self.setup + &command;
        }
        let shared = !mounts.is_empty();
        mounts.add(paths::host_path(&shim::dir())?, Access::ReadOnly);
        // Every .git in the read-write shares is read-only, so the container can't plant hooks
        // or settings that git on Windows would run.
        let (readwrite, _) = mounts.clone().into_lists();
        let guard = guard::scan(&readwrite, checks, self.messages.clone());
        for path in guard.readonly_paths() {
            mounts.add(path, Access::ReadOnly);
        }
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
        // MXC names the run's session after its container, which the mounts are made and old
        // images removed through.
        let session = nfs::run_name();
        let volume_names: Vec<&str> = self.volumes.iter().map(|v| v.name.as_str()).collect();
        let store = match &self.store {
            Some(store) => store.clone(),
            None => Arc::new(crate::images::Store::lease(self.messages.as_ref(), &volume_names)?),
        };
        let record = self.attachable.as_ref().and_then(|(workspace, agent)| {
            crate::attach::Record::create(&session, workspace, agent)
                .inspect_err(|e| {
                    if let Some(messages) = &self.messages {
                        messages.warn(&format!("could not record the run, so --attach won't find it: {e}"));
                    }
                })
                .ok()
        });
        let volume_targets = self.volumes.iter().map(|v| v.container_path.clone()).collect();
        let mounting = (!served.mounts.is_empty())
            .then(|| nfs::Mounts::new(session.clone(), served.mounts.clone(), volume_targets));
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
        request.container_name = Some(session.clone());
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
        let port_mappings = self.port_mappings();
        request.network = Some(self.network_policy());
        request.containment = Containment::Wslc(WslcConfig {
            image: self.image.clone(),
            image_tar_path,
            cpu_count: Some(cpu_count),
            memory_mb: Some(memory_mb),
            port_mappings,
            storage_path: Some(store.dir().to_string_lossy().into_owned()),
            named_volumes: self.volumes.clone(),
            ..Default::default()
        });
        Ok((request, Run { session, store, nfs: mounting, guard, _served: served, _record: record }))
    }

    /// Egress only to [`allowed_egress`] on TCP 443. Allow rules make MXC route the container
    /// through its built-in filtering proxy, which resolves names (and serves the container's
    /// DNS), checks each address against the rules, and also relays forwarded ports (on
    /// Windows `127.0.0.1`).
    fn network_policy(&self) -> NetworkPolicy {
        NetworkPolicy {
            egress: Some(NetworkEgressPolicy {
                default: Some(NetworkAction::Deny),
                allow: Some(vec![NetworkRulePolicy {
                    to: Some(allowed_egress(&self.hosts).into_iter().map(NetworkPeerPolicy::new).collect()),
                    ports: Some(vec![NetworkPortPolicy {
                        protocol: Some(NetworkProtocol::Tcp),
                        port: Some(443),
                        end_port: None,
                    }]),
                }]),
                ..Default::default()
            }),
            ingress: Some(NetworkIngressPolicy {
                default: Some(NetworkAction::Deny),
                host_loopback: Some(NetworkAction::Deny),
            }),
            runtime_config: None,
        }
    }

    /// The ports to forward. WSLC fails to start a container whose Windows port is taken, so
    /// that's checked first, and the container goes without the port.
    fn port_mappings(&self) -> Vec<(u16, u16)> {
        let mut mappings = Vec::new();
        for &(windows, container) in &self.ports {
            if std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, windows)).is_ok() {
                mappings.push((windows, container));
            } else if let Some(messages) = &self.messages {
                messages.warn(&format!(
                    "Windows port {windows} is in use (by another dev container or a program); not forwarding it"
                ));
            }
        }
        mappings
    }
}

/// The IPv4 destinations the container can reach: [`ALLOWED_RANGES`], [`GITHUB_RANGES`], and
/// the public addresses [`ALLOWED_HOSTS`] and `extra` hosts resolve to on Windows now (looked
/// up in parallel; a host that doesn't resolve is left out).
fn allowed_egress(extra: &[&'static str]) -> Vec<String> {
    let mut cidrs: Vec<String> = ALLOWED_RANGES.iter().chain(GITHUB_RANGES).map(|&cidr| cidr.to_string()).collect();
    let resolved: Vec<Ipv4Addr> = std::thread::scope(|scope| {
        let lookups: Vec<_> = ALLOWED_HOSTS
            .iter()
            .chain(extra)
            .map(|&host| {
                scope.spawn(move || (host, 443).to_socket_addrs().map(Iterator::collect::<Vec<_>>).unwrap_or_default())
            })
            .collect();
        lookups
            .into_iter()
            .flat_map(|lookup| lookup.join().unwrap_or_default())
            .filter_map(|address: std::net::SocketAddr| match address.ip() {
                IpAddr::V4(ip) => Some(ip),
                IpAddr::V6(_) => None,
            })
            .collect()
    });
    for ip in resolved {
        // Only public addresses: a name resolving to a local or private one (split DNS,
        // or MXC's own networks, which it rejects) mustn't open that up.
        let public = !(ip.is_private()
            || ip.is_loopback()
            || ip.is_link_local()
            || ip.is_unspecified()
            || ip.is_multicast()
            || ip.is_broadcast()
            || ip.octets()[0] == 0
            || ip.octets()[0] >= 240
            || (ip.octets()[0] == 100 && ip.octets()[1] & 0xc0 == 64));
        let cidr = format!("{ip}/32");
        if public && !cidrs.contains(&cidr) {
            cidrs.push(cidr);
        }
    }
    cidrs
}

/// Shell code run before the command when configs or setup are used. MXC replaces the
/// image's environment once any variable is set, so `HOME` (from `/etc/passwd`) and `PATH`
/// get defaults; then config links are made in `$HOME`, and `files` written there.
fn prelude(links: &[(String, String)], files: &[(String, String)]) -> Result<String> {
    let mut prelude = String::from(
        "[ -n \"$HOME\" ] || HOME=$(awk -F: -v u=\"$(id -u)\" '$3==u{print $6;exit}' /etc/passwd 2>/dev/null); \
         export HOME=\"${HOME:-/}\"; \
         PATH=\"${PATH:-/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin}\"; export PATH; ",
    );
    for (rel, target) in links {
        prelude += &crate::config::link_command(rel, target);
    }
    for (rel, contents) in files {
        prelude += &crate::config::write_command(rel, contents)?;
    }
    Ok(prelude)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;
    use std::time::Duration;

    /// An IPv4 range: its first address and prefix length.
    type Range = (u32, u8);

    fn parse(cidr: &str) -> Range {
        let (address, prefix) = cidr.split_once('/').expect(cidr);
        (address.parse::<Ipv4Addr>().expect(cidr).into(), prefix.parse().expect(cidr))
    }

    fn contains(outer: Range, inner: Range) -> bool {
        outer.1 <= inner.1 && (outer.0 ^ inner.0).checked_shr(32 - u32::from(outer.1)).unwrap_or(0) == 0
    }

    /// The fewest ranges covering the same addresses: without those inside others, and with
    /// adjacent halves joined.
    fn collapse(ranges: impl IntoIterator<Item = Range>) -> BTreeSet<Range> {
        let mut collapsed = BTreeSet::new();
        for mut range in ranges {
            if collapsed.iter().any(|&other| contains(other, range)) {
                continue;
            }
            collapsed.retain(|&other| !contains(range, other));
            while range.1 > 0 && collapsed.remove(&(range.0 ^ (1 << (32 - range.1)), range.1)) {
                range = (range.0 & !(1 << (32 - range.1)), range.1 - 1);
            }
            collapsed.insert(range);
        }
        collapsed
    }

    #[test]
    fn ranges_collapse() {
        let collapsed = |cidrs: &[&str]| collapse(cidrs.iter().map(|cidr| parse(cidr)));
        let expected = |cidrs: &[&str]| cidrs.iter().map(|cidr| parse(cidr)).collect::<BTreeSet<_>>();
        // Halves join, repeatedly and in any order.
        assert_eq!(collapsed(&["10.0.0.32/27", "10.0.0.16/28", "10.0.0.0/28"]), expected(&["10.0.0.0/26"]));
        // Neighbors that aren't halves of one range don't.
        let neighbors = ["10.0.0.16/28", "10.0.0.32/28"];
        assert_eq!(collapsed(&neighbors), expected(&neighbors));
        // Duplicates and ranges inside others go, whichever comes first.
        assert_eq!(
            collapsed(&["10.0.0.5/32", "10.0.0.0/24", "10.0.0.0/24", "10.0.0.9/32"]),
            expected(&["10.0.0.0/24"])
        );
    }

    /// Compares [`GITHUB_RANGES`] with the ranges GitHub publishes now. Run it with
    /// `cargo test -p agent-dev-container github_ranges_are_current -- --ignored`.
    #[test]
    #[ignore = "needs the network"]
    fn github_ranges_are_current() {
        let mut response = crate::devcontainer::http_agent(Duration::from_secs(60))
            .get("https://api.github.com/meta")
            .call()
            .expect("downloading GitHub's ranges");
        let body = response.body_mut().read_to_string().expect("reading GitHub's ranges");
        let meta: serde_json::Value = serde_json::from_str(&body).expect("parsing GitHub's ranges");
        let published = collapse(["web", "api", "git"].into_iter().flat_map(|service| {
            let cidrs = meta[service].as_array().unwrap_or_else(|| panic!("GitHub lists no {service} ranges"));
            let cidrs = cidrs.iter().map(|cidr| cidr.as_str().expect("a range is a string"));
            cidrs.filter(|cidr| !cidr.contains(':')).map(parse).collect::<Vec<_>>()
        }));
        assert!(!published.is_empty(), "GitHub lists no IPv4 ranges");

        let allowed = collapse(GITHUB_RANGES.iter().map(|cidr| parse(cidr)));
        // The ranges in `ranges` that `others` don't cover.
        let uncovered = |ranges: &BTreeSet<Range>, others: &BTreeSet<Range>| -> Vec<String> {
            ranges
                .iter()
                .filter(|&&range| !others.iter().any(|&other| contains(other, range)))
                .map(|&(address, prefix)| format!("{}/{prefix}", Ipv4Addr::from(address)))
                .collect()
        };
        // Stale ranges matter too: they may belong to someone else now.
        let (missing, stale) = (uncovered(&published, &allowed), uncovered(&allowed, &published));
        assert!(
            missing.is_empty() && stale.is_empty(),
            "{} of GitHub's {} ranges are missing:\n{}\n{} ranges are no longer GitHub's:\n{}",
            missing.len(),
            published.len(),
            missing.join("\n"),
            stale.len(),
            stale.join("\n")
        );
    }
}
