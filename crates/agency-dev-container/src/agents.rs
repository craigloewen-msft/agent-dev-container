//! Runs [supported agents](crate::supported) in dev containers built from a workspace's dev
//! container definition (`devcontainer.json`).
//!
//! [`Agents::up`] finds the workspace of the current folder and its definition (creating
//! one from the supported agent's template if there's none), asks the user to approve it
//! when it changed (nothing in a definition is used before that) and builds it. Every run
//! gets a fresh container, deleted when the run ends. The definition's previous images are
//! removed ([`images`](crate::images)).

use crate::devcontainer::{self, Approvals, BuildOptions, Checked, Config, DevContainer, Messages, Source};
use crate::paths::Access;
use crate::supported::Supported;
use crate::{images, paths, Error, Result, Sandbox};
use std::io::{BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};

/// Opens dev containers for runs.
#[derive(Debug, Clone)]
pub struct Agents {
    approvals: Approvals,
    messages: Messages,
}

impl Agents {
    /// Progress messages and warnings go to `messages`. Progress bars for the slow steps
    /// (exporting and importing an image) are drawn on stderr directly, and only when it's a
    /// terminal.
    pub fn new(messages: Messages) -> Self {
        Self { approvals: Approvals::new(), messages }
    }

    /// Opens a dev container running `kind` for a run started in host directory `cwd`,
    /// building its definition first: `--config`, else the workspace's, else a new one from
    /// `kind`'s template.
    ///
    /// Before anything in the definition is used, it must be approved: if it (or its
    /// Dockerfile) differs from the version last approved for that file, it shows what
    /// changed and asks; without a terminal to ask on, or if the user says no, the approved
    /// version is used (and a definition never approved can't run). The supported agent's
    /// own template needs no approval. See [`devcontainer::approval`]. `--rebuild` pulls the
    /// base image and features again.
    pub fn up(&self, kind: &'static Supported, args: &AgentArgs, cwd: &Path) -> Result<Session> {
        let cwd = PathBuf::from(paths::host_path(cwd)?);
        let config_arg = args
            .config
            .as_ref()
            .map(|c| std::path::absolute(cwd.join(c)).map_err(|e| Error::io(format!("resolving {}", c.display()), e)))
            .transpose()?;
        let workspace = Config::workspace_folder(&cwd)?;

        let config_path = match config_arg {
            Some(path) if path.is_file() => {
                self.messages.info(&format!("Using dev container definition {}", path.display()));
                path
            }
            Some(path) => return Err(Error::DevContainer(format!("{} does not exist", path.display()))),
            None => match Config::find(&workspace) {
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
                Some(ask("Approve it? [y/N] ").is_some_and(|a| a == "y" || a == "yes"))
            },
        )?;
        let used = match checked {
            Checked::Unchanged | Checked::Approved => current.clone(),
            Checked::Kept(approved) => approved,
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
                image_name: images::IMAGE_NAME,
                rebuild: args.rebuild,
                messages: &self.messages,
            },
        )?;
        self.prune(&dev_container);

        Ok(Session {
            agents: self.clone(),
            kind,
            args: AgentArgs { rebuild: false, ..args.clone() },
            cwd,
            source: current,
            dev_container,
        })
    }

    /// Records `dev_container`'s image as its definition's current one, and removes the
    /// images no definition uses anymore: their tars now, and from the `wslc` build store
    /// in the background. A failure only warns.
    fn prune(&self, dev_container: &DevContainer) {
        let retained =
            match images::record(dev_container.config(), dev_container.image(), Some(dev_container.base_image())) {
                Ok(retained) => retained,
                Err(e) => {
                    self.messages.warn(&format!("could not record the image, so old images aren't removed: {e}"));
                    return;
                }
            };
        images::prune_tars(&retained, &self.messages);
        let session = std::env::var("WSLC_SESSION").ok().filter(|s| !s.is_empty());
        std::thread::spawn(move || images::prune_store(session.as_deref(), &retained));
    }
}

/// A dev container opened by [`Agents::up`].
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
}

impl Session {
    /// A sandbox running the dev container in a fresh container, starting in `cwd` when
    /// it's inside the workspace and in the workspace otherwise. Add the agent's own configs
    /// and environment.
    pub fn sandbox(&self, cwd: &Path) -> Result<Sandbox> {
        let start = format!("Starting a temporary container from {}", self.dev_container.image());
        Ok(self.dev_container.sandbox(cwd)?.progress(self.agents.messages.clone(), start))
    }

    /// What the container runs.
    pub fn dev_container(&self) -> &DevContainer {
        &self.dev_container
    }

    /// Whether the definition file or its Dockerfile changed since [`Agents::up`] (e.g. the
    /// agent edited it).
    pub fn config_changed(&self) -> bool {
        self.source.changed()
    }

    /// Opens the dev container again, applying a changed definition (asking to approve it
    /// first, like [`Agents::up`]).
    pub fn refresh(self) -> Result<Session> {
        self.agents.up(self.kind, &self.args, &self.cwd)
    }
}

/// How a run's dev container is built: the options of `agency-dev-container <agent>`.
#[derive(Debug, Clone, Default, clap::Args)]
pub struct AgentArgs {
    /// Use dev container definition FILE instead of the workspace's
    #[arg(long, value_name = "FILE")]
    pub config: Option<PathBuf>,
    /// Rebuild the dev container image, pulling its base image and features again
    #[arg(long)]
    pub rebuild: bool,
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
