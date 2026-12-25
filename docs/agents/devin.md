# Devin

`agent-dev-container devin [options] [-- devin args]` runs the
[Devin CLI](https://docs.devin.ai/cli) (Cognition) in the folder's
[temporary dev container](../devcontainers.md). `--shell` runs `bash` instead.
`--attach` opens a shell in the container a running `agent-dev-container devin` uses
for the folder ([Attaching](../devcontainers.md#attaching)).

* Devin has no system prompt option, so the note about its dev container (where the
  definition is, and that editing it gets it tools or folders) is written at every start as
  an always-on [rule](https://docs.devin.ai/cli), `~/.devin/rules/agent-dev-container.md`, in
  the container's home. `devin rules list` shows it.
* When its definition changed during a run, you're asked to approve the change after
  devin exits. If you approve, the image is rebuilt into the image store for the next run;
  if not, the change is discarded.

## Sign-in

There's no browser in the container, so sign in with a token:

```
agent-dev-container devin -- auth login --force-manual-token-flow
```

It prints a URL; open it on Windows, sign in, and paste the token back. The sign-in is
saved in the shared config (below), so every later run, and Devin on Windows, use it.

## Config

Devin in the container uses your **Windows Devin config**, live.

* `%APPDATA%\devin`, where Devin on Windows keeps both its settings and its data, is shared
  and linked into the container at both of the places Devin on Linux uses:
  `~/.config/devin` (settings) and `~/.local/share/devin` (sign-in, logs, plugins). Nothing
  is copied, merged or locked.
* Only what Devin writes as it runs is **writable**: `config.json` (it saves the theme,
  models and key bindings there), `credentials.toml`, `mcp/` (MCP servers' sign-ins) and
  `cli/` (sessions, logs, caches) (`DATA` in
  [`devin.rs`](../../crates/agent-dev-container/src/supported/devin.rs)). Everything else,
  such as `mcp_config.json`, `AGENTS.md`, `skills/`, `agents/` and the installed plugins in
  `cli/plugins/`, is **read-only**: Devin on Windows runs or follows them. Those that are
  missing are created at start (`SETTINGS`), so the container can't add them either. Make
  those changes on Windows. A new entry in the folder is warned about when the run ends.
* When the run ends, you get a **warning** if the container changed the parts of
  `config.json` Devin on Windows runs or that loosen it (`hooks`, `permissions`,
  `permission_mode`, `local_tools_bypass_permissions`, `proxy`, `sandbox`,
  `read_config_from`, `mcpServers`), or added a git repository in the workspace. Nothing
  is undone. If you didn't make the change on Windows during the run, review it.
* **No config on Windows yet?** The folder is created, so setup done in the container lands
  in the usual place.

## Sessions

Devin's default session store is an SQLite database (`cli/sessions.db`), which can't be
written from Windows and containers at once: SQLite's locks and shared memory don't work
across the share. So Devin in the container uses its `files` store
(`DEVIN_SESSION_STORE=files`), which keeps each session in its own folder in `cli/sessions/`
(and imports `sessions.db` once). Concurrent runs write different files.

So that Devin on Windows keeps its sessions there too, and you can resume them on either
side, each run adds `"session_store": "files"` to `config.json` when it doesn't set a store.
It's left alone, with a warning, when it sets another store or isn't plain JSON (has
comments); add the setting yourself then.

## Network

Besides GitHub and npm, the container can reach Devin's API and sign-in hosts
(`*.devin.ai`, and the Codeium and Windsurf hosts used by Windsurf accounts; `HOSTS` in
[`devin.rs`](../../crates/agent-dev-container/src/supported/devin.rs)). Not the installer
and update hosts: the image installs Devin. If a request is blocked (`CONNECT 403` in the
trace below), add the host to `HOSTS`:

```
RUST_LOG="chisel=trace,windsurf_api_client=trace,reqwest=trace" CHISEL_LOG_STDERR=1 devin auth login --force-manual-token-flow
```

## Updates

Devin comes from the definition: the
[template](../../crates/agent-dev-container/src/supported/devin.devcontainer.json) is the
`mcr.microsoft.com/devcontainers/base:ubuntu` image, as user `vscode`, with the `devin`
feature (`ghcr.io/craigloewen-msft/devcontainer-devin/devin:1`), which installs the CLI
from Cognition's release manifest into `/usr/local/lib/devin`, checking its SHA-256.

* Each run starts from the cached image, with the version from when the image was built.
  The image is rebuilt when the base image or the feature changes. `--rebuild` always
  installs the feature again, which updates Devin. Pin a version with the feature's options:

```jsonc
"features": {
  "ghcr.io/craigloewen-msft/devcontainer-devin/devin:1": { "version": "3000.16.16" }
}
```

| Option | Default | |
|---|---|---|
| `version` | `latest` | `latest`, or a release |
| `baseUrl` | `https://static.devin.ai/cli` | Where release manifests and bundles come from |

Known issues:

* Hooks, MCP servers and plugins set up by Devin on Windows that run Windows commands don't
  work in the container.
* Devin doesn't update itself in the container: the feature records no update channel, so
  `devin update` says auto-update isn't available. Update by rebuilding (`--rebuild`).
* Devin's `files` session store is marked experimental. Don't continue the same session in
  two places at once (Windows and a container, or two containers): Devin's lock for an open
  session may not hold across the share. Prompt history (`cli/prompt_history.jsonl`) is one
  file all of them append to.
* Each container starts its own Devin daemon; its socket (`cli/daemon/daemon.sock`) is in the
  shared folder, and the next run that finds it stale starts a new one.
* The shared folder is case-insensitive, so `devin rules list` shows `AGENTS.md` twice (also
  as `agents.md`).
* Error reports to Sentry (`*.ingest.us.sentry.io`) are blocked.
