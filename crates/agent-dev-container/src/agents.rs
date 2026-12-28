//! Runs [supported agents](crate::supported) in dev containers built from a workspace's dev
//! container definition (`devcontainer.json`).
//!
//! [`Agents::up`] finds the workspace of the current folder and its definition (creating
//! one from the supported agent's template if there's none), asks the user to approve it
//! when it changed (nothing in a definition is used before that) and builds it, into the
//! image store the run uses, which the session holds until it ends. Every run gets a fresh
//! container, deleted when the run ends. The definition's previous images are removed
//! ([`images`](crate::images)).

use crate::devcontainer::{self, Approvals, BuildOptions, Checked, Config, DevContainer, Messages, Source};
use crate::paths::Access;
use crate::supported::Supported;
use crate::{images, paths, shim, Error, Result, Sandbox};
use std::io::{BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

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
    /// base image and features again, and installs the features again.
    pub fn up(&self, kind: &'static Supported, args: &AgentArgs, cwd: &Path) -> Result<Session> {
        let cwd = PathBuf::from(paths::host_path(cwd)?);
        let config_arg = args
            .config
            .as_ref()
            .map(|c| std::path::absolute(cwd.join(c)).map_err(|e| Error::io(format!("resolving {}", c.display()), e)))
            .transpose()?;
        let workspace = Config::workspace_folder(&cwd)?;
        if let Some(path) = &config_arg {
            paths::refuse_network(path, paths::chosen_folder(path, &workspace))?;
        }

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
        let (dev_container, store) = self.build(&used, &workspace, args.rebuild, None)?;

        Ok(Session { agents: self.clone(), kind, workspace, source: current, dev_container, store })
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
    /// and installing it all again if `rebuild`, into image store `store`, else into
    /// one leased for it ([`images::Store::lease`]), which is returned with it.
    fn build(
        &self,
        used: &Source,
        workspace: &Path,
        rebuild: bool,
        store: Option<Arc<images::Store>>,
    ) -> Result<(DevContainer, Arc<images::Store>)> {
        let config = Config::from_source(used, workspace)?;
        for warning in config.warnings() {
            self.messages.warn(warning);
        }
        let data = devcontainer::data_dir();
        let writable =
            config.shares.iter().filter(|(_, access)| *access == Access::ReadWrite).map(|(p, _)| p.as_path());
        if let Some(folder) = std::iter::once(config.workspace()).chain(writable).find(|f| paths::is_within(f, &data)) {
            self.messages.warn(&format!(
                "{} is shared read-write and contains {}, where approved definitions are kept, so the agent \
                 can approve its own changes",
                folder.display(),
                data.display()
            ));
        }
        let store = match store {
            Some(store) => store,
            None => {
                let volumes: Vec<&str> = config.volumes.iter().map(|v| v.name.as_str()).collect();
                Arc::new(images::Store::lease(Some(&self.messages), &volumes)?)
            }
        };
        let rebuilt = if rebuild {
            Some(images::Rebuilt::now(devcontainer::dockerfile_id(&config)?))
        } else {
            images::rebuilt(config.path())
        };
        let dev_container = devcontainer::build(
            &config,
            &BuildOptions {
                image_name: images::IMAGE_NAME,
                rebuild,
                rebuilt: rebuilt.as_ref(),
                store: Some(&store),
                messages: &self.messages,
            },
        )?;
        self.prune(&dev_container, rebuilt.filter(|_| rebuild));
        Ok((dev_container, store))
    }

    /// Records `dev_container`'s image as its definition's current one (and `rebuilt`, if it was
    /// just rebuilt), and removes the images no definition uses anymore: their tars now, and
    /// from the `wslc` build store in the background. A failure only warns. Interrupted builds
    /// and old shims are removed too.
    fn prune(&self, dev_container: &DevContainer, rebuilt: Option<images::Rebuilt>) {
        devcontainer::remove_interrupted_builds();
        shim::remove_old();
        let base = Some(dev_container.base_image());
        let retained = match images::record(dev_container.config(), dev_container.image(), base, rebuilt) {
            Ok(retained) => retained,
            Err(e) => {
                self.messages.warn(&format!("could not record the image, so old images aren't removed: {e}"));
                return;
            }
        };
        images::prune_tars(&retained, &self.messages);
        let session = std::env::var("WSLC_SESSION").ok().filter(|s| !s.is_empty());
        std::thread::spawn(move || images::prune_store(session.as_deref(), None, &retained));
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
    /// The image store its image is in (or imported into), held for its runs and rebuilds.
    store: Arc<images::Store>,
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
            .store(self.store.clone())
            .attachable(&self.workspace, self.kind.name))
    }

    /// What the container runs.
    pub fn dev_container(&self) -> &DevContainer {
        &self.dev_container
    }

    /// Whether the definition file, its Dockerfile or a file its image build reads changed since
    /// [`Agents::up`] (e.g. the agent edited it).
    pub fn config_changed(&self) -> bool {
        self.source.changed(&self.workspace)
    }

    /// Applies a definition changed during the session for the next run, asking to approve
    /// it first like [`Agents::up`]: if approved, its image is built into the image store the
    /// session used, so a next run there starts without importing it; if declined, the
    /// approved version is written back over the change. Nothing is started.
    pub fn apply_change(&self) -> Result<Change> {
        let current = Source::read(&self.source.config, &self.workspace)?;
        match self.agents.approve(self.kind, &current, &self.workspace)? {
            Checked::Unchanged => Ok(Change::Unchanged),
            Checked::Approved => {
                self.agents.build(&current, &self.workspace, false, Some(self.store.clone()))?;
                Ok(Change::Built)
            }
            Checked::Declined(approved) => {
                approved.restore(&self.workspace)?;
                let restored = Source::read(&approved.config, &self.workspace)?.same(&approved);
                Ok(if restored { Change::Discarded } else { Change::NotUsed })
            }
            Checked::Kept(_) => Ok(Change::NotReviewed),
        }
    }
}

/// What [`Session::apply_change`] did.
#[derive(Debug, PartialEq, Eq)]
pub enum Change {
    /// Nothing that matters changed (e.g. only comments or formatting).
    Unchanged,
    /// The change was approved and its image built for the next run.
    Built,
    /// The change was declined and the definition restored to the approved version.
    Discarded,
    /// The change was declined, but some of it is still on disk (build context files aren't
    /// restored); it isn't used, and reviewed again on the next run.
    NotUsed,
    /// There was no terminal to ask on; the change is reviewed on the next run.
    NotReviewed,
}

/// How a run's dev container is built: the options of `agent-dev-container <agent>`.
#[derive(Debug, Clone, Default, clap::Args)]
pub struct AgentArgs {
    /// Use dev container definition FILE instead of the workspace's
    #[arg(long, value_name = "FILE")]
    pub config: Option<PathBuf>,
    /// Rebuild the dev container image: pull its base image and features again, and reinstall them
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
