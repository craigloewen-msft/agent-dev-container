//! The agents agent-dev-container can run. Each is a subcommand, `agent-dev-container <name>`; add one by
//! writing a module like [`claude`] and listing it in [`ALL`].

mod claude;
mod copilot;
mod devin;

use crate::shim::quote;
use crate::Sandbox;
use std::path::Path;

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
    /// install `program`, typically with a dev container feature, which is suggested when
    /// another definition doesn't have it ([`Supported::installed_check`]).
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

impl Supported {
    /// Shell code that stops the run (exit code 127) when the container built from `config`
    /// doesn't have `program`, saying how to install it. It's checked in the container since
    /// an image, Dockerfile or lifecycle command can install it as well as a feature.
    pub fn installed_check(&self, config: &Path) -> String {
        let message = format!(
            "error: the dev container built from {} doesn't have {} (no `{}` command).\n{}",
            config.display(),
            self.title,
            self.program,
            self.install_advice()
        );
        format!(
            "command -v {} >/dev/null 2>&1 || {{ printf '%s\\n' {} >&2; exit 127; }}; ",
            quote(self.program),
            quote(&message)
        )
    }

    /// How to install `program`: with the features of the template, if it has any.
    fn install_advice(&self) -> String {
        let template: serde_json::Value = devcontainer_spec::from_jsonc(self.template).unwrap_or_default();
        let features: Vec<String> = template["features"]
            .as_object()
            .into_iter()
            .flatten()
            .map(|(feature, options)| format!("  \"{feature}\": {options}"))
            .collect();
        if features.is_empty() {
            return "Install it in that file, then run again and approve the change.".to_string();
        }
        format!(
            "To install it, add this to \"features\" in that file, then run again and approve the change:\n{}",
            features.join(",\n")
        )
    }
}

/// [`Supported::add_hint`].
pub type AddHint = fn(hint: String, sandbox: Sandbox, args: Vec<String>) -> (Sandbox, Vec<String>);

/// Every supported agent, in the order `--help` lists them.
pub const ALL: &[&Supported] = &[&claude::CLAUDE, &copilot::COPILOT, &devin::DEVIN];

/// The supported agent called `name`.
pub fn find(name: &str) -> Option<&'static Supported> {
    ALL.iter().copied().find(|s| s.name == name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_agent_is_reported_with_the_feature_that_installs_it() {
        let features = [
            ("claude", "ghcr.io/craigloewen-msft/devcontainer-claude-code/claude-code:1"),
            ("copilot", "ghcr.io/craigloewen-msft/devcontainer-copilot/copilot:1"),
            ("devin", "ghcr.io/craigloewen-msft/devcontainer-devin/devin:1"),
        ];
        assert_eq!(features.map(|(name, _)| name).as_slice(), ALL.iter().map(|a| a.name).collect::<Vec<_>>());
        for (name, feature) in features {
            let agent = find(name).unwrap();
            let check = agent.installed_check(Path::new(r"C:\src\app\devcontainer.json"));
            assert!(check.starts_with(&format!("command -v {} >", agent.program)), "{check}");
            assert!(check.contains(r"C:\src\app\devcontainer.json"), "{check}");
            assert!(check.contains(agent.title), "{check}");
            assert!(check.contains(&format!("\"{feature}\": {{")), "{check}");
        }
    }

    #[test]
    fn a_template_without_features_gives_general_advice() {
        let agent = Supported { template: r#"{ "image": "x" }"#, ..copilot::COPILOT };
        assert_eq!(agent.install_advice(), "Install it in that file, then run again and approve the change.");
    }

    #[test]
    fn the_definition_path_is_quoted_for_the_shell() {
        let check = copilot::COPILOT.installed_check(Path::new(r"C:\it's $(here)\devcontainer.json"));
        assert!(check.contains(r"C:\it'\''s $(here)\devcontainer.json"), "{check}");
    }
}
