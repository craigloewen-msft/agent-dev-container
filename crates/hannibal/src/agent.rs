//! Agent profiles: a sandbox, an entry command, a persistent home and an env allowlist.

use crate::paths::{container_path, data_dir};
use crate::preflight::Report;
use crate::shim::PtyShim;
use crate::{Error, InteractiveOptions, Result, Sandbox};
use std::path::{Path, PathBuf};

/// An AI agent that runs interactively in a WSL container against a host workspace.
///
/// Each launch starts a fresh container from the profile's sandbox and mounts:
/// * the workspace, read-write, as the working directory;
/// * a persistent home directory (`%LOCALAPPDATA%\hannibal\agents\<name>\home` by
///   default), read-write, exported as `HOME`, so logins and settings survive runs.
///
/// Only the host environment variables named with [`pass_env`](Self::pass_env) are
/// forwarded, and only when set.
///
/// ```no_run
/// use hannibal::{Agent, Sandbox};
///
/// let agent = Agent::new("my-agent", Sandbox::new("my-agent:1.0").image_tar("my-agent.tar"), ["my-agent"])?
///     .pass_env("MY_AGENT_API_KEY");
/// let code = agent.launch(&std::env::current_dir().unwrap(), &[] as &[&str])?;
/// std::process::exit(code);
/// # Ok::<_, hannibal::Error>(())
/// ```
#[derive(Debug, Clone)]
pub struct Agent {
    name: String,
    sandbox: Sandbox,
    command: Vec<String>,
    home: Option<PathBuf>,
    pass_env: Vec<String>,
    shim: Option<PtyShim>,
    options: InteractiveOptions,
}

impl Agent {
    /// `name` identifies the agent's persistent data and may contain only ASCII letters,
    /// digits, `-`, `_` and `.`.
    pub fn new<S: Into<String>>(
        name: impl Into<String>,
        sandbox: Sandbox,
        command: impl IntoIterator<Item = S>,
    ) -> Result<Self> {
        let name = name.into();
        let valid = !name.is_empty()
            && !name.starts_with('.')
            && name.chars().all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c));
        if !valid {
            return Err(Error::Config(format!("invalid agent name {name:?}")));
        }
        let command: Vec<String> = command.into_iter().map(Into::into).collect();
        if command.is_empty() {
            return Err(Error::Config("the agent command is empty".into()));
        }
        let home = Some(data_dir().join("agents").join(&name).join("home"));
        Ok(Self { name, sandbox, command, home, pass_env: Vec::new(), shim: None, options: InteractiveOptions::default() })
    }

    /// Use `dir` as the persistent home, or `None` for a throwaway home inside the container.
    pub fn home(mut self, dir: Option<PathBuf>) -> Self {
        self.home = dir;
        self
    }

    /// Forward host environment variable `name` when it is set.
    pub fn pass_env(mut self, name: impl Into<String>) -> Self {
        self.pass_env.push(name.into());
        self
    }

    /// Use a specific PTY shim instead of [`PtyShim::locate`].
    pub fn shim(mut self, shim: PtyShim) -> Self {
        self.shim = Some(shim);
        self
    }

    pub fn interactive_options(mut self, options: InteractiveOptions) -> Self {
        self.options = options;
        self
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn sandbox(&self) -> &Sandbox {
        &self.sandbox
    }

    pub fn home_dir(&self) -> Option<&Path> {
        self.home.as_deref()
    }

    /// Deletes the persistent home (logins, settings, history).
    pub fn reset_home(&self) -> Result<()> {
        match &self.home {
            Some(home) if home.exists() => std::fs::remove_dir_all(home)
                .map_err(|e| Error::io(format!("removing {}", home.display()), e)),
            _ => Ok(()),
        }
    }

    /// The sandbox a launch against `workspace` uses: the profile's sandbox plus the
    /// workspace and home mounts and the forwarded environment.
    pub fn sandbox_for(&self, workspace: &Path) -> Result<Sandbox> {
        if !workspace.is_dir() {
            return Err(Error::Config(format!("workspace {} is not a directory", workspace.display())));
        }
        let mut sandbox = self.sandbox.clone().mount_rw(workspace).workdir(workspace);
        if let Some(home) = &self.home {
            std::fs::create_dir_all(home)
                .map_err(|e| Error::io(format!("creating {}", home.display()), e))?;
            sandbox = sandbox.mount_rw(home).env("HOME", container_path(home)?);
        }
        for var in &self.pass_env {
            if let Ok(value) = std::env::var(var) {
                sandbox = sandbox.env(var.clone(), value);
            }
        }
        Ok(sandbox)
    }

    /// Runs the agent interactively in `workspace` with `extra_args` appended to its
    /// command, and returns its exit code.
    pub fn launch<S: AsRef<str>>(&self, workspace: &Path, extra_args: &[S]) -> Result<i32> {
        let shim = match &self.shim {
            Some(s) => s.clone(),
            None => PtyShim::locate()?,
        };
        let argv: Vec<&str> = self
            .command
            .iter()
            .map(String::as_str)
            .chain(extra_args.iter().map(AsRef::as_ref))
            .collect();
        self.sandbox_for(workspace)?.run_interactive_with(&argv, &shim, &self.options)
    }

    /// Host readiness checks for launching this agent.
    pub fn preflight(&self) -> Report {
        self.sandbox.preflight(true)
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn sandbox_for_adds_workspace_home_and_allowed_env() {
        let tmp = std::env::temp_dir().join(format!("hannibal-agent-test-{}", std::process::id()));
        let (ws, home) = (tmp.join("ws"), tmp.join("home"));
        std::fs::create_dir_all(&ws).unwrap();
        std::env::set_var("HANNIBAL_TEST_PASS", "yes");

        let agent = Agent::new("test-agent", Sandbox::new("img"), ["agent", "--flag"])
            .unwrap()
            .home(Some(home.clone()))
            .pass_env("HANNIBAL_TEST_PASS")
            .pass_env("HANNIBAL_TEST_UNSET_VAR");
        let sandbox = agent.sandbox_for(&ws).unwrap();

        assert!(home.is_dir());
        let mounts: Vec<_> = sandbox.mounts().iter().map(|m| (m.host.clone(), m.writable)).collect();
        assert_eq!(mounts, vec![(ws.clone(), true), (home.clone(), true)]);
        let env = sandbox.environment();
        assert!(env.contains(&("HOME".into(), container_path(&home).unwrap())));
        assert!(env.contains(&("HANNIBAL_TEST_PASS".into(), "yes".into())));
        assert!(!env.iter().any(|(k, _)| k == "HANNIBAL_TEST_UNSET_VAR"));

        agent.reset_home().unwrap();
        assert!(!home.exists());
        std::fs::remove_dir_all(&tmp).unwrap();
    }

    #[test]
    fn rejects_bad_names() {
        for name in ["", "../x", "a b", ".hidden"] {
            assert!(Agent::new(name, Sandbox::new("img"), ["x"]).is_err(), "{name:?}");
        }
    }
}
