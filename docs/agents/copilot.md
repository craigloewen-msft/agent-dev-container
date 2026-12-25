# GitHub Copilot CLI

`agent-dev-container copilot [options] [-- copilot args]` runs the
[GitHub Copilot CLI](https://docs.github.com/copilot/how-tos/copilot-cli) in the folder's
[temporary dev container](../devcontainers.md). `--shell` runs `bash` instead.
`--attach` opens a shell in the container a running `agent-dev-container copilot` uses
for the folder ([Attaching](../devcontainers.md#attaching)).

* Copilot has no system prompt option, so the note about its dev container (where the
  definition is, and that editing it gets it tools or folders) is written at every start as
  an instructions file that applies to every file,
  `~/.agent-dev-container/copilot/.github/instructions/agent-dev-container.instructions.md`
  in the container's home, and that folder is passed in `COPILOT_CUSTOM_INSTRUCTIONS_DIRS`.
  `copilot instruction list` shows it. Your own instructions are unchanged.
* When its definition changed during a run, you're asked to approve the change after
  copilot exits. If you approve, the image is rebuilt into the image store for the next run
  (start copilot again, e.g. with `-- --continue`, to pick up the session); if not, the
  change is discarded.

## Sign-in

Sign in on Windows (`copilot login`, or `/login` in copilot). Copilot on Windows keeps the
token in the Windows Credential Manager, which the container can't reach, so each run reads
the token of the account Copilot on Windows last signed in with (`lastLoggedInUser` in
`config.json`) and passes it to the container as `COPILOT_GITHUB_TOKEN`; the run says
`Signing in as <login>`. Copilot prefers that variable to any saved sign-in.

* Every process in the container can read the variable, as it could read a token saved in
  the shared config.
* Not signed in on Windows (or signed in to GitHub Enterprise)? The run says so. Sign in on
  Windows, or set `COPILOT_GITHUB_TOKEN` in the definition's `containerEnv` (it's then saved
  in the workspace, so prefer the Windows sign-in). `/login` in the container finds no
  keychain, so it can only save its token as plain text in the shared `config.json`.

## Config

Copilot in the container uses your **Windows Copilot config**, live.

* `%USERPROFILE%\.copilot` (or the folder in `COPILOT_HOME`, when it's set on Windows) is
  shared and linked into the container as `~/.copilot` (or passed in `COPILOT_HOME`).
  Nothing is copied, merged or locked.
* Only what Copilot writes as it runs is **writable**: `config.json` (trusted folders,
  accounts, plugins), `permissions-config.json` (the tool approvals it remembers per
  folder), history, sessions (`session-state/`), logs, telemetry and its `*.lock` files
  (`DATA` in [`copilot.rs`](../../crates/agent-dev-container/src/supported/copilot.rs)).
  Everything else, such as `settings.json`, `mcp-config.json`, `copilot-instructions.md`,
  `instructions/`, `agents/`, `skills/`, `hooks/` and the installed plugins, is
  **read-only**: Copilot on Windows runs or follows them. Those that are missing are created
  at start (`SETTINGS`), so the container can't add them either. So in the container,
  adding MCP servers (`/mcp`), installing plugins (`/plugin`) and changing settings fail;
  make those changes on Windows. A new entry in the folder is warned about when the run ends.
* When the run ends, you get a **warning** if the container changed the parts of
  `config.json` Copilot on Windows follows (`trustedFolders` outside the container,
  `installedPlugins` and marketplaces) or the tool approvals in `permissions-config.json`
  for Windows folders, or added a git repository in the workspace. Nothing is undone. If you
  didn't make the change on Windows during the run, review it. Folders the container trusts
  or approves tools for (`/mnt/c/…`) don't matter to Copilot on Windows, so they're not
  warned about.
* `cache/`, where Copilot on Linux keeps the settings your administrator manages, is
  read-only too; Copilot fetches them at each start instead.
* **No config on Windows yet?** The folder is created, so setup done in the container lands
  in the usual place.

## Sessions

Sessions are saved in `session-state/`, so `copilot --resume` lists and resumes sessions
from Windows and from containers on either side. Copilot's session index,
`session-store.db`, is an SQLite database, which can't be written from Windows and
containers at once (SQLite's locks and shared memory don't work across the share), so it's
read-only in the container: sessions from containers aren't found by Copilot's session
search on Windows. Don't continue the same session in two places at once.

## Network

Besides GitHub and npm, the container can reach Copilot's API, telemetry and experiment
hosts (`*.githubcopilot.com` and the others in the
[allowlist reference](https://docs.github.com/en/copilot/reference/copilot-allowlist-reference);
`HOSTS` in [`copilot.rs`](../../crates/agent-dev-container/src/supported/copilot.rs)).
Not the update hosts: the image installs Copilot. If a request is blocked (`CONNECT 403`
in `~/.copilot/logs/`), add the host to `HOSTS`.

## Updates

Copilot comes from the definition: the
[template](../../crates/agent-dev-container/src/supported/copilot.devcontainer.json) is the
`mcr.microsoft.com/devcontainers/base:ubuntu` image, as user `vscode`, with the
[`copilot` feature](https://github.com/craigloewen-msft/devcontainer-copilot/tree/main/src/copilot)
(`ghcr.io/craigloewen-msft/devcontainer-copilot/copilot:1`), which installs the standalone
CLI from its GitHub release into `/usr/local/lib/copilot`, checking its SHA-256, on glibc
and musl (Alpine) images.

* Copilot doesn't update itself in the container (the feature sets
  `COPILOT_AUTO_UPDATE=false`). Each run starts from the cached image, with the version from
  when the image was built. The image is rebuilt when the base image or the feature changes.
  `--rebuild` always installs the feature again, which updates Copilot. Pin a
  version with the feature's options:

```jsonc
"features": {
  "ghcr.io/craigloewen-msft/devcontainer-copilot/copilot:1": { "version": "1.0.124" }
}
```

| Option | Default | |
|---|---|---|
| `version` | `latest` | `latest`, or a release |
| `baseUrl` | `https://github.com/github/copilot-cli/releases` | Where releases come from (a mirror with the same layout) |

The [`copilot-cli` feature](https://github.com/devcontainers/features/tree/main/src/copilot-cli)
from `ghcr.io/devcontainers/features` works too, if you prefer it.

Known issues:

* Hooks, MCP servers and plugins set up by Copilot on Windows that run Windows commands
  don't work in the container. Neither do the language servers and IDE connections in
  `servers/` and `ide/`.
