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
        let used = match self.approve(kind, &current, &workspace)? {
            Checked::Unchanged | Checked::Approved => current.clone(),
            Checked::Declined(approved) => {
                self.messages.info("Not approved; using the version approved before");
                approved
            }
            Checked::Kept(approved) => approved,
        };
        let dev_container = self.build(&used, &workspace, args.rebuild)?;

        Ok(Session {
            agents: self.clone(),
            kind,
            workspace,
            source: current,
            dev_container,
        })
    }

    /// Asks the user to approve definition `current` of host folder `workspace` if it isn't
    /// the approved version (see [`devcontainer::approval::check`]). A definition that can't
    /// run is reported as it is, before it's reviewed.
    fn approve(&self, kind: &Supported, current: &Source, workspace: &Path) -> Result<Checked> {
        Config::from_source(current, workspace)?;
        let interactive = std::io::stdin().is_terminal() && std::io::stderr().is_terminal();
        devcontainer::approval::check(
            &self.approvals,
            current,
            kind.template,
            workspace,
            &self.messages,
            &mut |review| {
                if !interactive {
                    return None;
                }
                self.messages.info(review);
                Some(ask("Approve it? [y/N] ").is_some_and(|a| a == "y" || a == "yes"))
            },
        )
    }

    /// Builds the image of (approved) definition `used` of host folder `workspace`, pulling
    /// its base image and features again if `rebuild`.
    fn build(&self, used: &Source, workspace: &Path, rebuild: bool) -> Result<DevContainer> {
        let config = Config::from_source(used, workspace)?;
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
                rebuild,
                messages: &self.messages,
            },
        )?;
        self.prune(&dev_container);
        Ok(dev_container)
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
    /// The host folder the definition is for.
    workspace: PathBuf,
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
        Ok(self
            .dev_container
            .sandbox(cwd)?
            .progress(self.agents.messages.clone(), start)
            .attachable(&self.workspace, self.kind.name))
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

    /// Applies a definition changed during the session for the next run, asking to approve
    /// it first like [`Agents::up`]: if approved, its image is built and the container
    /// prepared for a run in `cwd` ([`Session::prepare`]); if declined, the approved version
    /// is written back over the change.
    pub fn apply_change(&self, cwd: &Path) -> Result<Change> {
        let current = Source::read(&self.source.config, &self.workspace)?;
        match self.agents.approve(self.kind, &current, &self.workspace)? {
            Checked::Unchanged => Ok(Change::Unchanged),
            Checked::Approved => {
                let dev_container = self.agents.build(&current, &self.workspace, false)?;
                Ok(Change::Built { prepared: self.prepare(&dev_container, cwd) })
            }
            Checked::Declined(approved) => {
                approved.restore()?;
                Ok(Change::Discarded)
            }
            Checked::Kept(_) => Ok(Change::NotReviewed),
        }
    }

    /// Readies `dev_container` for the next run in `cwd`, so it starts as fast as it can:
    /// starts it once, in the image store the next run will use, so MXC imports its image
    /// there and its create commands run (filling the workspace and volumes), then deletes
    /// it. Says whether that worked; a failure only warns, and the next run does it.
    fn prepare(&self, dev_container: &DevContainer, cwd: &Path) -> bool {
        let messages = &self.agents.messages;
        let since = std::time::Instant::now();
        let start = format!("Preparing the dev container for the next run: starting it from {}", dev_container.image());
        let result = dev_container
            .prepare_sandbox(cwd)
            .and_then(|sandbox| sandbox.progress(messages.clone(), start).run("true"));
        match result {
            Ok(0) => {
                messages.success(&format!("Prepared the dev container in {}", devcontainer::elapsed(since)));
                true
            }
            Ok(code) => {
                messages.warn(&format!("preparing the dev container failed (exit code {code}); the next run sets it up"));
                false
            }
            Err(e) => {
                messages.warn(&format!("could not prepare the dev container ({e}); the next run sets it up"));
                false
            }
        }
    }
}

/// What [`Session::apply_change`] did.
#[derive(Debug, PartialEq, Eq)]
pub enum Change {
    /// Nothing that matters changed (e.g. only comments or formatting).
    Unchanged,
    /// The change was approved and its image built for the next run; `prepared` if the
    /// image was also imported and the create commands run ([`Session::prepare`]).
    Built { prepared: bool },
    /// The change was declined and the definition restored to the approved version.
    Discarded,
    /// There was no terminal to ask on; the change is reviewed on the next run.
    NotReviewed,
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
