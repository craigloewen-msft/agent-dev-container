//! Agent dev containers: long-lived containers, each built from a workspace's dev container
//! definition (`devcontainer.json`) and running one of the [supported agents](crate::supported).
//!
//! [`Agents::up`] finds the workspace of the current folder and its definition (creating
//! one from the supported agent's template if there's none), builds it, and opens the
//! workspace's agent dev container for that supported agent: agent `dev` runs in the
//! container `agency-dev-container-dev`, created by its first run and kept (stopped) afterwards with
//! everything installed in it. When the definition changes, `up` shows what changed and
//! asks the user to approve it (nothing in a definition is used before that) and to
//! recreate the container. Each agent's supported agent, folder, definition and
//! built dev container are recorded in `%LOCALAPPDATA%\agency-dev-container\agents\<name>.json`; MXC
//! keeps the container itself.

use crate::containers::{list_containers, remove_container, Container};
use crate::devcontainer::{self, Approvals, BuildOptions, Checked, Config, DevContainer, Messages, Source};
use crate::paths::Access;
use crate::supported::Supported;
use crate::{paths, Error, Result, Sandbox};
use serde::{Deserialize, Serialize};
use std::fs::File;
use std::io::{BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Containers are named `agency-dev-container-<agent name>`, images `agency-dev-container:<id>`.
const PREFIX: &str = "agency-dev-container";
/// WSLC container names are at most 63 characters.
const MAX_CONTAINER_NAME_LEN: usize = 63;
const MAX_NAME_LEN: usize = MAX_CONTAINER_NAME_LEN - PREFIX.len() - 1;
/// [`Agents::new_name`] keeps names short.
const MAX_SUGGESTED_NAME_LEN: usize = 20;

/// Whether an agent is in use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentStatus {
    /// A run is using it.
    Running,
    /// It has a container, which is stopped.
    Stopped,
    /// Its container doesn't exist (yet, or it was removed outside agency-dev-container); the next run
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
    /// The supported agent it runs (e.g. `claude`); empty for a container without a record.
    pub kind: String,
    /// Its container's name.
    pub container: String,
    /// The workspace folder it works in; empty for a container without a record.
    pub folder: PathBuf,
    /// Its definition.
    pub config: PathBuf,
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
    /// The supported agent it runs.
    kind: String,
    folder: PathBuf,
    config: PathBuf,
    created_at: u64,
    /// What the container was built from.
    dev_container: DevContainer,
}

/// All agent dev containers.
#[derive(Debug, Clone)]
pub struct Agents {
    dir: PathBuf,
    approvals: Approvals,
    messages: Messages,
}

impl Agents {
    /// Progress messages and warnings go to `messages`. Progress bars for the slow steps
    /// (exporting and importing an image) are drawn on stderr directly, and only when it's a
    /// terminal.
    pub fn new(messages: Messages) -> Self {
        Self { dir: devcontainer::data_dir().join("agents"), approvals: Approvals::new(), messages }
    }

    /// Checks that `name` can name an agent: characters from `[a-z0-9_.-]`, starting with a
    /// letter or digit, at most [`MAX_NAME_LEN`] long.
    fn validate_name(name: &str) -> Result<()> {
        let ok = !name.is_empty()
            && name.len() <= MAX_NAME_LEN
            && name.starts_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit())
            && name.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || "_.-".contains(c));
        if ok {
            Ok(())
        } else {
            Err(Error::Agent(format!(
                "invalid agent name {name:?}: use 1-{MAX_NAME_LEN} characters from a-z, 0-9, '_', '.' and '-', \
                 starting with a letter or digit"
            )))
        }
    }

    /// The container agent `name` runs in.
    fn container_name(name: &str) -> String {
        format!("{PREFIX}-{name}")
    }

    /// All agents, sorted by name.
    pub fn list(&self) -> Result<Vec<AgentInfo>> {
        let mut names: Vec<String> = match std::fs::read_dir(&self.dir) {
            Ok(entries) => entries
                .flatten()
                .filter_map(|e| e.file_name().to_str()?.strip_suffix(".json").map(str::to_string))
                .filter(|name| Self::validate_name(name).is_ok())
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

    /// The agents of the workspace host directory `cwd` is in (not of a folder above or
    /// below it), most recently used first.
    pub fn workspace_agents(&self, cwd: &Path) -> Result<Vec<AgentInfo>> {
        let folder = paths::host_path(&Config::workspace_folder(cwd)?)?;
        let mut agents: Vec<AgentInfo> = self
            .list()?
            .into_iter()
            .filter(|a| a.folder.to_string_lossy().eq_ignore_ascii_case(&folder))
            .collect();
        agents.sort_by_key(|a| std::cmp::Reverse(a.last_used_at.unwrap_or(a.created_at)));
        Ok(agents)
    }

    /// A short, unused agent name for an agent in `folder`: the folder's name made valid
    /// (`My Project` → `my-project`), with `-2`, `-3`, … appended if it's taken.
    fn new_name(&self, folder: &Path) -> Result<String> {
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
        let mut base: String = base.chars().take(MAX_SUGGESTED_NAME_LEN).collect();
        while base.ends_with(['-', '_', '.']) {
            base.pop();
        }
        if base.is_empty() {
            base = "agent".into();
        }
        let containers = list_containers()?;
        let taken = |name: &str| {
            self.record_path(name).exists() || containers.iter().any(|c| c.name == Self::container_name(name))
        };
        let name = std::iter::once(base.clone())
            .chain((2..).map(|i| format!("{base}-{i}")))
            .find(|name| !taken(name))
            .expect("an unbounded range has a free name");
        Ok(name)
    }

    /// Opens the agent dev container running `kind` that `args` ask for, for a run started
    /// in host directory `cwd`, building its definition first:
    ///
    /// - The agent: `--temporary` none (a fresh container), else `--agent NAME` (created in
    ///   `cwd`'s workspace if it doesn't exist), else the workspace's first `kind` agent that
    ///   isn't running, else a new one named by [`new_name`](Self::new_name).
    /// - The definition: `--config`, else the agent's, else the workspace's, else a new one
    ///   from `kind`'s template.
    ///
    /// Before anything in the definition is used, it must be approved: if it (or its
    /// Dockerfile) differs from the version last approved for that file, it shows what
    /// changed and asks; without a terminal to ask on, or if the user says no, the approved
    /// version is used (and a definition never approved can't run). The supported agent's
    /// own template needs no approval. See [`devcontainer::approval`].
    ///
    /// If the definition changed since the container was created in ways that need a new
    /// container (mounts, image, features, create commands), it lists the changes and asks
    /// to recreate it (approving a change agrees to that). Anything installed outside the
    /// definition is lost then. Without a terminal to ask on, it warns and keeps the old
    /// container and definition. `--rebuild`
    /// recreates it without asking, pulling the base image and features again.
    pub fn up(&self, kind: &'static Supported, args: &AgentArgs, cwd: &Path) -> Result<Session> {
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
                    Self::validate_name(name)?;
                    let lock = self.lock(name)?;
                    let record = self.read_record(name)?;
                    if let Some(record) = record.as_ref().filter(|r| r.kind != kind.name) {
                        return Err(Error::Agent(format!(
                            "agent '{name}' runs {0}; use agency-dev-container {0} --agent {name}",
                            record.kind
                        )));
                    }
                    (name.clone(), lock, record)
                }
                None => self.open_workspace_agent(kind, &cwd)?,
            });
        }
        let record = opened.as_ref().and_then(|(_, _, record)| record.clone());
        let workspace = match &record {
            Some(record) => record.folder.clone(),
            None => Config::workspace_folder(&cwd)?,
        };

        let config_path = match config_arg.or_else(|| record.as_ref().map(|r| r.config.clone())) {
            Some(path) if path.is_file() => {
                self.messages.info(&format!("Using dev container definition {}", path.display()));
                path
            }
            Some(path) if args.config.is_some() => {
                return Err(Error::DevContainer(format!("{} does not exist", path.display())));
            }
            _ => match Config::find(&workspace) {
                Some(path) => {
                    self.messages.info(&format!("Using dev container definition {}", path.display()));
                    path
                }
                None => {
                    let path = Config::create(&workspace, kind.template)?;
                    self.messages.info(&format!("Created dev container definition {}", path.display()));
                    path
                }
            },
        };
        let current = Source::read(&config_path, &workspace)?;
        // A definition that can't run is reported as it is, before it's reviewed.
        Config::from_source(&current, &workspace)?;
        let interactive = std::io::stdin().is_terminal() && std::io::stderr().is_terminal();
        let checked = devcontainer::approval::check(
            &self.approvals,
            &current,
            kind.template,
            &workspace,
            &self.messages,
            &mut |review| {
                if !interactive {
                    return None;
                }
                self.messages.info(review);
                if let Some((name, _, Some(_))) = &opened {
                    self.messages.info(&format!(
                        "If this needs a new container, the container of agent '{name}' is recreated, and \
                         anything installed in it outside the definition is lost."
                    ));
                }
                Some(ask("Approve it? [y/N] ").is_some_and(|a| a == "y" || a == "yes"))
            },
        )?;
        let (used, approved_now) = match checked {
            Checked::Unchanged => (current.clone(), false),
            Checked::Approved => (current.clone(), true),
            Checked::Kept(approved) => (approved, false),
        };
        let config = Config::from_source(&used, &workspace)?;
        for warning in config.warnings() {
            self.messages.warn(warning);
        }
        let data = devcontainer::data_dir();
        let writable = config.shares.iter().filter(|(_, access)| *access == Access::ReadWrite).map(|(p, _)| p.as_path());
        if let Some(folder) = std::iter::once(config.workspace()).chain(writable).find(|f| paths::is_within(f, &data)) {
            self.messages.warn(&format!(
                "{} is shared read-write and contains {}, where approved definitions are kept, so the agent \
                 can approve its own changes",
                folder.display(),
                data.display()
            ));
        }
        let dev_container = devcontainer::build(
            &config,
            &BuildOptions {
                image_name: PREFIX,
                rebuild: args.rebuild,
                messages: &self.messages,
            },
        )?;

        let mut session = Session {
            agents: self.clone(),
            kind,
            args: AgentArgs { agent: None, rebuild: false, ..args.clone() },
            cwd: cwd.clone(),
            source: current,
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
        let container = Self::container_name(&name);
        let has_container = containers.iter().any(|c| c.name == container);
        if record.is_none() && has_container {
            return Err(Error::Agent(format!(
                "a container named '{container}' already exists, but it isn't an agent; \
                 delete it with agency-dev-container --delete-agent {name}"
            )));
        }
        let mut use_new = true;
        if let Some(old) = record.as_ref().filter(|_| has_container).map(|r| &r.dev_container) {
            let changes = devcontainer::changes(old, &session.dev_container);
            if args.rebuild || !changes.is_empty() {
                // Approving a change agrees to recreating the container for it.
                use_new = args.rebuild || approved_now || self.confirm_rebuild(&name, &changes);
                if use_new {
                    self.messages.info(&format!("Recreating agent dev container '{name}' (deleting container {container})"));
                    remove_container(&container)?;
                    session.rebuilt = true;
                } else {
                    session.dev_container = old.clone();
                }
            }
        }
        let created_at = record.as_ref().map_or_else(
            || SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs()),
            |r| r.created_at,
        );
        let record = if use_new {
            let record = Record {
                kind: kind.name.to_string(),
                folder: workspace,
                config: config_path,
                created_at,
                dev_container: session.dev_container.clone(),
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

    /// Opens the first `kind` agent of `cwd`'s workspace that isn't running, or picks a new
    /// name.
    fn open_workspace_agent(&self, kind: &Supported, cwd: &Path) -> Result<(String, Lock, Option<Record>)> {
        for agent in self.workspace_agents(cwd)? {
            if agent.kind != kind.name || agent.status == AgentStatus::Running {
                continue;
            }
            if let Ok(lock) = self.lock(&agent.name) {
                let record = self.read_record(&agent.name)?;
                return Ok((agent.name, lock, record));
            }
        }
        let name = self.new_name(&Config::workspace_folder(cwd)?)?;
        let lock = self.lock(&name)?;
        Ok((name, lock, None))
    }

    /// Asks whether to recreate agent `name`'s container for `changes`.
    fn confirm_rebuild(&self, name: &str, changes: &[String]) -> bool {
        let mut text = format!("The dev container definition of agent '{name}' changed:\n");
        for change in changes {
            text += &format!("  {change}\n");
        }
        if !std::io::stdin().is_terminal() || !std::io::stderr().is_terminal() {
            self.messages.warn(&format!(
                "{text}Keeping the current container; run interactively or with --rebuild to apply the changes"
            ));
            return false;
        }
        self.messages.info(text.trim_end());
        ask("Recreate its container now? Anything installed outside the definition is lost. [Y/n] ")
            .is_some_and(|answer| answer.is_empty() || answer == "y" || answer == "yes")
    }

    /// Deletes agent `name`: its container, with everything installed in it, and its record.
    /// Its folder and definition are not touched. Returns what was deleted.
    pub fn delete(&self, name: &str) -> Result<AgentInfo> {
        Self::validate_name(name)?;
        let lock = self.lock(name).map_err(|e| match e {
            Error::Agent(_) => Error::Agent(format!("agent '{name}' is running; exit it first")),
            e => e,
        })?;
        let containers = list_containers()?;
        let container = Self::container_name(name);
        let has_container = containers.iter().any(|c| c.name == container);
        let record = self.read_record(name)?;
        let wsl_shares = record.as_ref().map(|r| r.dev_container.wsl_shares()).unwrap_or_default();
        let info = match record {
            Some(record) => self.info(name, record, &containers, true),
            None if has_container => AgentInfo {
                name: name.to_string(),
                kind: String::new(),
                container: container.clone(),
                folder: PathBuf::new(),
                config: PathBuf::new(),
                status: AgentStatus::Stopped,
                created_at: UNIX_EPOCH,
                last_used_at: None,
                disk_bytes: 0,
            },
            None => return Err(Error::Agent(format!("there is no agent '{name}' (see agency-dev-container --list-agents)"))),
        };
        if has_container {
            remove_container(&container)?;
        }
        remove_file(&self.record_path(name))?;
        drop(lock);
        self.unserve(name, wsl_shares);
        Ok(info)
    }

    /// Stops serving deleted agent `name`'s folders in WSL distros (`shares`), except those
    /// another agent shares too.
    fn unserve(&self, name: &str, mut shares: Vec<(String, Access)>) {
        if shares.is_empty() {
            return;
        }
        for other in self.list().unwrap_or_default().into_iter().filter(|a| a.name != name) {
            if let Ok(Some(record)) = self.read_record(&other.name) {
                let used = record.dev_container.wsl_shares();
                shares.retain(|share| !used.contains(share));
            }
        }
        for failure in crate::wsl::unserve(&shares) {
            self.messages.warn(&failure);
        }
    }

    /// The agents as a text table (one line per agent, with a header), or `None` when there
    /// are none.
    pub fn table(&self) -> Result<Option<String>> {
        let agents = self.list()?;
        if agents.is_empty() {
            return Ok(None);
        }
        let now = SystemTime::now();
        let header = ["AGENT", "RUNS", "STATUS", "FOLDER", "DEFINITION", "CREATED", "LAST USED", "SIZE"];
        let mut rows = vec![header.into_iter().map(String::from).collect::<Vec<_>>()];
        for agent in &agents {
            rows.push(vec![
                agent.name.clone(),
                agent.kind.clone(),
                agent.status.to_string(),
                agent.folder.display().to_string(),
                agent.config.strip_prefix(&agent.folder).unwrap_or(&agent.config).display().to_string(),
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
        let container_name = Self::container_name(name);
        let container = containers.iter().find(|c| c.name == container_name);
        let status = match container {
            _ if !locked && self.is_running(name) => AgentStatus::Running,
            Some(_) => AgentStatus::Stopped,
            None => AgentStatus::NoContainer,
        };
        AgentInfo {
            name: name.to_string(),
            kind: record.kind,
            container: container_name,
            folder: record.folder,
            config: record.config,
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
    kind: &'static Supported,
    /// What [`refresh`](Self::refresh) opens again.
    args: AgentArgs,
    cwd: PathBuf,
    /// The definition on disk when the session was opened (which may not be the version
    /// that runs, if it wasn't approved).
    source: Source,
    dev_container: DevContainer,
    agent: Option<Agent>,
    rebuilt: bool,
}

impl Session {
    /// A sandbox running the dev container, starting in `cwd` when it's inside the
    /// workspace and in the workspace otherwise. Add the agent's own configs and
    /// environment; for an agent dev container they must be the same on every run, since its
    /// shares are fixed when its container is created.
    pub fn sandbox(&self, cwd: &Path) -> Result<Sandbox> {
        let container = self.agent.as_ref().map(|a| a.info.container.as_str());
        let image = self.dev_container.image();
        let start = match container {
            None => format!("Starting a temporary container from {image}"),
            Some(container) if self.is_new() => format!(
                "Creating container {container} (MXC imports image {image} into its new store first, \
                 which can take a minute)"
            ),
            Some(container) => format!("Starting container {container}"),
        };
        let new_store = container.is_some() && self.is_new();
        Ok(self.dev_container.sandbox(cwd, container)?.progress(self.agents.messages.clone(), start, new_store))
    }

    /// What the container runs.
    pub fn dev_container(&self) -> &DevContainer {
        &self.dev_container
    }

    /// The agent, or `None` for `--temporary`.
    pub fn agent(&self) -> Option<&AgentInfo> {
        self.agent.as_ref().map(|a| &a.info)
    }

    /// Whether the agent's container doesn't exist yet, so this run creates it.
    pub fn is_new(&self) -> bool {
        self.agent.as_ref().is_none_or(|a| a.info.status == AgentStatus::NoContainer)
    }

    /// Whether the agent's container was removed to apply a changed definition (or by
    /// `--rebuild`), so this run recreates it. Always true for a temporary container.
    pub fn rebuilt(&self) -> bool {
        self.rebuilt
    }

    /// Whether the definition file or its Dockerfile changed since [`Agents::up`] (e.g. the
    /// agent edited it).
    pub fn config_changed(&self) -> bool {
        self.source.changed()
    }

    /// Closes the session and opens the same dev container again, applying a changed
    /// definition (asking to approve it first, like [`Agents::up`]). Check
    /// [`rebuilt`](Self::rebuilt) on the result to see whether its container is new.
    pub fn refresh(self) -> Result<Session> {
        let Session { agents, kind, args, cwd, agent, .. } = self;
        drop(agent);
        agents.up(kind, &args, &cwd)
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

/// Which agent dev container a run uses: the options of `agency-dev-container <agent>`.
#[derive(Debug, Clone, Default, clap::Args)]
pub struct AgentArgs {
    /// Run in agent dev container NAME (created for the current workspace if it doesn't exist)
    #[arg(long, value_name = "NAME", conflicts_with = "temporary")]
    pub agent: Option<String>,
    /// Use dev container definition FILE instead of the workspace's
    #[arg(long, value_name = "FILE")]
    pub config: Option<PathBuf>,
    /// Recreate the agent dev container, pulling its image and features again
    #[arg(long)]
    pub rebuild: bool,
    /// Run in a fresh dev container that's deleted afterwards
    #[arg(long)]
    pub temporary: bool,
}

/// Asks `question` on stderr and reads the answer (trimmed, lowercase) from stdin, or
/// `None` if it can't be read.
fn ask(question: &str) -> Option<String> {
    eprint!("{question}");
    let _ = std::io::stderr().flush();
    let mut answer = String::new();
    std::io::stdin().lock().read_line(&mut answer).ok()?;
    Some(answer.trim().to_ascii_lowercase())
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
