//! GitHub Copilot CLI: `agent-dev-container copilot`.

use super::Supported;
use crate::guard::Snapshot;
use crate::{log, HostConfig, Sandbox};
use std::path::Path;

pub const COPILOT: Supported = Supported {
    name: "copilot",
    title: "GitHub Copilot CLI",
    program: "copilot",
    template: include_str!("copilot.devcontainer.json"),
    hosts: HOSTS,
    share_config,
    add_hint,
};

/// Copilot's API (one host per plan), telemetry and experiments, from
/// <https://docs.github.com/en/copilot/reference/copilot-allowlist-reference>. Sign-in and
/// the GitHub API are on the hosts every run can reach.
const HOSTS: &[&str] = &[
    "api.githubcopilot.com",
    "api.individual.githubcopilot.com",
    "api.business.githubcopilot.com",
    "api.enterprise.githubcopilot.com",
    "telemetry.individual.githubcopilot.com",
    "telemetry.business.githubcopilot.com",
    "telemetry.enterprise.githubcopilot.com",
    "copilot-proxy.githubusercontent.com",
    "origin-tracker.githubusercontent.com",
    "copilot-telemetry.githubusercontent.com",
    "collector.github.com",
    "default.exp-tas.com",
];

/// Where the hint goes, outside the shared config: Copilot has no system prompt option, but
/// takes the instructions files (`.github/instructions/*.instructions.md`) of every folder in
/// `COPILOT_CUSTOM_INSTRUCTIONS_DIRS`; one that applies to every file (`applyTo: "**"`) is
/// in every session. (An `AGENTS.md` there is only read for files in that folder.)
const HINT_DIR: &str = ".agent-dev-container/copilot";

fn add_hint(hint: String, sandbox: Sandbox, args: Vec<String>) -> (Sandbox, Vec<String>) {
    let sandbox = sandbox
        .home_file(
            format!("{HINT_DIR}/.github/instructions/agent-dev-container.instructions.md"),
            format!("---\napplyTo: \"**\"\n---\n{hint}\n"),
        )
        .env("COPILOT_CUSTOM_INSTRUCTIONS_DIRS", format!("~/{HINT_DIR}"));
    (sandbox, args)
}

/// What Copilot writes as it runs in its folder (folders end in `/`): its state
/// (`config.json`: trusted folders, accounts, plugins, see [`security_settings`]), the tool
/// approvals it remembers per folder, history, sessions, logs, telemetry and the lock files it
/// keeps next to the files they guard. The rest is read-only in the container, since Copilot on
/// Windows runs or follows it: settings, MCP servers, instructions, agents, skills, hooks,
/// plugins and their data, and the certificate of its credential proxy. So is
/// `session-store.db`, its index of sessions: a SQLite database, which can't be written from
/// Windows and containers at once (SQLite's locks and shared memory don't work across the
/// share), so sessions in the container aren't searchable from Windows (they're still in
/// `session-state/`).
const DATA: &[&str] = &[
    "config.json",
    "permissions-config.json",
    "command-history-state.json",
    "open-sessions-state.json",
    "session-state/",
    "sidebar-sessions-state/",
    "logs/",
    "telemetry/",
    "*.lock",
];

/// What Copilot on Windows runs or follows in its folder, created when missing so that the
/// container can't add it (see [`HostConfig::writable_only`]). `session-store.db` is here so
/// that the container doesn't make it (an empty file is an empty database). So is `cache/`,
/// where Copilot on Linux (unlike on Windows) caches the settings that administrators manage:
/// it fetches them again when it can't save them.
const SETTINGS: &[&str] = &[
    "settings.json",
    "mcp-config.json",
    "copilot-instructions.md",
    "instructions/",
    "agents/",
    "skills/",
    "hooks/",
    "installed-plugins/",
    "plugin-data/",
    "session-store.db",
    "cache/",
];

const SETTINGS_ADVICE: &str = "GitHub Copilot CLI on Windows reads its settings, MCP servers, instructions, skills, \
                               hooks and plugins there, so if you didn't make this change on Windows during the \
                               session, review it.";
const CONFIG_ADVICE: &str = "GitHub Copilot CLI on Windows loads the plugins and trusts the folders listed there, \
                             so if you didn't change them on Windows during the session, review them in config.json.";
const PERMISSIONS_ADVICE: &str = "GitHub Copilot CLI on Windows runs the tools approved there without asking, so if \
                                  you didn't approve them on Windows during the session, review \
                                  permissions-config.json.";

/// Shares the Windows Copilot config live: `%USERPROFILE%\.copilot`, linked at `~/.copilot`,
/// or the folder in `COPILOT_HOME` when that is set on Windows. Only Copilot's data is
/// writable. Copilot on Windows keeps its sign-in in the Windows Credential Manager, which the
/// container can't reach, so the account it last signed in with is passed in
/// `COPILOT_GITHUB_TOKEN` ([`windows_token`]).
fn share_config(sandbox: Sandbox) -> Sandbox {
    let config = match std::env::var_os("COPILOT_HOME").filter(|dir| !dir.is_empty()) {
        Some(dir) => HostConfig::dir(dir).env("COPILOT_HOME"),
        None => HostConfig::home_dir(".copilot"),
    };
    let config = config
        .writable_only(DATA, SETTINGS, SETTINGS_ADVICE)
        .watch("config.json", security_settings, CONFIG_ADVICE)
        .watch("permissions-config.json", tool_approvals, PERMISSIONS_ADVICE);
    let Ok(dir) = config.host_path() else { return sandbox.config(config) };
    create_mcp_config(&dir);
    if dir.exists() {
        log(&format!("Using the Windows GitHub Copilot CLI config in {}", dir.display()));
    } else {
        log(&format!("No GitHub Copilot CLI config yet; setup in the container is saved to {}", dir.display()));
    }
    let sandbox = sandbox.config(config);
    match windows_token(&dir) {
        Some((login, token)) => {
            log(&format!("Signing in as {login}, the account GitHub Copilot CLI on Windows uses"));
            sandbox.env("COPILOT_GITHUB_TOKEN", token)
        }
        None => {
            log("GitHub Copilot CLI isn't signed in on Windows: sign in there (`copilot login`), or with /login in the \
                 container");
            sandbox
        }
    }
}

/// Creates an empty `mcp-config.json` in `dir` when there's none: Copilot rejects the `{}`
/// that [`HostConfig::writable_only`] would create. (Failures show when the run creates it.)
fn create_mcp_config(dir: &Path) {
    use std::io::Write;
    let file = dir.join("mcp-config.json");
    if file.exists() || std::fs::create_dir_all(dir).is_err() {
        return;
    }
    if let Ok(mut file) = std::fs::OpenOptions::new().write(true).create_new(true).open(file) {
        let _ = file.write_all(b"{\n  \"mcpServers\": {}\n}\n");
    }
}

/// The login and token of the github.com account Copilot on Windows last signed in with
/// (`lastLoggedInUser` in `config.json`), from the Windows Credential Manager.
fn windows_token(dir: &Path) -> Option<(String, String)> {
    let config: serde_json::Value = read_json(&dir.join("config.json"))?.ok()?;
    let user = config.get("lastLoggedInUser")?;
    let host = user.get("host")?.as_str()?;
    let login = user.get("login")?.as_str()?;
    if host != "https://github.com" {
        return None;
    }
    let token = [format!("{host}:{login}.copilot-cli"), format!("{host}:{login}:github.copilot-cli")]
        .iter()
        .find_map(|target| credential(target))?;
    Some((login.to_string(), token))
}

/// The secret of generic Windows credential `target`: UTF-16 text, as Copilot saves it, or
/// UTF-8.
fn credential(target: &str) -> Option<String> {
    use windows_sys::Win32::Security::Credentials::{CredFree, CredReadW, CREDENTIALW, CRED_TYPE_GENERIC};
    let target: Vec<u16> = target.encode_utf16().chain([0]).collect();
    let mut found: *mut CREDENTIALW = std::ptr::null_mut();
    // SAFETY: `target` is NUL-terminated; on success `found` points to a credential that
    // CredReadW allocated, read here and then freed.
    let blob = unsafe {
        if CredReadW(target.as_ptr(), CRED_TYPE_GENERIC, 0, &mut found) == 0 {
            return None;
        }
        let cred = &*found;
        let blob = if cred.CredentialBlob.is_null() {
            Vec::new()
        } else {
            std::slice::from_raw_parts(cred.CredentialBlob, cred.CredentialBlobSize as usize).to_vec()
        };
        CredFree(found.cast());
        blob
    };
    let text = if blob.len() % 2 == 0 && blob.iter().skip(1).step_by(2).all(|&b| b == 0) {
        String::from_utf16(&blob.as_chunks::<2>().0.iter().map(|&c| u16::from_le_bytes(c)).collect::<Vec<_>>()).ok()?
    } else {
        String::from_utf8(blob).ok()?
    };
    let text = text.trim_end_matches('\0').trim().to_string();
    (!text.is_empty()).then_some(text)
}

/// The settings in Copilot's `config.json` that Copilot on Windows follows: the folders it
/// trusts (whose hooks, MCP servers and plugins it loads), its plugins and marketplaces.
/// Folders in the container (`/mnt/c/…`) are left out: only runs in a container use them.
fn security_settings(file: &Path) -> Snapshot {
    const KEYS: [&str; 4] = ["installedPlugins", "marketplaces", "knownMarketplaces", "extraKnownMarketplaces"];
    let Some(json) = read_json(file) else { return Snapshot::new() };
    let Ok(json) = json else { return not_json() };
    let mut parts: Snapshot =
        KEYS.iter().filter_map(|&key| Some((key.to_string(), json.get(key)?.to_string()))).collect();
    for folder in json.get("trustedFolders").and_then(|f| f.as_array()).into_iter().flatten() {
        let folder = folder.as_str().map_or_else(|| folder.to_string(), str::to_string);
        if !folder.starts_with('/') {
            parts.insert(format!("trusted folder {folder}"), String::new());
        }
    }
    parts
}

/// The tool approvals in `permissions-config.json`, per folder. Folders in the container are
/// left out, as in [`security_settings`].
fn tool_approvals(file: &Path) -> Snapshot {
    let Some(json) = read_json(file) else { return Snapshot::new() };
    let Ok(json) = json else { return not_json() };
    let mut parts = Snapshot::new();
    for (key, value) in json.as_object().into_iter().flatten() {
        match value.as_object().filter(|_| key == "locations") {
            Some(locations) => {
                for (folder, approvals) in locations.iter().filter(|(folder, _)| !folder.starts_with('/')) {
                    parts.insert(format!("approvals for {folder}"), approvals.to_string());
                }
            }
            None => {
                parts.insert(key.clone(), value.to_string());
            }
        }
    }
    parts
}

/// File `file` (JSON, with comments: Copilot heads `config.json` with some), if there is one.
fn read_json(file: &Path) -> Option<serde_json::Result<serde_json::Value>> {
    let text = std::fs::read_to_string(file).ok()?;
    Some(devcontainer_spec::from_jsonc(&text))
}

fn not_json() -> Snapshot {
    Snapshot::from([("(its contents)".to_string(), "not valid JSON".to_string())])
}
