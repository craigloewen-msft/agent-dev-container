//! Claude Code: `agent-dev-container claude`.

use super::Supported;
use crate::guard::Snapshot;
use crate::{log, HostConfig, Sandbox};
use std::path::Path;

pub const CLAUDE: Supported = Supported {
    name: "claude",
    title: "Claude Code",
    program: "claude",
    template: include_str!("claude.devcontainer.json"),
    hosts: &[],
    share_config,
    add_hint,
};

/// `claude` subcommands, which don't take a system prompt.
const SUBCOMMANDS: [&str; 8] =
    ["mcp", "config", "update", "doctor", "install", "setup-token", "plugin", "migrate-installer"];

fn add_hint(hint: String, sandbox: Sandbox, args: Vec<String>) -> (Sandbox, Vec<String>) {
    if args.first().is_some_and(|a| SUBCOMMANDS.contains(&a.as_str())) {
        return (sandbox, args);
    }
    (sandbox, ["--append-system-prompt".to_string(), hint].into_iter().chain(args).collect())
}

/// What Claude Code writes as it runs in `.claude` (folders end in `/`), including its sign-in
/// refresh locks, folders it makes and removes, and its update lock, which it can't update
/// without replacing when a run left one behind. The rest (settings, `CLAUDE.md`, plugins,
/// skills, commands, agents) is read-only in the container, since Claude Code on Windows runs
/// or follows it. So is `state/`: besides counters, it has the organization's cached settings
/// and consent for hooks and plugins.
const DATA: &[&str] = &[
    ".claude.json",
    ".credentials.json",
    ".last-cleanup",
    ".last-update-result.json",
    ".oauth_refresh.lock/",
    ".oauth_refresh.lock.owner",
    ".cloud_sessions_oauth_refresh.lock/",
    ".cloud_sessions_oauth_refresh.lock.owner",
    ".design_oauth_refresh.lock/",
    ".design_oauth_refresh.lock.owner",
    ".update.lock",
    "backups/",
    "cache/",
    "debug/",
    "downloads/",
    "file-history/",
    "history.jsonl",
    "ide/",
    "image-cache/",
    "logs/",
    "paste-cache/",
    "plans/",
    "projects/",
    "session-env/",
    "sessions/",
    "shell-snapshots/",
    "stats-cache.json",
    "statsig/",
    "telemetry/",
    "todos/",
];

/// What Claude Code on Windows runs or follows in `.claude`, created when missing so that the
/// container can't add it (see [`HostConfig::writable_only`]).
const SETTINGS: &[&str] =
    &["settings.json", "CLAUDE.md", "agents/", "commands/", "skills/", "output-styles/", "plugins/"];

const SETTINGS_ADVICE: &str = "Claude Code on Windows reads its settings, hooks, plugins and instructions there, \
                               so if you didn't make this change on Windows during the session, review it.";
const MCP_ADVICE: &str = "Claude Code on Windows starts the MCP servers named there, so if you didn't add them on \
                          Windows during the session, review them with `claude mcp list` and remove any you don't \
                          know with `claude mcp remove <name>`.";

/// Shares the Windows Claude Code config live: `%USERPROFILE%\.claude` and
/// `%USERPROFILE%\.claude.json` linked into the container user's home, or the folder in
/// `CLAUDE_CONFIG_DIR` when that is set on Windows. Only Claude Code's data is writable.
fn share_config(sandbox: Sandbox) -> Sandbox {
    match std::env::var_os("CLAUDE_CONFIG_DIR").filter(|dir| !dir.is_empty()) {
        Some(dir) => {
            log(&format!("Using the Claude Code config in {} (CLAUDE_CONFIG_DIR)", Path::new(&dir).display()));
            sandbox.config(
                HostConfig::dir(dir).env("CLAUDE_CONFIG_DIR").writable_only(DATA, SETTINGS, SETTINGS_ADVICE).watch(
                    ".claude.json",
                    mcp_servers,
                    MCP_ADVICE,
                ),
            )
        }
        None => {
            let home = HostConfig::home_dir(".claude").writable_only(DATA, SETTINGS, SETTINGS_ADVICE);
            match home.host_path() {
                Ok(path) if path.exists() => {
                    log(&format!("Using the Windows Claude Code config in {}", path.display()))
                }
                Ok(path) => {
                    log(&format!("No Claude Code config yet; setup in the container is saved to {}", path.display()))
                }
                Err(_) => {}
            }
            sandbox.config(home).config(HostConfig::home_file(".claude.json", "{}").watch("", mcp_servers, MCP_ADVICE))
        }
    }
}

/// The MCP server settings in `.claude.json` that Claude Code on Windows uses. Projects keyed
/// by a container path (`/mnt/c/…`) are left out: only runs in a container use them.
fn mcp_servers(file: &Path) -> Snapshot {
    const KEYS: [&str; 4] =
        ["mcpServers", "enabledMcpjsonServers", "enableAllProjectMcpServers", "hasTrustDialogAccepted"];
    let Ok(json) = std::fs::read(file) else { return Snapshot::new() };
    let Ok(json) = serde_json::from_slice::<serde_json::Value>(&json) else {
        return Snapshot::from([("(its contents)".to_string(), "not valid JSON".to_string())]);
    };
    let mut parts = Snapshot::new();
    if let Some(servers) = json.get("mcpServers") {
        parts.insert("mcpServers".into(), servers.to_string());
    }
    for (project, settings) in json.get("projects").and_then(|p| p.as_object()).into_iter().flatten() {
        if project.starts_with('/') {
            continue;
        }
        for key in KEYS {
            if let Some(value) = settings.get(key) {
                parts.insert(format!("{key} of project {project}"), value.to_string());
            }
        }
    }
    parts
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A run that ends mid-update leaves `.update.lock` behind. Shared read-only, Claude Code
    /// can't replace it, and `claude update` fails with "Another Claude process is updating".
    #[test]
    fn a_leftover_update_lock_is_writable_but_state_is_not() {
        let dir = std::env::temp_dir().join(format!("agent-dev-container-update-lock-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("state")).unwrap();
        std::fs::write(dir.join(".update.lock"), "31").unwrap();
        let prepared = HostConfig::dir(&dir).writable_only(DATA, SETTINGS, SETTINGS_ADVICE).prepare();
        let _ = std::fs::remove_dir_all(&dir);
        let readonly = prepared.unwrap().readonly;
        let shared_readonly = |name: &str| readonly.iter().any(|path| Path::new(path).ends_with(name));
        assert!(shared_readonly("state"), "state/ is writable in the container: {readonly:?}");
        assert!(!shared_readonly(".update.lock"), ".update.lock is read-only in the container: {readonly:?}");
    }
}
