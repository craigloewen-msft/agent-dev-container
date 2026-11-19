use crate::network::NetworkPreset;
use crate::paths::{data_dir, host_path};
use crate::{Error, Result};
use mxc_sdk::v1::{
    self, configs::WslcConfig, ContainerRequest, Containment, FilesystemPolicy, MxcProcess,
    WaitResult,
};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Sibling stores tried, in order, when the preferred one is held by another live WSLC
/// session (a concurrent run, or a crashed run whose session hasn't been reaped yet).
const DEFAULT_STORE_SLOTS: u32 = 4;
/// `ERROR_SHARING_VIOLATION` as an HRESULT, as MXC formats it.
const STORE_BUSY: &str = "0x80070020";

/// A host directory made visible inside the container at its `/mnt/<drive>/...` path
/// (see [`container_path`](crate::container_path)).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mount {
    pub host: PathBuf,
    pub writable: bool,
}

/// Captured result of [`Sandbox::run`].
#[derive(Debug, Clone)]
pub struct RunOutput {
    pub exit_code: i32,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    /// Policy/operational warnings reported by MXC.
    pub warnings: Vec<String>,
}

/// Describes a WSL container and the MXC policy applied to it.
///
/// Every run gets a fresh container from `image`; only mounted host directories persist.
/// Defaults: [`NetworkPreset::default`] (public HTTPS only), no mounts, no timeout, image
/// store under `%LOCALAPPDATA%\hannibal\store`.
///
/// A WSLC image store can be used by only one live session at a time, so concurrent runs
/// fall back to sibling stores (`store-1`, `store-2`, ...; see
/// [`store_slots`](Self::store_slots)). Each store imports the image on its first use.
///
/// ```no_run
/// use hannibal::{NetworkPreset, Sandbox};
///
/// let out = Sandbox::new("alpine:latest")
///     .network(NetworkPreset::Isolated)
///     .run("echo hello from the sandbox")?;
/// assert_eq!(out.exit_code, 0);
/// # Ok::<_, hannibal::Error>(())
/// ```
#[derive(Debug, Clone)]
pub struct Sandbox {
    image: String,
    image_tar: Option<PathBuf>,
    store: Option<PathBuf>,
    store_slots: u32,
    cpus: Option<u32>,
    memory_mb: Option<u64>,
    gpu: bool,
    mounts: Vec<Mount>,
    workdir: Option<PathBuf>,
    env: Vec<(String, String)>,
    network: NetworkPreset,
    timeout: Option<Duration>,
    name: Option<String>,
    ports: Vec<(u16, u16)>,
}

impl Sandbox {
    /// A sandbox running `image` (an OCI reference such as `alpine:latest`).
    pub fn new(image: impl Into<String>) -> Self {
        Self {
            image: image.into(),
            image_tar: None,
            store: Some(data_dir().join("store")),
            store_slots: DEFAULT_STORE_SLOTS,
            cpus: None,
            memory_mb: None,
            gpu: false,
            mounts: Vec::new(),
            workdir: None,
            env: Vec::new(),
            network: NetworkPreset::default(),
            timeout: None,
            name: None,
            ports: Vec::new(),
        }
    }

    /// Import the image from a `docker save`/`wslc save` tar when it isn't in the store.
    ///
    /// The store is keyed by image name: if `image` is already present the tar is not
    /// re-imported, so give each build a unique tag.
    pub fn image_tar(mut self, tar: impl Into<PathBuf>) -> Self {
        self.image_tar = Some(tar.into());
        self
    }

    /// Image store location; `None` uses the WSLC SDK default (under `%TEMP%`).
    pub fn store(mut self, dir: Option<PathBuf>) -> Self {
        self.store = dir;
        self
    }

    /// How many stores (`<store>`, `<store>-1`, ...) to try when one is in use by another
    /// session. `1` fails instead of falling back. Ignored with the SDK default store.
    pub fn store_slots(mut self, slots: u32) -> Self {
        self.store_slots = slots.max(1);
        self
    }

    pub fn cpus(mut self, count: u32) -> Self {
        self.cpus = Some(count);
        self
    }

    pub fn memory_mb(mut self, mb: u64) -> Self {
        self.memory_mb = Some(mb);
        self
    }

    pub fn gpu(mut self, enabled: bool) -> Self {
        self.gpu = enabled;
        self
    }

    /// Mount a host directory read-only.
    pub fn mount_ro(mut self, host: impl Into<PathBuf>) -> Self {
        self.mounts.push(Mount { host: host.into(), writable: false });
        self
    }

    /// Mount a host directory read-write.
    pub fn mount_rw(mut self, host: impl Into<PathBuf>) -> Self {
        self.mounts.push(Mount { host: host.into(), writable: true });
        self
    }

    /// Start the command in this host directory (it must be mounted).
    pub fn workdir(mut self, host: impl Into<PathBuf>) -> Self {
        self.workdir = Some(host.into());
        self
    }

    /// Set an environment variable in the container (layered over the image's `ENV`).
    pub fn env(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        let key = key.into();
        self.env.retain(|(k, _)| *k != key);
        self.env.push((key, value.into()));
        self
    }

    pub fn network(mut self, preset: NetworkPreset) -> Self {
        self.network = preset;
        self
    }

    /// Stop the container if it runs longer than `limit`.
    pub fn timeout(mut self, limit: Duration) -> Self {
        self.timeout = Some(limit);
        self
    }

    pub fn name(mut self, name: impl Into<String>) -> Self {
        self.name = Some(name.into());
        self
    }

    /// Forward a Windows TCP port to a container port.
    pub fn publish(mut self, host_port: u16, container_port: u16) -> Self {
        self.ports.push((host_port, container_port));
        self
    }

    pub fn image(&self) -> &str {
        &self.image
    }

    pub fn image_tar_path(&self) -> Option<&Path> {
        self.image_tar.as_deref()
    }

    pub fn mounts(&self) -> &[Mount] {
        &self.mounts
    }

    pub fn network_preset(&self) -> &NetworkPreset {
        &self.network
    }

    pub fn environment(&self) -> &[(String, String)] {
        &self.env
    }

    /// Builds the MXC request that runs `command` (a POSIX `sh -c` command line) in this sandbox.
    pub fn request(&self, command: impl Into<String>) -> Result<ContainerRequest> {
        self.request_in(command, self.store.as_deref())
    }

    fn request_in(&self, command: impl Into<String>, store: Option<&Path>) -> Result<ContainerRequest> {
        if self.image.trim().is_empty() {
            return Err(Error::Config("an image is required".into()));
        }
        let mut readwrite_paths = Vec::new();
        let mut readonly_paths = Vec::new();
        for m in &self.mounts {
            let p = host_path(&m.host)?;
            if m.writable { readwrite_paths.push(p) } else { readonly_paths.push(p) }
        }
        let filesystem = (!self.mounts.is_empty()).then(|| FilesystemPolicy {
            readwrite_paths,
            readonly_paths,
            denied_paths: Vec::new(),
            clear_policy_on_exit: None,
        });
        let working_directory = self.workdir.as_deref().map(host_path).transpose()?;
        let image_tar_path = self.image_tar.as_deref().map(host_path).transpose()?;
        let storage_path = store.map(host_path).transpose()?;
        let timeout_ms = self
            .timeout
            .map(|t| u32::try_from(t.as_millis()).unwrap_or(u32::MAX).max(1));

        let mut request = ContainerRequest::new(command);
        request.containment = Containment::Wslc(WslcConfig {
            image: self.image.clone(),
            image_tar_path,
            cpu_count: self.cpus,
            memory_mb: self.memory_mb,
            gpu: self.gpu,
            storage_path,
            port_mappings: self.ports.clone(),
        });
        request.filesystem = filesystem;
        request.network = Some(self.network.to_policy());
        request.working_directory = working_directory;
        request.environment = (!self.env.is_empty()).then(|| self.env.clone());
        request.timeout_ms = timeout_ms;
        request.container_name = self.name.clone();
        Ok(request)
    }

    /// The stores to try, in order.
    fn store_candidates(&self) -> Vec<Option<PathBuf>> {
        let Some(store) = &self.store else { return vec![None] };
        let name = store.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        (0..self.store_slots)
            .map(|k| Some(if k == 0 { store.clone() } else { store.with_file_name(format!("{name}-{k}")) }))
            .collect()
    }

    /// Calls `start` with a request for each candidate store until one isn't busy.
    fn with_free_store<T>(
        &self,
        command: impl Into<String>,
        start: impl Fn(ContainerRequest) -> std::result::Result<T, v1::Error>,
    ) -> Result<T> {
        let command = command.into();
        let candidates = self.store_candidates();
        let last = candidates.len() - 1;
        for (i, store) in candidates.iter().enumerate() {
            if let Some(dir) = store {
                std::fs::create_dir_all(dir)
                    .map_err(|e| Error::io(format!("creating image store {}", dir.display()), e))?;
            }
            match start(self.request_in(command.clone(), store.as_deref())?) {
                Err(e) if i < last && is_store_busy(&e) => continue,
                other => return Ok(other?),
            }
        }
        unreachable!("store_candidates is never empty")
    }

    /// Runs `command` to completion and captures its output.
    pub fn run(&self, command: impl Into<String>) -> Result<RunOutput> {
        let result = self.with_free_store(command, |req| v1::run(req, Default::default()))?;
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
        self.with_free_store(command, |req| v1::spawn(req, Default::default()))
    }
}

fn is_store_busy(e: &v1::Error) -> bool {
    e.native_code.as_deref() == Some(STORE_BUSY) || e.message.contains(STORE_BUSY)
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use crate::EgressRules;

    #[test]
    fn request_carries_policy() {
        let req = Sandbox::new("img:1")
            .image_tar(r"C:\dist\img.tar")
            .store(None)
            .cpus(4)
            .memory_mb(4096)
            .mount_rw(r"C:\work")
            .mount_ro(r"\\?\C:\tools")
            .workdir(r"C:\work")
            .env("A", "1")
            .env("A", "2")
            .network(NetworkPreset::Filtered(EgressRules::new().allow_tcp_port(22)))
            .timeout(Duration::from_secs(5))
            .request("echo hi")
            .unwrap();

        assert_eq!(req.command, "echo hi");
        let Containment::Wslc(cfg) = &req.containment else { panic!("not wslc") };
        assert_eq!(cfg.image, "img:1");
        assert_eq!(cfg.image_tar_path.as_deref(), Some(r"C:\dist\img.tar"));
        assert_eq!((cfg.cpu_count, cfg.memory_mb, cfg.storage_path.clone()), (Some(4), Some(4096), None));
        let fs = req.filesystem.unwrap();
        assert_eq!(fs.readwrite_paths, vec![r"C:\work".to_string()]);
        assert_eq!(fs.readonly_paths, vec![r"C:\tools".to_string()]);
        assert_eq!(req.working_directory.as_deref(), Some(r"C:\work"));
        assert_eq!(req.environment, Some(vec![("A".into(), "2".into())]));
        assert_eq!(req.timeout_ms, Some(5000));
        let egress = req.network.unwrap().egress.unwrap();
        assert_eq!(egress.allow.unwrap()[0].ports.as_ref().unwrap()[0].port, Some(22));
    }

    #[test]
    fn rejects_unmappable_mounts() {
        let err = Sandbox::new("img").mount_rw(r"\\server\share").request("true").unwrap_err();
        assert!(matches!(err, Error::Config(_)), "{err}");
    }

    #[test]
    fn busy_stores_fall_back_to_numbered_siblings() {
        let stores = Sandbox::new("img").store(Some(r"C:\data\store".into())).store_slots(3).store_candidates();
        let expected: Vec<Option<PathBuf>> =
            [r"C:\data\store", r"C:\data\store-1", r"C:\data\store-2"].iter().map(|p| Some(p.into())).collect();
        assert_eq!(stores, expected);
        assert_eq!(Sandbox::new("img").store(None).store_candidates(), vec![None]);
    }
}
