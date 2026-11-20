//! The agents agency-dev-container can run. Each is a subcommand, `agency-dev-container <name>`; add one by
//! writing a module like [`claude`] and listing it in [`ALL`].

mod claude;

use crate::Sandbox;

/// An agent CLI agency-dev-container runs in agent dev containers.
#[derive(Debug)]
pub struct Supported {
    /// Its subcommand (`agency-dev-container claude`), also recorded with each of its agent dev containers.
    pub name: &'static str,
    /// What it is, for messages and help: "Claude Code".
    pub title: &'static str,
    /// The command it runs in the container.
    pub program: &'static str,
    /// The `devcontainer.json` (with comments) written to a workspace that has none. It must
    /// install `program`, typically with a dev container feature.
    pub template: &'static str,
    /// Arguments that continue the last conversation, for the run after the container was
    /// recreated because the definition changed.
    pub continue_args: &'static [&'static str],
    /// Shares the user's Windows config for the agent into `sandbox`. It must be the same
    /// on every run, since an agent dev container's shares are fixed when it's created.
    pub share_config: fn(sandbox: Sandbox) -> Sandbox,
    /// The agent's arguments with `hint` (where its dev container definition is and how to
    /// change it) added, e.g. as a system prompt.
    pub add_hint: fn(hint: String, args: Vec<String>) -> Vec<String>,
}

/// Every supported agent, in the order `--help` lists them.
pub const ALL: &[&Supported] = &[&claude::CLAUDE];

/// The supported agent called `name`.
pub fn find(name: &str) -> Option<&'static Supported> {
    ALL.iter().copied().find(|s| s.name == name)
}
