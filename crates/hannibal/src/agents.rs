//! Agent dev containers: long-lived containers for an agent app, each built from a
//! workspace's dev container definition (`devcontainer.json`).
//!
//! An app (e.g. `claude`) keeps its agent dev containers in an [`Agents`] collection.
//! [`Agents::up`] finds the workspace of the current folder and its definition (creating
//! one from the app's [template](Agents::template) if there's none), builds it, and
//! opens the workspace's agent dev container: agent `dev` of app `claude` runs in the
//! container `claude-dev`, created by its first run and kept (stopped) afterwards with
//! everything installed in it. When the definition changes, `up` shows what changed and
//! asks to recreate the container. hannibal records each agent's folder, definition and
//! built dev container in `%LOCALAPPDATA%\hannibal\agents\<app>\<name>.json`; MXC keeps
//! the container itself. [`AgentArgs`] gives every app the same command-line flags.
//!
//! ```no_run
//! use hannibal::agents::{AgentArgs, Agents};
//!
//! let agents = Agents::new("my-app")?.template(r#"{ "image": "mcr.microsoft.com/devcontainers/base:ubuntu" }"#);
//! let cwd = std::env::current_dir().unwrap();
//! let session = agents.up(&AgentArgs::default(), &cwd)?;
//! let code = session.sandbox(&cwd)?.run_interactive(&["bash"])?;
//! # Ok::<_, hannibal::Error>(())
//! ```

use crate::containers::{list_containers, remove_container, Container};
use crate::devcontainer::{self, BuildOptions, Config, DevContainer, Messages};
use crate::{paths, Error, Result, Sandbox};
use serde::{Deserialize, Serialize};
use std::fs::File;
use std::io::{BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Runs (or creates) a named agent dev container: `--agent <name>`.
pub const AGENT_FLAG: &str = "--agent";
/// Recreates the agent dev container: `--rebuild`.
pub const REBUILD_FLAG: &str = "--rebuild";
/// Uses another definition: `--config <file>`.
pub const CONFIG_FLAG: &str = "--config";
/// Runs in a fresh container that's deleted afterwards: `--temporary`.
pub const TEMPORARY_FLAG: &str = "--temporary";
/// Lists the agent dev containers: `--list-agents`.
pub const LIST_AGENTS_FLAG: &str = "--list-agents";
/// Deletes an agent dev container: `--delete-agent [name]`.
pub const DELETE_AGENT_FLAG: &str = "--delete-agent";

/// WSLC container names are at most 63 characters.
const MAX_CONTAINER_NAME_LEN: usize = 63;
const MAX_APP_LEN: usize = 24;
/// [`Agents::new_name`] keeps names short.
const MAX_SUGGESTED_NAME_LEN: usize = 20;
/// Version 1 records (before dev containers) have no dev container: they need a rebuild.
const RECORD_VERSION: u32 = 2;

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

/// An agent dev container, as listed by [`Agents::list`].
#[derive(Debug, Clone)]
pub struct AgentInfo {
    pub name: String,
    /// Its container's name.
    pub container: String,
    /// The workspace folder it works in.
    pub folder: PathBuf,
    /// Its definition, if it has been built.
    pub config: Option<PathBuf>,
    /// What its container was built from (`None` for agents made before dev containers).
    pub dev_container: Option<DevContainer>,
    pub status: AgentStatus,
    pub created_at: SystemTime,
    /// When a run last ended, if it ever ran.
    pub last_used_at: Option<SystemTime>,
    /// Disk space its container uses.
    pub disk_bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Record {
    version: u32,
    folder: PathBuf,
    #[serde(default)]
    config: Option<PathBuf>,
    created_at: u64,
    /// What the container was built from; absent in version 1 records.
    #[serde(default)]
    dev_container: Option<DevContainer>,
}

/// The agent dev containers of one app.
#[derive(Debug, Clone)]
pub struct Agents {
    app: String,
    dir: PathBuf,
    template: Option<String>,
    messages: Messages,
}

impl Agents {
    /// The agents of app `app` (1–24 characters from `[a-z0-9-]`, starting with a letter or
    /// digit). Its containers are named `<app>-<agent name>`, its images `<app>-devcontainer`.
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
        let dir = devcontainer::data_dir().join("agents").join(&app);
        let messages = Messages::new(|message| eprintln!("{message}"));
        Ok(Self { app, dir, template: None, messages })
    }

    /// The definition (JSON with comments) [`up`](Self::up) writes to
    /// `.devcontainer\devcontainer.json` in a workspace that has none. Without one, `up`
    /// fails in such a workspace.
    pub fn template(mut self, contents: impl Into<String>) -> Self {
        self.template = Some(contents.into());
        self
    }

    /// Where progress messages and warnings go (default: stderr). Progress bars for the
    /// slow steps (exporting and importing an image) are drawn on stderr directly, and only
    /// when it's a terminal.
    pub fn on_message(mut self, f: impl Fn(&str) + Send + Sync + 'static) -> Self {
        self.messages = Messages::new(f);
        self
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

    /// The agents working in workspace `folder` (not in a folder above or below it), most
    /// recently used first.
    pub fn in_folder(&self, folder: &Path) -> Result<Vec<AgentInfo>> {
        let folder = paths::host_path(folder)?;
        let mut agents: Vec<AgentInfo> = self
            .list()?
            .into_iter()
            .filter(|a| a.folder.to_string_lossy().eq_ignore_ascii_case(&folder))
            .collect();
        agents.sort_by_key(|a| std::cmp::Reverse(a.last_used_at.unwrap_or(a.created_at)));
        Ok(agents)
    }

    /// The agent of the workspace host directory `cwd` is in (the most recently used one, if
    /// it has several).
    pub fn workspace_agent(&self, cwd: &Path) -> Result<Option<AgentInfo>> {
        Ok(self.in_folder(&Config::workspace_folder(cwd)?)?.into_iter().next())
    }

    /// A short, unused agent name for an agent in `folder`: the folder's name made valid
    /// (`My Project` → `my-project`), with `-2`, `-3`, … appended if it's taken.
    pub fn new_name(&self, folder: &Path) -> Result<String> {
        let folder = PathBuf::from(paths::host_path(folder)?);
        let mut base = String::new();
        for c in folder.file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default().chars() {
            if c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '.' {
                base.push(c);
            } else if !base.is_empty() && !base.ends_with('-') {
                base.push('-');
            }
        }
        let base = base.trim_start_matches(['_', '.']);
        let mut base: String = base.chars().take(MAX_SUGGESTED_NAME_LEN.min(self.max_name_len() - 4)).collect();
        while base.ends_with(['-', '_', '.']) {
            base.pop();
        }
        if base.is_empty() {
            base = "agent".into();
        }
        let containers = list_containers()?;
        let taken = |name: &str| {
            self.record_path(name).exists() || containers.iter().any(|c| c.name == self.container_name(name))
        };
        let name = std::iter::once(base.clone())
            .chain((2..).map(|i| format!("{base}-{i}")))
            .find(|name| !taken(name))
            .expect("an unbounded range has a free name");
        Ok(name)
    }

    /// Opens the agent dev container `args` ask for, for a run started in host directory
    /// `cwd`, building its definition first:
    ///
    /// - The agent: [`--temporary`](TEMPORARY_FLAG) none (a fresh container), else
    ///   [`--agent NAME`](AGENT_FLAG) (created in `cwd`'s workspace if it doesn't exist),
    ///   else the first one of the workspace that isn't running, else a new one named by
    ///   [`new_name`](Self::new_name).
    /// - The definition: [`--config`](CONFIG_FLAG), else the agent's, else the workspace's,
    ///   else a new one from the [template](Self::template).
    ///
    /// If the definition changed since the container was created in ways that need a new
    /// container (mounts, image, features, create commands), it lists the changes and asks
    /// to recreate it. Anything installed outside the definition is lost then. Without a
    /// terminal to ask on, it warns and keeps the old container and definition.
    /// [`--rebuild`](REBUILD_FLAG) recreates it without asking, pulling the base image and
    /// features again.
    pub fn up(&self, args: &AgentArgs, cwd: &Path) -> Result<Session> {
        let cwd = PathBuf::from(paths::host_path(cwd)?);
        let config_arg = args
            .config
            .as_ref()
            .map(|c| std::path::absolute(cwd.join(c)).map_err(|e| Error::io(format!("resolving {}", c.display()), e)))
            .transpose()?;

        let mut opened = None;
        if !args.temporary {
            opened = Some(match &args.agent {
                Some(name) => {
                    self.validate_name(name)?;
                    let lock = self.lock(name)?;
                    (name.clone(), lock, self.read_record(name)?)
                }
                None => self.open_workspace_agent(&cwd)?,
            });
        }
        let record = opened.as_ref().and_then(|(_, _, record)| record.clone());
        let workspace = match &record {
            Some(record) => record.folder.clone(),
            None => Config::workspace_folder(&cwd)?,
        };

        let config_path = match config_arg.or_else(|| record.as_ref().and_then(|r| r.config.clone())) {
            Some(path) if path.is_file() => {
                self.messages.info(&format!("definition {}", path.display()));
                path
            }
            Some(path) if args.config.is_some() => {
                return Err(Error::DevContainer(format!("{} does not exist", path.display())));
            }
            _ => match Config::find(&workspace) {
                Some(path) => {
                    self.messages.info(&format!("definition {}", path.display()));
                    path
                }
                None => {
                    let Some(template) = &self.template else {
                        return Err(Error::DevContainer(format!(
                            "{} has no dev container definition ({})",
                            workspace.display(),
                            Config::default_path(&workspace).display()
                        )));
                    };
                    let path = Config::create(&workspace, template)?;
                    self.messages.info(&format!("created dev container definition {}", path.display()));
                    path
                }
            },
        };
        let config_text = std::fs::read(&config_path).ok();
        let config = Config::load(&config_path, &workspace)?;
        for warning in config.warnings() {
            self.messages.warn(warning);
        }
        let dev_container = devcontainer::build(
            &config,
            &BuildOptions {
                image_name: &format!("{}-devcontainer", self.app),
                rebuild: args.rebuild,
                messages: &self.messages,
            },
        )?;

        let mut session = Session {
            agents: self.clone(),
            args: AgentArgs { agent: None, rebuild: false, ..args.clone() },
            cwd: cwd.clone(),
            config: config_path.clone(),
            config_text,
            dev_container,
            agent: None,
            rebuilt: false,
        };
        let Some((name, lock, record)) = opened else {
            session.rebuilt = true;
            return Ok(session);
        };
        session.args.agent = Some(name.clone());

        let containers = list_containers()?;
        let container = self.container_name(&name);
        let has_container = containers.iter().any(|c| c.name == container);
        if record.is_none() && has_container {
            return Err(Error::Agent(format!(
                "a container named '{container}' already exists, but it isn't an agent; delete it with {DELETE_AGENT_FLAG} {name}"
            )));
        }
        let mut use_new = true;
        if has_container {
            let old = record.as_ref().and_then(|r| r.dev_container.as_ref());
            let changes = match old {
                Some(old) => devcontainer::changes(old, &session.dev_container),
                None => vec!["created before dev containers".to_string()],
            };
            if args.rebuild || !changes.is_empty() {
                use_new = args.rebuild || self.confirm_rebuild(&name, &changes);
                if use_new {
                    self.messages.info(&format!("recreating agent dev container '{name}': deleting container {container}"));
                    remove_container(&container)?;
                    session.rebuilt = true;
                } else if let Some(old) = old {
                    session.dev_container = old.clone();
                } else {
                    return Err(Error::Agent(format!(
                        "agent '{name}' was created before dev containers; recreate it with {REBUILD_FLAG}"
                    )));
                }
            }
        }
        let created_at = record.as_ref().map_or_else(
            || SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs()),
            |r| r.created_at,
        );
        let record = if use_new {
            let record = Record {
                version: RECORD_VERSION,
                folder: workspace,
                config: Some(config_path),
                created_at,
                dev_container: Some(session.dev_container.clone()),
            };
            self.write_record(&name, &record)?;
            record
        } else {
            record.expect("an agent with a container to keep has a record")
        };
        let created = !has_container;
        let info = self.info(&name, record, &list_containers()?, true);
        session.agent = Some(Agent { info, created, agents: self.clone(), _lock: lock });
        Ok(session)
    }

    /// Opens the first agent of `cwd`'s workspace that isn't running, or picks a new name.
    fn open_workspace_agent(&self, cwd: &Path) -> Result<(String, Lock, Option<Record>)> {
        let workspace = Config::workspace_folder(cwd)?;
        for agent in self.in_folder(&workspace)? {
            if agent.status == AgentStatus::Running {
                continue;
            }
            if let Ok(lock) = self.lock(&agent.name) {
                let record = self.read_record(&agent.name)?;
                return Ok((agent.name, lock, record));
            }
        }
        let name = self.new_name(&workspace)?;
        let lock = self.lock(&name)?;
        Ok((name, lock, None))
    }

    /// Asks whether to recreate agent `name`'s container for `changes`.
    fn confirm_rebuild(&self, name: &str, changes: &[String]) -> bool {
        let mut text = format!("the dev container definition of agent '{name}' changed:\n");
        for change in changes {
            text += &format!("  {change}\n");
        }
        if !std::io::stdin().is_terminal() || !std::io::stderr().is_terminal() {
            self.messages.warn(&format!(
                "{text}Keeping the current container; run interactively or with {REBUILD_FLAG} to apply the changes"
            ));
            return false;
        }
        self.messages.info(text.trim_end());
        eprint!("Recreate its container now? Anything installed outside the definition is lost. [Y/n] ");
        let _ = std::io::stderr().flush();
        let mut answer = String::new();
        if std::io::stdin().lock().read_line(&mut answer).is_err() {
            return false;
        }
        let answer = answer.trim().to_ascii_lowercase();
        answer.is_empty() || answer == "y" || answer == "yes"
    }

    /// Deletes agent `name`: its container, with everything installed in it, and its record.
    /// Its folder and definition are not touched. Returns what was deleted.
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
                folder: PathBuf::new(),
                config: None,
                dev_container: None,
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
    /// are none.
    pub fn table(&self) -> Result<Option<String>> {
        let agents = self.list()?;
        if agents.is_empty() {
            return Ok(None);
        }
        let now = SystemTime::now();
        let header = ["AGENT", "STATUS", "FOLDER", "DEFINITION", "CREATED", "LAST USED", "SIZE"];
        let mut rows = vec![header.into_iter().map(String::from).collect::<Vec<_>>()];
        for agent in &agents {
            let definition = match &agent.config {
                Some(config) => config.strip_prefix(&agent.folder).unwrap_or(config).display().to_string(),
                None => "-".into(),
            };
            rows.push(vec![
                agent.name.clone(),
                agent.status.to_string(),
                agent.folder.display().to_string(),
                definition,
                ago(now, agent.created_at),
                agent.last_used_at.map_or_else(|| "never".into(), |t| ago(now, t)),
                size(agent.disk_bytes),
            ]);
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
            folder: record.folder,
            config: record.config,
            dev_container: record.dev_container,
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

    /// Marks agent `name` as running until the returned lock is dropped.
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

/// A dev container opened by [`Agents::up`]: an agent's (shown as running, and not
/// openable elsewhere, until dropped) or a temporary one.
#[derive(Debug)]
pub struct Session {
    agents: Agents,
    /// What [`refresh`](Self::refresh) opens again.
    args: AgentArgs,
    cwd: PathBuf,
    config: PathBuf,
    config_text: Option<Vec<u8>>,
    dev_container: DevContainer,
    agent: Option<Agent>,
    rebuilt: bool,
}

impl Session {
    /// A sandbox running the dev container, starting in `cwd` when it's inside the
    /// workspace and in the workspace otherwise. Add the app's own configs and environment;
    /// for an agent they must be the same on every run, since its shares are fixed when its
    /// container is created.
    pub fn sandbox(&self, cwd: &Path) -> Result<Sandbox> {
        let container = self.agent.as_ref().map(|a| a.info.container.as_str());
        let image = self.dev_container.image();
        let start = match container {
            None => format!("starting a temporary container from {image}"),
            Some(container) if self.is_new() => format!(
                "creating container {container}: MXC imports image {image} into its new store first, \
                 which can take a minute"
            ),
            Some(container) => format!("starting container {container}"),
        };
        let new_store = container.is_some() && self.is_new();
        Ok(self.dev_container.sandbox(cwd, container)?.progress(self.agents.messages.clone(), start, new_store))
    }

    /// What the container runs.
    pub fn dev_container(&self) -> &DevContainer {
        &self.dev_container
    }

    /// The agent, or `None` for [`--temporary`](TEMPORARY_FLAG).
    pub fn agent(&self) -> Option<&AgentInfo> {
        self.agent.as_ref().map(|a| &a.info)
    }

    /// Whether the agent's container doesn't exist yet, so this run creates it.
    pub fn is_new(&self) -> bool {
        self.agent.as_ref().is_none_or(|a| a.info.status == AgentStatus::NoContainer)
    }

    /// Whether the agent's container was removed to apply a changed definition (or by
    /// [`--rebuild`](REBUILD_FLAG)), so this run recreates it. Always true for a temporary
    /// container.
    pub fn rebuilt(&self) -> bool {
        self.rebuilt
    }

    /// Whether the definition file changed since [`Agents::up`] (e.g. the agent edited it).
    pub fn config_changed(&self) -> bool {
        std::fs::read(&self.config).ok() != self.config_text
    }

    /// Closes the session and opens the same dev container again, applying a changed
    /// definition (asking first, like [`Agents::up`]). Check [`rebuilt`](Self::rebuilt) on
    /// the result to see whether its container is new.
    pub fn refresh(self) -> Result<Session> {
        let Session { agents, args, cwd, agent, .. } = self;
        drop(agent);
        agents.up(&args, &cwd)
    }
}

/// An agent opened by [`Agents::up`].
#[derive(Debug)]
struct Agent {
    info: AgentInfo,
    /// It had no container, so it's forgotten if none gets created.
    created: bool,
    agents: Agents,
    _lock: Lock,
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

/// What the agent flags on a command line ask for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentCommand {
    /// Run: [`Agents::up`].
    Up,
    /// `--list-agents`: [`Agents::table`].
    List,
    /// `--delete-agent [NAME]`: [`Agents::delete`] (`None`: the current workspace's agent,
    /// [`Agents::workspace_agent`]).
    Delete(Option<String>),
}

/// The agent flags, for an app's [`clap`] parser: `#[command(flatten)] agent: AgentArgs`.
/// Names are checked by [`Agents`], not here.
#[derive(Debug, Clone, Default, clap::Args)]
pub struct AgentArgs {
    /// Run in agent dev container NAME (created for the current workspace if it doesn't exist)
    #[arg(long, value_name = "NAME", conflicts_with_all = ["temporary", "list_agents", "delete_agent"])]
    pub agent: Option<String>,
    /// Use dev container definition FILE instead of the workspace's
    #[arg(long, value_name = "FILE", conflicts_with_all = ["list_agents", "delete_agent"])]
    pub config: Option<PathBuf>,
    /// Recreate the agent dev container, pulling its image and features again
    #[arg(long, conflicts_with_all = ["list_agents", "delete_agent"])]
    pub rebuild: bool,
    /// Run in a fresh dev container that's deleted afterwards
    #[arg(long, conflicts_with_all = ["list_agents", "delete_agent"])]
    pub temporary: bool,
    /// List the agent dev containers
    #[arg(long, conflicts_with = "delete_agent")]
    pub list_agents: bool,
    /// Delete agent dev container NAME (default: the current workspace's), not its folder
    #[arg(long, value_name = "NAME", num_args = 0..=1)]
    pub delete_agent: Option<Option<String>>,
}

impl AgentArgs {
    /// What the flags ask for.
    pub fn command(&self) -> AgentCommand {
        if let Some(name) = &self.delete_agent {
            AgentCommand::Delete(name.clone())
        } else if self.list_agents {
            AgentCommand::List
        } else {
            AgentCommand::Up
        }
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

pub(crate) fn size(bytes: u64) -> String {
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
