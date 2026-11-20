//! Agents: named, persistent containers for an agent app, each bound to a host folder.
//!
//! An app (e.g. `claude`) keeps its agents in an [`Agents`] collection. Agent `dev` of app
//! `claude` is the persistent container `claude-dev` (see [`Sandbox::name`]). It is
//! created in a folder, which it shares read-write on every run, and keeps everything
//! installed in it between runs. hannibal records each agent's image, folder and the
//! app's own labels (e.g. a base image or tool version) in
//! `%LOCALAPPDATA%\hannibal\agents\<app>\<name>.json`; MXC keeps the container itself.
//!
//! ```no_run
//! use hannibal::agents::{AgentSpec, Agents};
//!
//! let agents = Agents::new("my-app")?;
//! let cwd = std::env::current_dir().unwrap();
//! let agent = agents.create("dev", AgentSpec::new("my-agent:1.0", &cwd).label("version", "1.0"))?;
//! let code = agent.sandbox(&cwd)?.run_interactive(&["my-agent"])?;
//! drop(agent); // forgets the agent if its container was never created
//! # Ok::<_, hannibal::Error>(())
//! ```

use crate::{list_containers, paths, remove_container, Access, Container, Error, Result, Sandbox};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Runs an existing agent: `--agent <name>`.
pub const AGENT_FLAG: &str = "--agent";
/// Creates an agent in the current folder and runs it: `--new-agent <name>`.
pub const NEW_AGENT_FLAG: &str = "--new-agent";
/// Lists the agents: `--list-agents`.
pub const LIST_AGENTS_FLAG: &str = "--list-agents";
/// Deletes an agent: `--delete-agent <name>`.
pub const DELETE_AGENT_FLAG: &str = "--delete-agent";

/// WSLC container names are at most 63 characters.
const MAX_CONTAINER_NAME_LEN: usize = 63;
const MAX_APP_LEN: usize = 24;
const RECORD_VERSION: u32 = 1;

/// What [`Agents::create`] makes an agent from.
#[derive(Debug, Clone)]
pub struct AgentSpec {
    image: String,
    image_tar: Option<PathBuf>,
    folder: PathBuf,
    labels: BTreeMap<String, String>,
}

impl AgentSpec {
    /// An agent running `image`, working in host folder `folder`.
    pub fn new(image: impl Into<String>, folder: impl Into<PathBuf>) -> Self {
        Self { image: image.into(), image_tar: None, folder: folder.into(), labels: BTreeMap::new() }
    }

    /// The tar to import the image from (see [`Sandbox::image_tar`]).
    pub fn image_tar(mut self, tar: impl Into<PathBuf>) -> Self {
        self.image_tar = Some(tar.into());
        self
    }

    /// Records app-defined information about the agent, e.g. the base image it was built on.
    pub fn label(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.labels.insert(key.into(), value.into());
        self
    }
}

/// Whether an agent is in use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentStatus {
    /// A run is using it.
    Running,
    /// It has a container, which is stopped.
    Stopped,
    /// Its container doesn't exist (yet, or it was removed outside hannibal); the next run
    /// creates it.
    NoContainer,
}

impl std::fmt::Display for AgentStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            AgentStatus::Running => "running",
            AgentStatus::Stopped => "stopped",
            AgentStatus::NoContainer => "no container",
        })
    }
}

/// An agent, as listed by [`Agents::list`].
#[derive(Debug, Clone)]
pub struct AgentInfo {
    pub name: String,
    /// Its container's name.
    pub container: String,
    pub image: String,
    pub image_tar: Option<PathBuf>,
    /// The host folder it works in.
    pub folder: PathBuf,
    /// The labels the app gave it ([`AgentSpec::label`]).
    pub labels: BTreeMap<String, String>,
    pub status: AgentStatus,
    pub created_at: SystemTime,
    /// When a run last ended, if it ever ran.
    pub last_used_at: Option<SystemTime>,
    /// Disk space its container uses.
    pub disk_bytes: u64,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Record {
    version: u32,
    image: String,
    #[serde(default)]
    image_tar: Option<PathBuf>,
    folder: PathBuf,
    #[serde(default)]
    labels: BTreeMap<String, String>,
    created_at: u64,
}

/// The agents of one app.
#[derive(Debug, Clone)]
pub struct Agents {
    app: String,
    dir: PathBuf,
}

impl Agents {
    /// The agents of app `app` (1–24 characters from `[a-z0-9-]`, starting with a letter or
    /// digit). Its containers are named `<app>-<agent name>`.
    pub fn new(app: impl Into<String>) -> Result<Self> {
        let app = app.into();
        let ok = !app.is_empty()
            && app.len() <= MAX_APP_LEN
            && app.starts_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit())
            && app.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-');
        if !ok {
            return Err(Error::Config(format!(
                "invalid agent app name {app:?}: use 1-{MAX_APP_LEN} characters from a-z, 0-9 and '-'"
            )));
        }
        let base = std::env::var_os("LOCALAPPDATA").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
        let dir = base.join("hannibal").join("agents").join(&app);
        Ok(Self { app, dir })
    }

    /// The longest agent name this app can use.
    pub fn max_name_len(&self) -> usize {
        MAX_CONTAINER_NAME_LEN - self.app.len() - 1
    }

    /// Checks that `name` can name an agent: characters from `[a-z0-9_.-]`, starting with a
    /// letter or digit, at most [`max_name_len`](Self::max_name_len) long.
    pub fn validate_name(&self, name: &str) -> Result<()> {
        let max = self.max_name_len();
        let ok = !name.is_empty()
            && name.len() <= max
            && name.starts_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit())
            && name.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || "_.-".contains(c));
        if ok {
            Ok(())
        } else {
            Err(Error::Agent(format!(
                "invalid agent name {name:?}: use 1-{max} characters from a-z, 0-9, '_', '.' and '-', \
                 starting with a letter or digit"
            )))
        }
    }

    /// The container agent `name` runs in.
    pub fn container_name(&self, name: &str) -> String {
        format!("{}-{name}", self.app)
    }

    /// The app's agents, sorted by name.
    pub fn list(&self) -> Result<Vec<AgentInfo>> {
        let mut names: Vec<String> = match std::fs::read_dir(&self.dir) {
            Ok(entries) => entries
                .flatten()
                .filter_map(|e| e.file_name().to_str()?.strip_suffix(".json").map(str::to_string))
                .filter(|name| self.validate_name(name).is_ok())
                .collect(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(Error::io(format!("reading {}", self.dir.display()), e)),
        };
        names.sort();
        let containers = list_containers()?;
        let mut agents = Vec::new();
        for name in names {
            if let Some(record) = self.read_record(&name)? {
                agents.push(self.info(&name, record, &containers, false));
            }
        }
        Ok(agents)
    }

    /// Agent `name`, if it exists.
    pub fn get(&self, name: &str) -> Result<Option<AgentInfo>> {
        self.validate_name(name)?;
        match self.read_record(name)? {
            Some(record) => Ok(Some(self.info(name, record, &list_containers()?, false))),
            None => Ok(None),
        }
    }

    /// Creates agent `name` from `spec` and opens it. Its container is created by the first
    /// run of [`Agent::sandbox`]; if that never happens, dropping the [`Agent`] forgets it.
    pub fn create(&self, name: &str, spec: AgentSpec) -> Result<Agent> {
        self.validate_name(name)?;
        let lock = self.lock(name)?;
        let container = self.container_name(name);
        let containers = list_containers()?;
        if containers.iter().any(|c| c.name == container) {
            return Err(Error::Agent(match self.read_record(name)? {
                Some(_) => format!(
                    "agent '{name}' already exists; run it with {AGENT_FLAG} {name}, or delete it with {DELETE_AGENT_FLAG} {name}"
                ),
                None => format!(
                    "a container named '{container}' already exists, but it isn't an agent; delete it with {DELETE_AGENT_FLAG} {name}"
                ),
            }));
        }
        if spec.image.trim().is_empty() {
            return Err(Error::Config("an agent needs an image".into()));
        }
        let folder = PathBuf::from(paths::host_path(&spec.folder)?);
        if !folder.is_dir() {
            return Err(Error::Config(format!("agent folder {} is not an existing folder", folder.display())));
        }
        let image_tar = spec
            .image_tar
            .map(|tar| std::path::absolute(&tar).map_err(|e| Error::io(format!("resolving {}", tar.display()), e)))
            .transpose()?;
        let created_at = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
        let record =
            Record { version: RECORD_VERSION, image: spec.image, image_tar, folder, labels: spec.labels, created_at };
        self.write_record(name, &record)?;
        Ok(Agent { info: self.info(name, record, &containers, true), created: true, agents: self.clone(), _lock: lock })
    }

    /// Opens agent `name` to run it. Fails if it doesn't exist or is already running.
    pub fn open(&self, name: &str) -> Result<Agent> {
        self.validate_name(name)?;
        let lock = self.lock(name)?;
        let Some(record) = self.read_record(name)? else {
            return Err(Error::Agent(format!(
                "there is no agent '{name}'; create it in the current folder with {NEW_AGENT_FLAG} {name} (see {LIST_AGENTS_FLAG})"
            )));
        };
        let info = self.info(name, record, &list_containers()?, true);
        Ok(Agent { info, created: false, agents: self.clone(), _lock: lock })
    }

    /// Deletes agent `name`: its container, with everything installed in it, and its record.
    /// Its folder is not touched. Returns what was deleted.
    pub fn delete(&self, name: &str) -> Result<AgentInfo> {
        self.validate_name(name)?;
        let lock = self.lock(name).map_err(|e| match e {
            Error::Agent(_) => Error::Agent(format!("agent '{name}' is running; exit it first")),
            e => e,
        })?;
        let containers = list_containers()?;
        let container = self.container_name(name);
        let has_container = containers.iter().any(|c| c.name == container);
        let info = match self.read_record(name)? {
            Some(record) => self.info(name, record, &containers, true),
            None if has_container => AgentInfo {
                name: name.to_string(),
                container: container.clone(),
                image: String::new(),
                image_tar: None,
                folder: PathBuf::new(),
                labels: BTreeMap::new(),
                status: AgentStatus::Stopped,
                created_at: UNIX_EPOCH,
                last_used_at: None,
                disk_bytes: 0,
            },
            None => return Err(Error::Agent(format!("there is no agent '{name}' (see {LIST_AGENTS_FLAG})"))),
        };
        if has_container {
            remove_container(&container)?;
        }
        remove_file(&self.record_path(name))?;
        drop(lock);
        Ok(info)
    }

    /// The agents as a text table (one line per agent, with a header), or `None` when there
    /// are none. `label_columns` adds a column per `(header, label key)` after the status.
    pub fn table(&self, label_columns: &[(&str, &str)]) -> Result<Option<String>> {
        let agents = self.list()?;
        if agents.is_empty() {
            return Ok(None);
        }
        let now = SystemTime::now();
        let mut header = vec!["AGENT", "STATUS"];
        header.extend(label_columns.iter().map(|(h, _)| *h));
        header.extend(["FOLDER", "CREATED", "LAST USED", "SIZE"]);
        let mut rows = vec![header.into_iter().map(String::from).collect::<Vec<_>>()];
        for agent in &agents {
            let mut row = vec![agent.name.clone(), agent.status.to_string()];
            row.extend(
                label_columns.iter().map(|(_, key)| agent.labels.get(*key).cloned().unwrap_or_else(|| "?".into())),
            );
            row.extend([
                agent.folder.display().to_string(),
                ago(now, agent.created_at),
                agent.last_used_at.map_or_else(|| "never".into(), |t| ago(now, t)),
                size(agent.disk_bytes),
            ]);
            rows.push(row);
        }
        let widths: Vec<usize> =
            (0..rows[0].len()).map(|i| rows.iter().map(|r| r[i].chars().count()).max().unwrap_or(0)).collect();
        let mut table = String::new();
        for row in &rows {
            let cells: Vec<String> = row.iter().zip(&widths).map(|(cell, w)| format!("{cell:<w$}")).collect();
            table.push_str(cells.join("  ").trim_end());
            table.push('\n');
        }
        Ok(Some(table))
    }

    /// `locked`: this process holds the agent's lock, so it isn't running elsewhere.
    fn info(&self, name: &str, record: Record, containers: &[Container], locked: bool) -> AgentInfo {
        let container_name = self.container_name(name);
        let container = containers.iter().find(|c| c.name == container_name);
        let status = match container {
            _ if !locked && self.is_running(name) => AgentStatus::Running,
            Some(_) => AgentStatus::Stopped,
            None => AgentStatus::NoContainer,
        };
        AgentInfo {
            name: name.to_string(),
            container: container_name,
            image: record.image,
            image_tar: record.image_tar,
            folder: record.folder,
            labels: record.labels,
            status,
            created_at: container.map_or(UNIX_EPOCH + Duration::from_secs(record.created_at), |c| c.created_at),
            // MXC sets last-used to the creation time until a run ends.
            last_used_at: container.map(|c| c.last_used_at).filter(|t| Some(*t) != container.map(|c| c.created_at)),
            disk_bytes: container.map_or(0, |c| dir_size(Path::new(&c.storage_path))),
        }
    }

    fn record_path(&self, name: &str) -> PathBuf {
        self.dir.join(format!("{name}.json"))
    }

    fn lock_path(&self, name: &str) -> PathBuf {
        self.dir.join(format!("{name}.lock"))
    }

    fn read_record(&self, name: &str) -> Result<Option<Record>> {
        let path = self.record_path(name);
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(Error::io(format!("reading {}", path.display()), e)),
        };
        serde_json::from_str(&text)
            .map(Some)
            .map_err(|e| Error::Agent(format!("agent record {} is invalid: {e}", path.display())))
    }

    fn write_record(&self, name: &str, record: &Record) -> Result<()> {
        self.create_dir()?;
        let path = self.record_path(name);
        let text = serde_json::to_string_pretty(record).expect("agent records serialize") + "\n";
        std::fs::write(&path, text).map_err(|e| Error::io(format!("writing {}", path.display()), e))
    }

    fn create_dir(&self) -> Result<()> {
        std::fs::create_dir_all(&self.dir).map_err(|e| Error::io(format!("creating {}", self.dir.display()), e))
    }

    /// Marks agent `name` as running until the returned file is dropped.
    fn lock(&self, name: &str) -> Result<Lock> {
        self.create_dir()?;
        let path = self.lock_path(name);
        let file = File::create(&path).map_err(|e| Error::io(format!("creating {}", path.display()), e))?;
        match file.try_lock() {
            Ok(()) => Ok(Lock { file: Some(file), path, record: self.record_path(name) }),
            Err(std::fs::TryLockError::WouldBlock) => Err(Error::Agent(format!("agent '{name}' is already running"))),
            Err(std::fs::TryLockError::Error(e)) => Err(Error::io(format!("locking {}", path.display()), e)),
        }
    }

    fn is_running(&self, name: &str) -> bool {
        let Ok(file) = std::fs::OpenOptions::new().write(true).open(self.lock_path(name)) else {
            return false;
        };
        matches!(file.try_lock(), Err(std::fs::TryLockError::WouldBlock))
    }
}

/// An agent opened to run, by [`Agents::create`] or [`Agents::open`]. It shows as running
/// until dropped, and no other run can open it meanwhile.
#[derive(Debug)]
pub struct Agent {
    info: AgentInfo,
    created: bool,
    agents: Agents,
    _lock: Lock,
}

impl Agent {
    pub fn info(&self) -> &AgentInfo {
        &self.info
    }

    pub fn name(&self) -> &str {
        &self.info.name
    }

    /// Whether the agent has no container yet, so the next run creates it from its image.
    pub fn is_new(&self) -> bool {
        self.info.status == AgentStatus::NoContainer
    }

    /// Where a run started from host directory `cwd` begins: `cwd` when it is inside the
    /// agent's folder, otherwise the agent's folder (its shares can't change).
    pub fn start_dir(&self, cwd: &Path) -> Result<PathBuf> {
        Ok(start_dir(&self.info.folder, &PathBuf::from(paths::host_path(cwd)?)))
    }

    /// A sandbox that runs in the agent's container, sharing its folder read-write and
    /// starting in [`start_dir`](Self::start_dir)`(cwd)`. Add the app's own shares and
    /// environment; they must be the same on every run (see [`Sandbox::name`]).
    pub fn sandbox(&self, cwd: &Path) -> Result<Sandbox> {
        let mut sandbox = Sandbox::new(&self.info.image).name(&self.info.container);
        if let Some(tar) = self.info.image_tar.as_ref().filter(|tar| tar.is_file()) {
            sandbox = sandbox.image_tar(tar);
        }
        Ok(sandbox.share(&self.info.folder, Access::ReadWrite).working_dir(self.start_dir(cwd)?))
    }
}

/// An agent's lock file, held while the agent is open. It's removed on release when the
/// agent has no record (it doesn't exist, was deleted or was forgotten).
#[derive(Debug)]
struct Lock {
    file: Option<File>,
    path: PathBuf,
    record: PathBuf,
}

impl Drop for Lock {
    fn drop(&mut self) {
        drop(self.file.take());
        if !self.record.exists() {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

impl Drop for Agent {
    fn drop(&mut self) {
        // A new agent whose container was never created (the run failed early) is forgotten.
        if self.created
            && list_containers().is_ok_and(|containers| containers.iter().all(|c| c.name != self.info.container))
        {
            let _ = std::fs::remove_file(self.agents.record_path(&self.info.name));
        }
    }
}

/// What the agent flags on a command line ask for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentCommand {
    /// `--new-agent <name>`: create an agent in the current folder and run it.
    New(String),
    /// `--agent <name>`: run an existing agent.
    Run(String),
    /// `--list-agents`.
    List,
    /// `--delete-agent <name>`.
    Delete(String),
}

/// Removes the agent flags ([`AGENT_FLAG`], [`NEW_AGENT_FLAG`], [`LIST_AGENTS_FLAG`],
/// [`DELETE_AGENT_FLAG`]) from `args`, up to a `--`, and returns what they ask for. Values
/// can be given as `--flag value` or `--flag=value`. At most one agent flag is allowed.
/// Names are not checked here; [`Agents`] checks them.
pub fn take_agent_args(args: &mut Vec<String>) -> Result<Option<AgentCommand>> {
    let mut command = None;
    let mut rest = Vec::with_capacity(args.len());
    let mut iter = std::mem::take(args).into_iter();
    while let Some(arg) = iter.next() {
        if arg == "--" {
            rest.push(arg);
            rest.extend(iter.by_ref());
            break;
        }
        let (flag, inline) = match arg.split_once('=') {
            Some((flag, value)) => (flag, Some(value.to_string())),
            None => (arg.as_str(), None),
        };
        let found = match flag {
            AGENT_FLAG | NEW_AGENT_FLAG | DELETE_AGENT_FLAG => {
                let name = match inline {
                    Some(value) => value,
                    None => iter.next().ok_or_else(|| Error::Agent(format!("{flag} needs an agent name")))?,
                };
                match flag {
                    AGENT_FLAG => AgentCommand::Run(name),
                    NEW_AGENT_FLAG => AgentCommand::New(name),
                    _ => AgentCommand::Delete(name),
                }
            }
            LIST_AGENTS_FLAG if inline.is_none() => AgentCommand::List,
            _ => {
                rest.push(arg);
                continue;
            }
        };
        if command.replace(found).is_some() {
            return Err(Error::Agent(format!(
                "give only one of {AGENT_FLAG}, {NEW_AGENT_FLAG}, {LIST_AGENTS_FLAG} and {DELETE_AGENT_FLAG}"
            )));
        }
    }
    *args = rest;
    Ok(command)
}

fn start_dir(folder: &Path, cwd: &Path) -> PathBuf {
    if cwd.starts_with(folder) {
        cwd.to_path_buf()
    } else {
        folder.to_path_buf()
    }
}

fn remove_file(path: &Path) -> Result<()> {
    match std::fs::remove_file(path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(Error::io(format!("deleting {}", path.display()), e)),
        _ => Ok(()),
    }
}

/// "5 minutes ago"-style age of `time`.
fn ago(now: SystemTime, time: SystemTime) -> String {
    let secs = now.duration_since(time).map_or(0, |d| d.as_secs());
    let (n, unit) = match secs {
        0..60 => return "just now".to_string(),
        60..3600 => (secs / 60, "minute"),
        3600..86_400 => (secs / 3600, "hour"),
        _ => (secs / 86_400, "day"),
    };
    format!("{n} {unit}{} ago", if n == 1 { "" } else { "s" })
}

fn size(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["B", "KB", "MB", "GB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

fn dir_size(dir: &Path) -> u64 {
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| match entry.metadata() {
            Ok(m) if m.is_dir() => dir_size(&entry.path()),
            Ok(m) => m.len(),
            Err(_) => 0,
        })
        .sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn take(args: &[&str]) -> Result<(Option<AgentCommand>, Vec<String>)> {
        let mut args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
        let command = take_agent_args(&mut args)?;
        Ok((command, args))
    }

    #[test]
    fn agent_flags_are_taken_out_of_the_arguments() {
        assert_eq!(
            take(&["--agent", "dev", "-p", "hi"]).unwrap(),
            (Some(AgentCommand::Run("dev".into())), vec!["-p".into(), "hi".into()])
        );
        assert_eq!(
            take(&["-x", "--new-agent=dev"]).unwrap(),
            (Some(AgentCommand::New("dev".into())), vec!["-x".into()])
        );
        assert_eq!(take(&["--list-agents"]).unwrap().0, Some(AgentCommand::List));
        assert_eq!(take(&["--delete-agent", "dev"]).unwrap().0, Some(AgentCommand::Delete("dev".into())));
        assert_eq!(take(&["--", "--agent", "dev"]).unwrap(), (None, vec!["--".into(), "--agent".into(), "dev".into()]));
        assert!(take(&["--agent"]).is_err());
        assert!(take(&["--agent", "a", "--list-agents"]).is_err());
    }

    #[test]
    fn agent_names_must_make_valid_container_names() {
        let agents = Agents::new("claude").unwrap();
        let max = agents.max_name_len();
        assert_eq!(max, 56);
        for ok in ["dev", "a", "my-agent_2.0", &"a".repeat(max)] {
            assert!(agents.validate_name(ok).is_ok(), "{ok}");
        }
        for bad in ["", "Dev", "-dev", ".dev", "my agent", "dev/x", "..", &"a".repeat(max + 1)] {
            assert!(agents.validate_name(bad).is_err(), "{bad}");
        }
        assert!(Agents::new("Claude").is_err());
        assert!(Agents::new("").is_err());
    }

    #[test]
    fn agents_start_in_the_current_folder_only_inside_their_own() {
        let folder = Path::new(r"C:\src\app");
        assert_eq!(start_dir(folder, Path::new(r"C:\src\app\sub")), Path::new(r"C:\src\app\sub"));
        assert_eq!(start_dir(folder, Path::new(r"C:\src\app")), folder);
        assert_eq!(start_dir(folder, Path::new(r"C:\src\app2")), folder);
        assert_eq!(start_dir(folder, Path::new(r"D:\other")), folder);
    }

    #[test]
    fn ages_and_sizes_read_naturally() {
        let now = SystemTime::now();
        assert_eq!(ago(now, now), "just now");
        assert_eq!(ago(now, now - Duration::from_secs(60)), "1 minute ago");
        assert_eq!(ago(now, now - Duration::from_secs(3 * 3600)), "3 hours ago");
        assert_eq!(ago(now, now - Duration::from_secs(2 * 86_400 + 5)), "2 days ago");
        assert_eq!(size(512), "512 B");
        assert_eq!(size(1536 * 1024 * 1024), "1.5 GB");
    }

    #[test]
    fn lock_files_are_removed_unless_the_agent_has_a_record() {
        let dir = std::env::temp_dir().join(format!("hannibal-lock-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let lock = |name: &str| Lock {
            file: Some(File::create(dir.join(format!("{name}.lock"))).unwrap()),
            path: dir.join(format!("{name}.lock")),
            record: dir.join(format!("{name}.json")),
        };
        std::fs::write(dir.join("kept.json"), "{}").unwrap();
        drop(lock("kept"));
        drop(lock("missing"));
        assert!(dir.join("kept.lock").exists());
        assert!(!dir.join("missing.lock").exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
