//! Claude Code: `agency-dev-container claude`.

use super::Supported;
use crate::{log, HostConfig, Sandbox};
use std::path::Path;

pub const CLAUDE: Supported = Supported {
    name: "claude",
    title: "Claude Code",
    program: "claude",
    template: include_str!("claude.devcontainer.json"),
    continue_args: &["--continue"],
    share_config,
    add_hint,
};

/// `claude` subcommands, which don't take a system prompt.
const SUBCOMMANDS: [&str; 8] = ["mcp", "config", "update", "doctor", "install", "setup-token", "plugin", "migrate-installer"];

fn add_hint(hint: String, args: Vec<String>) -> Vec<String> {
    if args.first().is_some_and(|a| SUBCOMMANDS.contains(&a.as_str())) {
        return args;
    }
    ["--append-system-prompt".to_string(), hint].into_iter().chain(args).collect()
}

/// Shares the Windows Claude Code config live: `%USERPROFILE%\.claude` and
/// `%USERPROFILE%\.claude.json` linked into the container user's home, or the folder in
/// `CLAUDE_CONFIG_DIR` when that is set on Windows.
fn share_config(sandbox: Sandbox) -> Sandbox {
    match std::env::var_os("CLAUDE_CONFIG_DIR").filter(|dir| !dir.is_empty()) {
        Some(dir) => {
            log(&format!("Using the Claude Code config in {} (CLAUDE_CONFIG_DIR)", Path::new(&dir).display()));
            sandbox.config(HostConfig::dir(dir).env("CLAUDE_CONFIG_DIR"))
        }
        None => {
            let home = HostConfig::home_dir(".claude");
            match home.host_path() {
                Ok(path) if path.exists() => log(&format!("Using the Windows Claude Code config in {}", path.display())),
                Ok(path) => log(&format!("No Claude Code config yet; setup in the container is saved to {}", path.display())),
                Err(_) => {}
            }
            sandbox.config(home).config(HostConfig::home_file(".claude.json", "{}"))
        }
    }
}
