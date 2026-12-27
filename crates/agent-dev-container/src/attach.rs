//! `agent-dev-container <agent> --attach`: a shell in the running dev container of a folder.
//!
//! While its container runs, every interactive run is recorded ([`Record`]) in
//! `%LOCALAPPDATA%\agent-dev-container\runs`: `<session>.json` says which workspace and agent
//! it's for, and the run holds a lock on `<session>.lock`, so a record whose lock nobody holds
//! is left from a run that ended (even by crashing) and is removed.
//!
//! [`attach`] finds the newest live run of the agent for the folder's workspace (found like a
//! run finds it) and starts the container user's shell (from `/etc/passwd`, else `bash`, else
//! `sh`) in it with `wslc --session <session> exec`, with a TTY when this is a terminal. MXC
//! sets the run's environment (proxy, git and config variables, `HOME`) only on the
//! container's command, so it's read from the container's first process (`/proc/1/environ`,
//! the PTY shim) and passed on. The shell starts in the current folder when it's in the
//! workspace, else in the workspace. Exiting it leaves the run alone; when the run ends, its
//! container is deleted, attached shells included.

use crate::devcontainer::{data_dir, Config};
use crate::{paths, Error, Result};
use serde::{Deserialize, Serialize};
use std::fs::{File, OpenOptions, TryLockError};
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

/// `TERM` for an attached shell with a TTY, as for runs.
const TERM: &str = "xterm-256color";

/// Variables of the container's first process that describe it rather than the run.
const NOT_INHERITED: &[&str] = &["PWD", "OLDPWD", "SHLVL", "_", "TERM"];

/// Runs the shell, in the container: `$1` is the folder to start in, `$2` the one to fall back
/// to, the rest the shell's arguments.
const SHELL_SCRIPT: &str = "cd \"$1\" 2>/dev/null || cd \"$2\" 2>/dev/null || cd; shift 2; \
     s=$(awk -F: -v u=\"$(id -u)\" '$3==u{print $7;exit}' /etc/passwd 2>/dev/null); \
     case \"$s\" in */nologin|*/false) s= ;; esac; \
     [ -n \"$s\" ] && [ -x \"$s\" ] || s=$(command -v bash) || s=/bin/sh; \
     exec \"$s\" \"$@\"";

fn runs_dir() -> PathBuf {
    data_dir().join("runs")
}

/// What a [`Record`] says about its run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Entry {
    /// The run's MXC session, named after its container.
    session: String,
    /// The host folder of the run's definition.
    workspace: String,
    /// The supported agent's name.
    agent: String,
    /// When the run started, in seconds since the Unix epoch.
    started: u64,
}

/// A run, recorded for [`attach`] until it's dropped.
#[derive(Debug)]
pub(crate) struct Record {
    json: PathBuf,
    lock_path: PathBuf,
    _lock: File,
}

impl Record {
    /// Records the run in MXC session `session`, of `agent` for host folder `workspace`.
    pub(crate) fn create(session: &str, workspace: &Path, agent: &str) -> Result<Record> {
        Self::create_in(&runs_dir(), session, workspace, agent)
    }

    fn create_in(dir: &Path, session: &str, workspace: &Path, agent: &str) -> Result<Record> {
        std::fs::create_dir_all(dir).map_err(|e| Error::io(format!("creating {}", dir.display()), e))?;
        let lock_path = dir.join(format!("{session}.lock"));
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&lock_path)
            .map_err(|e| Error::io(format!("opening {}", lock_path.display()), e))?;
        lock.lock().map_err(|e| Error::io(format!("locking {}", lock_path.display()), e))?;
        let entry = Entry {
            session: session.to_string(),
            workspace: paths::host_path(workspace)?,
            agent: agent.to_string(),
            started: SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs()),
        };
        let json = dir.join(format!("{session}.json"));
        let text = serde_json::to_string_pretty(&entry).expect("records serialize") + "\n";
        std::fs::write(&json, text).map_err(|e| Error::io(format!("writing {}", json.display()), e))?;
        Ok(Record { json, lock_path, _lock: lock })
    }
}

impl Drop for Record {
    fn drop(&mut self) {
        // The record first, while the lock is still held.
        let _ = std::fs::remove_file(&self.json);
        let _ = std::fs::remove_file(&self.lock_path);
    }
}

/// Whether any recorded run is live.
pub(crate) fn any_running() -> bool {
    !live_runs(&runs_dir()).is_empty()
}

/// The live runs recorded in `dir`, newest first. Records of runs that ended are removed.
fn live_runs(dir: &Path) -> Vec<Entry> {
    let Ok(files) = std::fs::read_dir(dir) else { return Vec::new() };
    let mut live = Vec::new();
    for file in files.flatten() {
        let json = file.path();
        if json.extension().is_none_or(|e| e != "json") {
            continue;
        }
        let lock_path = json.with_extension("lock");
        let lock = OpenOptions::new().write(true).open(&lock_path);
        let running = match lock.as_ref().map(File::try_lock) {
            Ok(Err(TryLockError::WouldBlock)) => true,
            Ok(Ok(())) | Err(_) => false,
            Ok(Err(TryLockError::Error(_))) => continue,
        };
        if !running {
            let _ = std::fs::remove_file(&json);
            let _ = std::fs::remove_file(&lock_path);
            continue;
        }
        let entry = std::fs::read_to_string(&json).ok().and_then(|text| serde_json::from_str::<Entry>(&text).ok());
        live.extend(entry);
    }
    live.sort_by(|a, b| b.started.cmp(&a.started).then_with(|| a.session.cmp(&b.session)));
    live
}

/// The newest of `runs` that runs `agent` for host folder `workspace`, and how many do.
fn newest<'a>(runs: &'a [Entry], workspace: &str, agent: &str) -> (Option<&'a Entry>, usize) {
    let workspace = Path::new(workspace);
    let same = |a: &str| paths::is_within(Path::new(a), workspace) && paths::is_within(workspace, Path::new(a));
    let mut matching = runs.iter().filter(|r| r.agent == agent && same(&r.workspace));
    let first = matching.next();
    (first, first.map_or(0, |_| 1 + matching.count()))
}

fn wslc(session: &str) -> Command {
    let mut command = Command::new("wslc");
    command.args(["--session", session]);
    command
}

/// Runs `command` for its output, failing with what it wrote to stderr.
fn output(mut command: Command, what: &str) -> Result<String> {
    let output = command
        .stdin(Stdio::null())
        .output()
        .map_err(|e| Error::io(format!("{what}: could not run wslc.exe (install WSL 3.0.5 or later)"), e))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let reason = stderr.lines().next().unwrap_or("").trim();
        let reason =
            if reason.is_empty() { format!("wslc.exe failed ({})", output.status) } else { reason.to_string() };
        return Err(Error::Attach(format!("{what}: {reason}")));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// The run's own container in `wslc list --format json` output (an object per line): the
/// running one that isn't MXC's filtering proxy, which MXC names `…-workload` next to its
/// `…-gateway`.
fn workload(list: &str) -> Option<String> {
    #[derive(Deserialize)]
    #[serde(rename_all = "PascalCase")]
    struct Listed {
        names: String,
        image: String,
        state: String,
    }
    let running: Vec<Listed> = list
        .lines()
        .filter_map(|line| serde_json::from_str::<Listed>(line).ok())
        .filter(|c| c.state == "running" && !c.names.ends_with("-gateway") && !c.image.starts_with("mxc-wslc-gateway"))
        .collect();
    running.iter().find(|c| c.names.ends_with("-workload")).or(running.first()).map(|c| c.names.clone())
}

/// `KEY=value` pairs of a `/proc/PID/environ`, without those in [`NOT_INHERITED`].
fn environment(environ: &str) -> Vec<String> {
    environ
        .split('\0')
        .filter(|pair| pair.split_once('=').is_some_and(|(key, _)| !key.is_empty() && !NOT_INHERITED.contains(&key)))
        .map(str::to_string)
        .collect()
}

/// Starts a shell, with `args`, in the running dev container of `agent` for host folder `cwd`,
/// and returns its exit code. See the [module](self) docs.
pub(crate) fn attach(agent: &str, cwd: &Path, args: &[String], log: impl Fn(&str)) -> Result<i32> {
    let cwd = PathBuf::from(paths::host_path(cwd)?);
    let workspace = Config::workspace_folder(&cwd)?;
    let workspace_host = paths::host_path(&workspace)?;
    let runs = live_runs(&runs_dir());
    let (Some(run), count) = newest(&runs, &workspace_host, agent) else {
        return Err(Error::Attach(format!(
            "no dev container is running for {workspace_host}; start one with `agent-dev-container {agent}`"
        )));
    };
    if count > 1 {
        log(&format!("{count} dev containers are running for {workspace_host}; attaching to the newest"));
    }
    let list = output(
        {
            let mut c = wslc(&run.session);
            c.args(["list", "--format", "json"]);
            c
        },
        "finding the dev container",
    )?;
    let container = workload(&list).ok_or_else(|| {
        Error::Attach(format!("the dev container for {workspace_host} isn't running yet (or anymore); try again"))
    })?;
    let environ = output(
        {
            let mut c = wslc(&run.session);
            c.args(["exec", &container, "cat", "/proc/1/environ"]);
            c
        },
        "reading the dev container's environment",
    )?;

    let start = if paths::is_within(&workspace, &cwd) { &cwd } else { &workspace };
    let tty = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
    let mut command = wslc(&run.session);
    command.args(["exec", "-i"]);
    if tty {
        command.args(["-t", "-e", &format!("TERM={TERM}")]);
    }
    for pair in environment(&environ) {
        command.args(["-e", &pair]);
    }
    command
        .args([&container, "sh", "-c", SHELL_SCRIPT, "agent-dev-container"])
        .args([paths::container_path(start)?, paths::container_path(&workspace)?])
        .args(args);
    log(&format!(
        "Attaching to the running dev container for {workspace_host}; exiting the shell leaves the container running"
    ));
    let status = {
        let _ctrl_c = console::IgnoreCtrlC::new();
        command.status().map_err(|e| Error::io("running wslc.exe (install WSL 3.0.5 or later)", e))?
    };
    Ok(status.code().unwrap_or(1))
}

#[cfg(windows)]
mod console {
    use windows_sys::core::BOOL;
    use windows_sys::Win32::System::Console::{SetConsoleCtrlHandler, CTRL_BREAK_EVENT, CTRL_C_EVENT};

    unsafe extern "system" fn handled(event: u32) -> BOOL {
        (event == CTRL_C_EVENT || event == CTRL_BREAK_EVENT).into()
    }

    /// Keeps Ctrl+C and Ctrl+Break from ending this process (the attached shell gets them)
    /// until it's dropped.
    pub(super) struct IgnoreCtrlC;

    impl IgnoreCtrlC {
        pub(super) fn new() -> Self {
            // SAFETY: registers a handler that only returns a value.
            unsafe { SetConsoleCtrlHandler(Some(handled), 1) };
            IgnoreCtrlC
        }
    }

    impl Drop for IgnoreCtrlC {
        fn drop(&mut self) {
            // SAFETY: removes the handler registered above.
            unsafe { SetConsoleCtrlHandler(Some(handled), 0) };
        }
    }
}
