//! The agents agent-dev-container can run. Each is a subcommand, `agent-dev-container <name>`; add one by
//! writing a module like [`claude`] and listing it in [`ALL`].

mod claude;
mod copilot;
mod devin;

use crate::Sandbox;

/// An agent CLI agent-dev-container runs in dev containers.
#[derive(Debug)]
pub struct Supported {
    /// Its subcommand (`agent-dev-container claude`).
    pub name: &'static str,
    /// What it is, for messages and help: "Claude Code".
    pub title: &'static str,
    /// The command it runs in the container.
    pub program: &'static str,
    /// The `devcontainer.json` (with comments) written to a workspace that has none. It must
    /// install `program`, typically with a dev container feature.
    pub template: &'static str,
    /// The hosts (on port 443) it needs besides those every run can reach (Anthropic, GitHub
    /// and npm, see the sandbox's allowlist).
    pub hosts: &'static [&'static str],
    /// Shares the user's Windows config for the agent into `sandbox`.
    pub share_config: fn(sandbox: Sandbox) -> Sandbox,
    /// Gives the agent `hint` (where its dev container definition is and how to change it):
    /// returns its arguments with the hint added, e.g. as a system prompt, and `sandbox`, e.g.
    /// with the hint written to a file it reads ([`Sandbox::home_file`]).
    pub add_hint: AddHint,
}

/// [`Supported::add_hint`].
pub type AddHint = fn(hint: String, sandbox: Sandbox, args: Vec<String>) -> (Sandbox, Vec<String>);

/// Every supported agent, in the order `--help` lists them.
pub const ALL: &[&Supported] = &[&claude::CLAUDE, &copilot::COPILOT, &devin::DEVIN];

/// The supported agent called `name`.
pub fn find(name: &str) -> Option<&'static Supported> {
    ALL.iter().copied().find(|s| s.name == name)
}
