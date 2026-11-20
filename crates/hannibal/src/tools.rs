//! Tools that hannibal installs and updates on the host and injects into containers.
//!
//! A tool (e.g. an agent CLI) is kept in a store on Windows, not in the image, so every
//! container, including a persistent one created long ago, runs the version the host has
//! now. The store, `%LOCALAPPDATA%\hannibal\tools`, is mounted read-only (named containers
//! always mount it, so their fixed mounts never change) and [`Sandbox::tool`] puts the
//! tool's files on the container's `PATH`:
//!
//! ```text
//! tools\<tool>\state.json                         current and previous version
//! tools\<tool>\update.lock                        held while installing or updating
//! tools\<tool>\versions\<version>\gnu|musl\...    one folder per C library
//! tools\<tool>\versions\<version>\.in-use         share-locked by runs using the version
//! ```
//!
//! [`Tool::ensure`] returns the installed version right away and downloads a newer one in
//! the background, used from the next run on. Downloads resume where they stopped and are
//! verified against the size and SHA-256 the [`ToolSource`] gives. Two versions are kept;
//! older ones are removed once no run uses them.

use crate::sandbox::Sandbox;
use crate::{Error, Result};
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc};
use std::time::Duration;

/// Error type for [`ToolSource`] implementations.
pub type BoxError = Box<dyn std::error::Error + Send + Sync>;

const STATE: &str = "state.json";
const UPDATE_LOCK: &str = "update.lock";
const IN_USE: &str = ".in-use";
const VERSIONS: &str = "versions";

/// The tool store, mounted read-only into containers.
pub fn dir() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
    base.join("hannibal").join("tools")
}

/// The C library of a Linux image; tools ship a build for each.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Libc {
    /// glibc (Debian, Ubuntu, Fedora, ...).
    Gnu,
    /// musl (Alpine).
    Musl,
}

impl Libc {
    pub const ALL: [Libc; 2] = [Libc::Gnu, Libc::Musl];

    /// `"gnu"` or `"musl"`.
    pub fn as_str(self) -> &'static str {
        match self {
            Libc::Gnu => "gnu",
            Libc::Musl => "musl",
        }
    }

    /// Runs a throwaway container from `image` (imported from `image_tar` if needed) to find
    /// its C library. Images are x86-64; one with `/lib/ld-musl-x86_64.so.1` is musl.
    pub fn detect(image: &str, image_tar: Option<&Path>) -> Result<Libc> {
        let mut sandbox = Sandbox::new(image);
        if let Some(tar) = image_tar {
            sandbox = sandbox.image_tar(tar);
        }
        let out = sandbox.run("if [ -e /lib/ld-musl-x86_64.so.1 ]; then echo musl; else echo gnu; fi")?;
        let stdout = String::from_utf8_lossy(&out.stdout);
        match (out.exit_code, stdout.trim().parse()) {
            (0, Ok(libc)) => Ok(libc),
            _ => Err(Error::Tool(format!(
                "couldn't find the C library of {image} (exit code {}): {}{}",
                out.exit_code,
                stdout.trim(),
                String::from_utf8_lossy(&out.stderr).trim()
            ))),
        }
    }
}

impl std::fmt::Display for Libc {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for Libc {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self> {
        match s {
            "gnu" => Ok(Libc::Gnu),
            "musl" => Ok(Libc::Musl),
            other => Err(Error::Tool(format!("unknown C library {other:?} (expected gnu or musl)"))),
        }
    }
}

/// A file of a tool version: downloaded from `url` to `path` (relative, `/`-separated) in
/// the version's folder and checked against `size` and `sha256` when given.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolFile {
    pub path: String,
    pub url: String,
    /// Lowercase or uppercase hex.
    pub sha256: Option<String>,
    pub size: Option<u64>,
}

/// Where a tool comes from. Implemented by the app; [`get_text`] fetches metadata.
pub trait ToolSource: Send + Sync + 'static {
    /// The version to run when none is pinned (e.g. the latest release). Called on every
    /// [`Tool::ensure`], so keep it to one quick request.
    fn latest_version(&self) -> Result<String, BoxError>;

    /// The files of `version` for `libc`.
    fn files(&self, version: &str, libc: Libc) -> Result<Vec<ToolFile>, BoxError>;
}

/// Download progress of a blocking install, see [`Tool::on_progress`].
#[derive(Debug, Clone, Copy)]
pub struct Progress<'a> {
    pub version: &'a str,
    pub libc: Libc,
    pub downloaded: u64,
    /// Total size, when the source gives every file's size.
    pub total: Option<u64>,
}

type ProgressFn = dyn Fn(&Progress) + Send + Sync;

/// A tool hannibal keeps installed and up to date on the host, for [`Sandbox::tool`].
///
/// ```no_run
/// use hannibal::tools::{Libc, Tool};
/// # use hannibal::tools::{BoxError, ToolFile, ToolSource};
/// # struct MySource;
/// # impl ToolSource for MySource {
/// #     fn latest_version(&self) -> Result<String, BoxError> { todo!() }
/// #     fn files(&self, _: &str, _: Libc) -> Result<Vec<ToolFile>, BoxError> { todo!() }
/// # }
///
/// let tool = Tool::new("my-agent", MySource).env("MY_AGENT_NO_UPDATE", "1");
/// let installed = tool.ensure(Libc::Gnu)?; // first run: downloads; later: instant
/// hannibal::Sandbox::new("my-image:1").tool(&installed).run_interactive(&["my-agent"])?;
/// # Ok::<_, hannibal::Error>(())
/// ```
#[derive(Clone)]
pub struct Tool {
    name: String,
    source: Arc<dyn ToolSource>,
    bin_dir: String,
    env: Vec<(String, String)>,
    pin: Option<String>,
    store: PathBuf,
    progress: Option<Arc<ProgressFn>>,
}

impl std::fmt::Debug for Tool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Tool")
            .field("name", &self.name)
            .field("bin_dir", &self.bin_dir)
            .field("env", &self.env)
            .field("pin", &self.pin)
            .field("store", &self.store)
            .finish_non_exhaustive()
    }
}

/// What [`Tool::ensure`] did about updates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateStatus {
    /// The installed version is the latest.
    UpToDate,
    /// Nothing was installed, so the latest version was installed now.
    Installed,
    /// A version is pinned; no update check.
    Pinned,
    /// A newer version is downloading in the background, used from the next run on (see
    /// [`InstalledTool::finish`]).
    Downloading(String),
    /// Another process is installing or updating the tool.
    Busy,
    /// Checking for a newer version failed (e.g. offline); the installed version is used.
    CheckFailed(String),
}

impl Tool {
    /// A tool named `name` (`[a-z0-9._-]`, its folder in the store) from `source`.
    pub fn new(name: impl Into<String>, source: impl ToolSource) -> Self {
        Self {
            name: name.into(),
            source: Arc::new(source),
            bin_dir: String::new(),
            env: Vec::new(),
            pin: None,
            store: dir(),
            progress: None,
        }
    }

    /// The folder in a version (relative, `/`-separated) put on `PATH`; default: the
    /// version's top folder.
    pub fn bin_dir(mut self, rel: impl Into<String>) -> Self {
        self.bin_dir = rel.into();
        self
    }

    /// Sets environment variable `key` in containers running the tool (e.g. to turn off
    /// the tool's own updater: the host updates it).
    pub fn env(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.env.push((key.into(), value.into()));
        self
    }

    /// Uses `version` instead of the latest (no update check); `None` follows the latest.
    pub fn pin(mut self, version: Option<String>) -> Self {
        self.pin = version.filter(|v| !v.trim().is_empty()).map(|v| v.trim().to_string());
        self
    }

    /// Calls `progress` while a blocking install ([`ensure`](Self::ensure) with nothing
    /// usable installed) downloads. Background updates report nothing until
    /// [`InstalledTool::finish`].
    pub fn on_progress(mut self, progress: impl Fn(&Progress) + Send + Sync + 'static) -> Self {
        self.progress = Some(Arc::new(progress));
        self
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    /// The version runs use now (not counting a pin), if any is installed.
    pub fn current_version(&self) -> Result<Option<String>> {
        Ok(self.state()?.current)
    }

    /// Makes the tool ready for a container with `libc` and returns it, for
    /// [`Sandbox::tool`]:
    ///
    /// - a pinned version is installed if needed;
    /// - with nothing installed, the latest version is installed (blocking);
    /// - otherwise the installed version is returned right away, after a quick check for
    ///   a newer one, which then downloads in the background for the next run.
    ///
    /// Keep the result alive while the container runs: it marks the version in use so a
    /// concurrent update doesn't remove it.
    pub fn ensure(&self, libc: Libc) -> Result<InstalledTool> {
        let dir = self.dir()?;
        fs::create_dir_all(dir.join(VERSIONS)).map_err(|e| Error::io(format!("creating {}", dir.display()), e))?;

        if let Some(pin) = &self.pin {
            check_version(pin)?;
            if !self.is_installed(pin, libc) {
                let _lock = self.lock_update(true)?;
                if !self.is_installed(pin, libc) {
                    self.install(pin, libc, true)?;
                }
            }
            return self.installed(pin, libc, UpdateStatus::Pinned, None);
        }

        let current = self.state()?.current.filter(|v| self.is_installed(v, libc));
        let current = match current {
            Some(version) => version,
            None => {
                let _lock = self.lock_update(true)?;
                match self.state()?.current {
                    Some(version) if self.is_installed(&version, libc) => version,
                    Some(version) => {
                        self.install(&version, libc, true)?;
                        version
                    }
                    None => {
                        let version = self.source.latest_version().map_err(|e| self.error("finding the latest version", e))?;
                        check_version(&version)?;
                        self.install(&version, libc, true)?;
                        self.write_state(&State { current: Some(version.clone()), previous: None })?;
                        return self.installed(&version, libc, UpdateStatus::Installed, None);
                    }
                }
            }
        };

        let latest = self.source.latest_version().map_err(|e| e.to_string()).and_then(|v| {
            check_version(&v).map_err(|e| e.to_string())?;
            Ok(v)
        });
        let (status, background) = match latest {
            Err(e) => (UpdateStatus::CheckFailed(e), None),
            Ok(latest) if latest == current => (UpdateStatus::UpToDate, None),
            Ok(latest) => match self.lock_update(false)? {
                None => (UpdateStatus::Busy, None),
                Some(lock) => {
                    let (tx, rx) = mpsc::channel();
                    let tool = self.clone();
                    let (from, to) = (current.clone(), latest.clone());
                    std::thread::spawn(move || {
                        let _lock = lock;
                        let _ = tx.send(tool.update(&from, &to));
                    });
                    (UpdateStatus::Downloading(latest), Some(rx))
                }
            },
        };
        self.installed(&current, libc, status, background)
    }

    fn dir(&self) -> Result<PathBuf> {
        let valid = !self.name.is_empty()
            && self.name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"._-".contains(&b))
            && !self.name.starts_with('.');
        if !valid {
            return Err(Error::Tool(format!("invalid tool name {:?}: use [a-z0-9._-]", self.name)));
        }
        Ok(self.store.join(&self.name))
    }

    fn version_dir(&self, version: &str) -> PathBuf {
        self.store.join(&self.name).join(VERSIONS).join(version)
    }

    fn is_installed(&self, version: &str, libc: Libc) -> bool {
        self.version_dir(version).join(libc.as_str()).is_dir()
    }

    fn error(&self, what: &str, e: impl std::fmt::Display) -> Error {
        Error::Tool(format!("{}: {what}: {e}", self.name))
    }

    /// Takes the update lock: waits for it when `wait`, otherwise `None` if it's held.
    fn lock_update(&self, wait: bool) -> Result<Option<File>> {
        let path = self.dir()?.join(UPDATE_LOCK);
        let file = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
            .map_err(|e| Error::io(format!("opening {}", path.display()), e))?;
        if wait {
            file.lock().map_err(|e| Error::io(format!("locking {}", path.display()), e))?;
            return Ok(Some(file));
        }
        match file.try_lock() {
            Ok(()) => Ok(Some(file)),
            Err(fs::TryLockError::WouldBlock) => Ok(None),
            Err(fs::TryLockError::Error(e)) => Err(Error::io(format!("locking {}", path.display()), e)),
        }
    }

    fn installed(
        &self,
        version: &str,
        libc: Libc,
        update: UpdateStatus,
        background: Option<mpsc::Receiver<Result<String>>>,
    ) -> Result<InstalledTool> {
        let path = self.version_dir(version).join(IN_USE);
        let in_use = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
            .map_err(|e| Error::io(format!("opening {}", path.display()), e))?;
        in_use.lock_shared().map_err(|e| Error::io(format!("locking {}", path.display()), e))?;
        let mut bin = self.version_dir(version).join(libc.as_str());
        for part in self.bin_dir.split(['/', '\\']).filter(|p| !p.is_empty() && *p != ".") {
            if part == ".." {
                return Err(Error::Tool(format!("{}: bin_dir {:?} leaves the version folder", self.name, self.bin_dir)));
            }
            bin.push(part);
        }
        Ok(InstalledTool {
            name: self.name.clone(),
            version: version.to_string(),
            libc,
            store: self.store.clone(),
            bin,
            env: self.env.clone(),
            update,
            background,
            _in_use: in_use,
        })
    }

    /// Downloads `version` for `libc` into `<version>\<libc>.partial` and renames it to
    /// `<version>\<libc>` once every file is verified. Call with the update lock held.
    fn install(&self, version: &str, libc: Libc, report: bool) -> Result<()> {
        let files = self.source.files(version, libc).map_err(|e| self.error(&format!("listing {version} files"), e))?;
        if files.is_empty() {
            return Err(self.error(&format!("installing {version}"), "the source lists no files"));
        }
        let target = self.version_dir(version).join(libc.as_str());
        let partial = self.version_dir(version).join(format!("{libc}.partial"));
        let total = files.iter().map(|f| f.size).sum::<Option<u64>>();
        let agent = agent(None);
        let mut done = 0;
        for file in &files {
            let mut dest = partial.clone();
            for part in relative(&file.path).map_err(|e| self.error(&format!("installing {version}"), e))? {
                dest.push(part);
            }
            if let Some(parent) = dest.parent() {
                fs::create_dir_all(parent).map_err(|e| Error::io(format!("creating {}", parent.display()), e))?;
            }
            let progress = |downloaded: u64| {
                if let (true, Some(progress)) = (report, &self.progress) {
                    progress(&Progress { version, libc, downloaded: done + downloaded, total });
                }
            };
            download(&agent, file, &dest, progress).map_err(|e| self.error(&format!("downloading {}", file.url), e))?;
            done += fs::metadata(&dest).map(|m| m.len()).unwrap_or(0);
        }
        fs::rename(&partial, &target).map_err(|e| Error::io(format!("renaming {} to {}", partial.display(), target.display()), e))
    }

    /// Installs `to` for every C library `from` has, makes it current and removes old
    /// versions. Runs in the background with the update lock held.
    fn update(&self, from: &str, to: &str) -> Result<String> {
        for libc in Libc::ALL {
            if self.is_installed(from, libc) && !self.is_installed(to, libc) {
                self.install(to, libc, false)?;
            }
        }
        let state = State { current: Some(to.to_string()), previous: Some(from.to_string()) };
        self.write_state(&state)?;
        self.collect_garbage(&state);
        Ok(to.to_string())
    }

    /// Removes versions other than the current and previous one that no run uses. Failures
    /// (e.g. a file still open in a container) are ignored; it's retried after the next update.
    fn collect_garbage(&self, state: &State) {
        let Ok(entries) = fs::read_dir(self.store.join(&self.name).join(VERSIONS)) else { return };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if state.current.as_deref() == Some(&name) || state.previous.as_deref() == Some(&name) {
                continue;
            }
            let dir = entry.path();
            let in_use = File::options().read(true).write(true).create(true).truncate(false).open(dir.join(IN_USE));
            let Ok(in_use) = in_use else { continue };
            if in_use.try_lock().is_err() {
                continue;
            }
            let Ok(children) = fs::read_dir(&dir) else { continue };
            for child in children.flatten() {
                if child.file_name() == IN_USE {
                    continue;
                }
                // Rename first: it fails while a file inside is open, which leaves the
                // folder whole instead of half deleted.
                let path = child.path();
                let doomed = dir.join(format!("{}.deleting", child.file_name().to_string_lossy()));
                if path == doomed || fs::rename(&path, &doomed).is_ok() {
                    let _ = fs::remove_dir_all(&doomed).or_else(|_| fs::remove_file(&doomed));
                }
            }
            drop(in_use);
            let _ = fs::remove_file(dir.join(IN_USE));
            let _ = fs::remove_dir(&dir);
        }
    }

    fn state(&self) -> Result<State> {
        let path = self.dir()?.join(STATE);
        let text = match fs::read_to_string(&path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(State::default()),
            Err(e) => return Err(Error::io(format!("reading {}", path.display()), e)),
        };
        let value: serde_json::Value = serde_json::from_str(&text).unwrap_or_default();
        let field = |key: &str| value.get(key).and_then(|v| v.as_str()).filter(|v| check_version(v).is_ok()).map(str::to_string);
        Ok(State { current: field("current"), previous: field("previous") })
    }

    fn write_state(&self, state: &State) -> Result<()> {
        let path = self.dir()?.join(STATE);
        let tmp = path.with_extension(format!("{}.tmp", std::process::id()));
        let text = serde_json::json!({ "current": state.current, "previous": state.previous }).to_string();
        fs::write(&tmp, text).map_err(|e| Error::io(format!("writing {}", tmp.display()), e))?;
        fs::rename(&tmp, &path).map_err(|e| Error::io(format!("writing {}", path.display()), e))
    }
}

#[derive(Debug, Default)]
struct State {
    current: Option<String>,
    previous: Option<String>,
}

/// A tool version ready to run, from [`Tool::ensure`]; inject it with [`Sandbox::tool`].
///
/// While it exists the version is marked in use, so keep it until the container exits.
#[derive(Debug)]
pub struct InstalledTool {
    name: String,
    version: String,
    libc: Libc,
    store: PathBuf,
    bin: PathBuf,
    env: Vec<(String, String)>,
    update: UpdateStatus,
    background: Option<mpsc::Receiver<Result<String>>>,
    _in_use: File,
}

impl InstalledTool {
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The version runs with this use.
    pub fn version(&self) -> &str {
        &self.version
    }

    pub fn libc(&self) -> Libc {
        self.libc
    }

    pub fn update(&self) -> &UpdateStatus {
        &self.update
    }

    /// Waits up to `wait` for the background update ([`UpdateStatus::Downloading`]) and
    /// returns its result: the new current version, or why it failed. `None` when there is
    /// no update or it is still running (then it continues until the process exits, and a
    /// later run resumes the download).
    pub fn finish(&mut self, wait: Duration) -> Option<Result<String>> {
        let rx = self.background.take()?;
        match rx.recv_timeout(wait) {
            Ok(result) => Some(result),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                self.background = Some(rx);
                None
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                Some(Err(Error::Tool(format!("{}: the background update stopped unexpectedly", self.name))))
            }
        }
    }

    pub(crate) fn store(&self) -> &Path {
        &self.store
    }

    pub(crate) fn bin(&self) -> &Path {
        &self.bin
    }

    pub(crate) fn env(&self) -> &[(String, String)] {
        &self.env
    }
}

/// GETs `url` as text, for [`ToolSource`] implementations. Uses the Windows certificate
/// store (so it works behind TLS-inspecting proxies) and `HTTPS_PROXY`/`ALL_PROXY`, and
/// gives up after 10 seconds.
pub fn get_text(url: &str) -> Result<String, BoxError> {
    Ok(agent(Some(Duration::from_secs(10))).get(url).call()?.into_body().read_to_string()?)
}

pub(crate) fn agent(timeout: Option<Duration>) -> ureq::Agent {
    let tls = ureq::tls::TlsConfig::builder()
        .provider(ureq::tls::TlsProvider::NativeTls)
        .root_certs(ureq::tls::RootCerts::PlatformVerifier)
        .build();
    let config = ureq::Agent::config_builder()
        .tls_config(tls)
        .timeout_connect(Some(Duration::from_secs(15)))
        .timeout_global(timeout)
        .build();
    ureq::Agent::new_with_config(config)
}

/// Downloads `file` to `dest`, resuming a partial download when the size is known, and
/// verifies it. A file that fails verification is deleted.
fn download(agent: &ureq::Agent, file: &ToolFile, dest: &Path, progress: impl Fn(u64)) -> Result<(), BoxError> {
    let mut have = fs::metadata(dest).map(|m| m.len()).unwrap_or(0);
    if let Some(size) = file.size {
        if have == size && verify(file, dest).is_ok() {
            progress(have);
            return Ok(());
        }
        if have >= size {
            have = 0;
        }
    } else {
        have = 0;
    }
    let mut request = agent.get(&file.url);
    if have > 0 {
        request = request.header("Range", format!("bytes={have}-"));
    }
    let response = request.call()?;
    let append = have > 0 && response.status() == 206;
    if !append {
        have = 0;
    }
    let mut out = File::options().create(true).write(true).append(append).truncate(!append).open(dest)?;
    let mut body = response.into_body().into_reader();
    let mut buf = vec![0; 1 << 20];
    loop {
        let n = body.read(&mut buf)?;
        if n == 0 {
            break;
        }
        out.write_all(&buf[..n])?;
        have += n as u64;
        progress(have);
    }
    out.flush()?;
    drop(out);
    verify(file, dest).inspect_err(|_| {
        let _ = fs::remove_file(dest);
    })
}

fn verify(file: &ToolFile, path: &Path) -> Result<(), BoxError> {
    let len = fs::metadata(path)?.len();
    if let Some(size) = file.size.filter(|&size| size != len) {
        return Err(format!("expected {size} bytes, got {len}").into());
    }
    if let Some(expected) = &file.sha256 {
        let mut hasher = Sha256::new();
        let mut input = File::open(path)?;
        let mut buf = vec![0; 1 << 20];
        loop {
            let n = input.read(&mut buf)?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
        }
        let actual: String = hasher.finalize().iter().map(|b| format!("{b:02x}")).collect();
        if !actual.eq_ignore_ascii_case(expected.trim()) {
            return Err(format!("SHA-256 mismatch: expected {expected}, got {actual}").into());
        }
    }
    Ok(())
}

/// Versions are folder names: `[A-Za-z0-9._+-]`, not starting with a dot.
fn check_version(version: &str) -> Result<()> {
    let valid = !version.is_empty()
        && !version.starts_with('.')
        && version.bytes().all(|b| b.is_ascii_alphanumeric() || b"._+-".contains(&b));
    if valid {
        Ok(())
    } else {
        Err(Error::Tool(format!("invalid version {version:?}")))
    }
}

/// The parts of a relative file path, rejecting absolute paths and `..`.
fn relative(path: &str) -> Result<Vec<&str>, String> {
    let parts: Vec<&str> = path.split(['/', '\\']).filter(|p| !p.is_empty() && *p != ".").collect();
    let absolute = path.starts_with(['/', '\\']) || path.as_bytes().get(1) == Some(&b':');
    if parts.is_empty() || absolute || parts.iter().any(|p| *p == ".." || p.ends_with(".partial") || p.ends_with(".deleting")) {
        return Err(format!("invalid file path {path:?}"));
    }
    Ok(parts)
}
