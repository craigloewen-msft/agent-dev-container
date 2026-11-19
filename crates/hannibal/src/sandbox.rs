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
/// Every run gets a fresh container from `image` with **full network access** (MXC's
/// bridged networking). Nothing else is configured: no host mounts (apart from hannibal's
/// own read-only PTY shim for [`run_interactive`](Self::run_interactive)) and no extra
/// environment.
///
/// ```no_run
/// use hannibal::Sandbox;
///
/// let code = Sandbox::new("my-agent:1.0").image_tar(r"C:\my-app\my-agent.tar").run_interactive(&["my-agent"])?;
/// # Ok::<_, hannibal::Error>(())
/// ```
#[derive(Debug, Clone)]
pub struct Sandbox {
    image: String,
    image_tar: Option<PathBuf>,
}

impl Sandbox {
    /// A sandbox running `image` (an OCI reference such as `my-agent:1.0`).
    pub fn new(image: impl Into<String>) -> Self {
        Self { image: image.into(), image_tar: None }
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

    /// Builds the MXC request that runs `command` (a POSIX `sh -c` command line).
    pub fn request(&self, command: impl Into<String>) -> Result<ContainerRequest> {
        self.request_with_mount(command, None)
    }

    /// Like [`request`](Self::request), optionally mounting `readonly_dir` into the container.
    pub(crate) fn request_with_mount(&self, command: impl Into<String>, readonly_dir: Option<&Path>) -> Result<ContainerRequest> {
        if self.image.trim().is_empty() {
            return Err(Error::Config("an image is required".into()));
        }
        let image_tar_path = self.image_tar.as_deref().map(absolute).transpose()?;
        let mut request = ContainerRequest::new(command);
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
            ..Default::default()
        });
        if let Some(dir) = readonly_dir {
            request.filesystem = Some(FilesystemPolicy {
                readwrite_paths: Vec::new(),
                readonly_paths: vec![absolute(dir)?],
                denied_paths: Vec::new(),
                clear_policy_on_exit: None,
            });
        }
        Ok(request)
    }

    /// Runs `command` to completion and captures its output.
    pub fn run(&self, command: impl Into<String>) -> Result<RunOutput> {
        let result = v1::run(self.request(command)?, Default::default())?;
        match result.outcome {
            WaitResult::Exited(exit_code) => Ok(RunOutput {
                exit_code,
                stdout: result.stdout,
                stderr: result.stderr,
                warnings: result.warnings,
            }),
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
