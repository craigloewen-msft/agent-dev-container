use crate::git;
use crate::paths::{self, Access, MountSet};
use crate::shim;
use crate::{Error, Result};
use mxc_sdk::v1::{
    self, configs::WslcConfig, ContainerRequest, Containment, FilesystemPolicy, MxcProcess, NetworkAction,
    NetworkEgressPolicy, NetworkIngressPolicy, NetworkPolicy, WaitResult,
};
use std::path::{Path, PathBuf};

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
/// [`name`](Self::name) keeps a persistent container instead. Containers get **full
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
        }
    }

    /// Runs in the persistent container `name` instead of a fresh one: it is created on
    /// the first run and kept (stopped) afterwards, so anything installed or changed in it
    /// is there next time. Names use 1–63 characters from `[a-z0-9_.-]`, starting with a
    /// letter or digit.
    ///
    /// The image, shares and networking are fixed when the container is created: a later
    /// run must use the same image and share the same folders with the same access, or it
    /// fails listing the differences. The command, working directory inside the shares
    /// and environment can change per run. One run at a time can use a container. See
    /// [`list_containers`](crate::list_containers) and
    /// [`remove_container`](crate::remove_container).
    pub fn name(mut self, name: impl Into<String>) -> Self {
        self.name = Some(name.into());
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
        let mut request = ContainerRequest::new(command);

        let mut mounts = MountSet::default();
        if let Some(dir) = &self.working_dir {
            let host = paths::host_path(dir)?;
            if !Path::new(&host).is_dir() {
                return Err(Error::Config(format!("working directory {host} is not an existing folder")));
            }
            mounts.add(host.clone(), Access::ReadWrite);
            request.working_directory = Some(host);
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
        let mut environment = Vec::new();
        if self.git_interop && !mounts.is_empty() {
            environment = git::environment(self.working_dir.as_deref());
        }
        for (key, value) in &self.env {
            environment.retain(|(k, _)| k != key);
            environment.push((key.clone(), value.clone()));
        }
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
        let result = v1::run(self.request(command)?, Default::default())?;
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
        Ok(v1::spawn(self.request(command)?, Default::default())?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wslc(request: &ContainerRequest) -> &WslcConfig {
        match &request.containment {
            Containment::Wslc(config) => config,
            other => panic!("unexpected containment {other:?}"),
        }
    }

    #[test]
    fn named_sandboxes_always_mount_the_shim_directory() {
        let shim_dir = paths::host_path(&shim::dir()).unwrap();
        let named = Sandbox::new("img:1").name("dev").request("true").unwrap();
        assert_eq!(wslc(&named).name.as_deref(), Some("dev"));
        assert_eq!(named.filesystem.unwrap().readonly_paths, [shim_dir]);

        let unnamed = Sandbox::new("img:1").request("true").unwrap();
        assert_eq!(wslc(&unnamed).name, None);
        assert!(unnamed.filesystem.is_none());
    }
}
