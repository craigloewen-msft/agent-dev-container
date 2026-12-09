//! Devin CLI (Cognition): `agent-dev-container devin`.

use super::Supported;
use crate::guard::Snapshot;
use crate::{log, HostConfig, Sandbox};
use owo_colors::OwoColorize;
use std::path::{Path, PathBuf};

pub const DEVIN: Supported = Supported {
    name: "devin",
    title: "Devin",
    program: "devin",
    template: include_str!("devin.devcontainer.json"),
    hosts: HOSTS,
    share_config,
    add_hint,
};

/// Devin's API and sign-in (Devin accounts, and Windsurf accounts through the Codeium
/// servers). Not its installer and update hosts (`cli.devin.ai`, `static.devin.ai`): the
/// image installs it, and it isn't updated in the container.
const HOSTS: &[&str] = &[
    "api.devin.ai",
    "app.devin.ai",
    "auth.devin.ai",
    "server.codeium.com",
    "api.codeium.com",
    "unleash.codeium.com",
    "auth.windsurf.com",
    "register.windsurf.com",
    "server.self-serve.windsurf.com",
    "web-backend.windsurf.com",
];

/// Where the hint goes: Devin has no system prompt option, but reads every rule in
/// `~/.devin/rules` (outside the shared config) in every session.
const HINT_FILE: &str = ".devin/rules/agent-dev-container.md";

fn add_hint(hint: String, sandbox: Sandbox, args: Vec<String>) -> (Sandbox, Vec<String>) {
    let rule = format!(
        "---\ntrigger: always_on\ndescription: The dev container this session runs in (from agent-dev-container)\n---\n\n\
         {hint}\n"
    );
    (sandbox.home_file(HINT_FILE, rule), args)
}

/// What Devin writes as it runs in its folder (folders end in `/`): its sign-in, its settings
/// file (it saves the theme, pinned models and key bindings there), `mcp/` (MCP servers'
/// sign-ins) and `cli/` (sessions, logs, the daemon's socket, update state and the plugin
/// cache, whose `plugins/` is read-only, see [`SETTINGS`]). The rest (MCP servers, global
/// rules, skills, subagents) is read-only in the container, since Devin on Windows runs or
/// follows it.
const DATA: &[&str] = &["config.json", "credentials.toml", "mcp/", "cli/"];

/// What Devin on Windows runs or follows in its folder, created when missing so that the
/// container can't add it (see [`HostConfig::writable_only`]). `cli/plugins/` holds the
/// installed plugins (hooks, MCP servers, skills).
const SETTINGS: &[&str] = &["mcp_config.json", "AGENTS.md", "AGENT.md", "skills/", "agents/", "cli/plugins/"];

const SETTINGS_ADVICE: &str = "Devin on Windows reads its MCP servers, rules, skills and plugins there, so if you \
                               didn't make this change on Windows during the session, review it.";
const CONFIG_ADVICE: &str = "Devin on Windows runs the hooks and follows the permissions and proxy set there, so if \
                             you didn't change them on Windows during the session, review them in config.json.";

/// Shares the Windows Devin config live: `%APPDATA%\devin`, where Devin on Windows keeps both
/// its settings and its data, linked at both of the places Devin on Linux keeps them
/// (`~/.config/devin` and `~/.local/share/devin`). Only Devin's data is writable. Devin keeps
/// its sessions in its [`SESSION_STORE`] there, in the container and on Windows.
fn share_config(sandbox: Sandbox) -> Sandbox {
    let Some(dir) = std::env::var_os("APPDATA").filter(|d| !d.is_empty()).map(|d| PathBuf::from(d).join("devin"))
    else {
        log("APPDATA is not set, so the Windows Devin config isn't shared");
        return sandbox;
    };
    if dir.exists() {
        log(&format!("Using the Windows Devin config in {}", dir.display()));
    } else {
        log(&format!("No Devin config yet; setup in the container is saved to {}", dir.display()));
    }
    use_session_store(&dir.join("config.json"));
    sandbox.env("DEVIN_SESSION_STORE", SESSION_STORE).config(
        HostConfig::dir(dir)
            .link(".config/devin")
            .link(".local/share/devin")
            .writable_only(DATA, SETTINGS, SETTINGS_ADVICE)
            .watch("config.json", security_settings, CONFIG_ADVICE),
    )
}

/// Devin's session store that works in the shared folder. Its other one, `sqlite` (the
/// default), keeps every session in one SQLite database (`cli/sessions.db`), which can't be
/// written from Windows and containers at once: SQLite's locks and shared memory don't work
/// across the share. `files` keeps each session in its own folder in `cli/sessions/` (and
/// imports the database once). The container uses it through `DEVIN_SESSION_STORE`.
const SESSION_STORE: &str = "files";

/// Sets [`SESSION_STORE`] in Devin's settings file `config` too, so Devin on Windows keeps its
/// sessions in the same place as the container. A missing file is left for Devin to create
/// (the next run sets it); one that sets another store, or isn't plain JSON, is warned about.
fn use_session_store(config: &Path) {
    let Ok(text) = std::fs::read_to_string(config) else { return };
    let warn = |message: String| log(&format!("{} {message}", "warning:".yellow().bold()));
    match with_session_store(&text) {
        StoreSetting::Missing(updated) => {
            let temp = config.with_extension("json.agent-dev-container");
            match std::fs::write(&temp, updated).and_then(|()| std::fs::rename(&temp, config)) {
                Ok(()) => log(&format!(
                    "Set \"session_store\": \"{SESSION_STORE}\" in {}, so Devin on Windows and in containers \
                     keep their sessions in files that can be shared",
                    config.display()
                )),
                Err(e) => {
                    let _ = std::fs::remove_file(&temp);
                    warn(format!(
                        "could not set \"session_store\": \"{SESSION_STORE}\" in {}: {e}; Devin on Windows \
                         keeps its sessions apart from the container's",
                        config.display()
                    ));
                }
            }
        }
        StoreSetting::Set(store) if store == SESSION_STORE => {}
        StoreSetting::Set(store) => warn(format!(
            "{} sets \"session_store\" to {store}, so Devin on Windows keeps its sessions apart from the \
             container's (which uses \"{SESSION_STORE}\"); set it to \"{SESSION_STORE}\" to share them",
            config.display()
        )),
        StoreSetting::NotJson => warn(format!(
            "{} isn't plain JSON, so it wasn't changed; add \"session_store\": \"{SESSION_STORE}\" to it to share \
             sessions between Devin on Windows and the container",
            config.display()
        )),
    }
}

/// What `config.json` says about the session store.
#[derive(Debug, PartialEq)]
enum StoreSetting {
    /// Nothing: the file with it set to [`SESSION_STORE`].
    Missing(String),
    /// The store it sets.
    Set(String),
    /// It isn't a plain JSON object (it may have comments), so it isn't changed.
    NotJson,
}

/// Reads the session store setting in `config.json` text, adding [`SESSION_STORE`] first in
/// its object when it has none, and keeping the rest of the text as it is.
fn with_session_store(text: &str) -> StoreSetting {
    let Ok(serde_json::Value::Object(settings)) = serde_json::from_str(text) else { return StoreSetting::NotJson };
    if let Some(store) = settings.get("session_store") {
        return StoreSetting::Set(store.as_str().map_or_else(|| store.to_string(), str::to_string));
    }
    let Some(brace) = text.find('{') else { return StoreSetting::NotJson };
    let (head, rest) = text.split_at(brace + 1);
    let comma = if settings.is_empty() { "" } else { "," };
    // Pretty-printed: on its own line, indented like the next one.
    let blank = &rest[..rest.len() - rest.trim_start_matches([' ', '\t', '\r', '\n']).len()];
    let lead = if blank.contains('\n') { blank } else { "" };
    StoreSetting::Missing(format!("{head}{lead}\"session_store\": \"{SESSION_STORE}\"{comma}{rest}"))
}

/// The settings in Devin's `config.json` that Devin on Windows runs or that loosen it: hooks,
/// permissions, proxy, sandbox, imports and (in older versions) MCP servers. The config file
/// allows comments, so one that isn't plain JSON is compared whole.
fn security_settings(file: &Path) -> Snapshot {
    const KEYS: [&str; 8] = [
        "hooks",
        "permissions",
        "permission_mode",
        "local_tools_bypass_permissions",
        "proxy",
        "sandbox",
        "read_config_from",
        "mcpServers",
    ];
    let Ok(text) = std::fs::read(file) else { return Snapshot::new() };
    let Ok(json) = serde_json::from_slice::<serde_json::Value>(&text) else {
        return Snapshot::from([("(its contents)".to_string(), String::from_utf8_lossy(&text).into_owned())]);
    };
    KEYS.iter().filter_map(|&key| Some((key.to_string(), json.get(key)?.to_string()))).collect()
}
