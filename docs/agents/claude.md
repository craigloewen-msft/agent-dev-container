# Claude Code

`agent-dev-container claude [options] [-- claude args]` runs
[Claude Code](https://docs.anthropic.com/en/docs/claude-code) in the folder's
[temporary dev container](../devcontainers.md). `--shell` runs `bash` instead.
`--attach` opens a shell in the container a running `agent-dev-container claude` uses
for the folder ([Attaching](../devcontainers.md#attaching)).

* When it starts a session, claude gets `--append-system-prompt` telling it about its dev
  container (where the definition is, and that editing it gets it tools or folders). Not
  for its own subcommands (`claude mcp`, `claude update`, …).
* When its definition changed during a run, you're asked to approve the change after
  claude exits. If you approve, the image is rebuilt into the image store for the next run (start
  claude again, e.g. with `-- --continue`, to pick up the conversation); if not, the change
  is discarded.

## Config

Claude in the container uses your **Windows Claude Code config**, live. Sign in once, on
Windows or in any container, and every run, every agent and Claude on Windows use it.

* `%USERPROFILE%\.claude` (settings, credentials, `CLAUDE.md`, agents, sessions) and
  `%USERPROFILE%\.claude.json` (onboarding, account, trusted projects, MCP servers) are
  shared and linked into the container as `~/.claude` and `~/.claude.json`. Nothing is
  copied, merged or locked. A change on either side is visible on the other right away.
* Only what Claude writes as it runs is **writable**: `.claude.json`, credentials, history,
  sessions, projects, caches, its sign-in refresh and update locks and similar (`DATA` in
  [`claude.rs`](../../crates/agent-dev-container/src/supported/claude.rs)). Every other
  entry in `.claude`, such as `settings.json`, `CLAUDE.md`, agents, commands, plugins and
  skills, is **read-only**: Claude on Windows runs or follows them (hooks, status line, MCP
  servers, plugins). Those that are missing are created at start (`SETTINGS`), so the
  container can't add them either. So in the container, `/config` changes,
  `claude plugin install` and similar fail; make them on Windows. The folder itself stays
  writable, because Claude makes a lock folder there to refresh its sign-in, and saves
  credentials by writing a new file and renaming it into place; a new entry there is warned
  about when the run ends.
* When the run ends, you get a **warning** if the container changed something Claude on
  Windows would run or follow: the MCP server settings in `.claude.json`, or a new git
  repository in the workspace. Nothing is undone. If you didn't make the change on Windows
  during the run, review it. If a run doesn't end cleanly (crash, killed, console closed),
  the next run checks it and warns.
* The links (`ln -sfn`) are made at every start. If the container already has a real file or folder there, it's left alone
  and a warning is printed.
* **No config on Windows yet?** The folder and an empty `.claude.json` are created, so
  setup done in the container lands in the usual place.
* If `CLAUDE_CONFIG_DIR` is set on Windows, that folder is shared instead, and the
  container gets `CLAUDE_CONFIG_DIR` pointing at it.

Known issues:

* Settings that only work on Windows may not work in the container. Examples are hooks or
  a status line that run Windows commands, and plugins installed by Claude on Windows.
* `claude doctor` in the container warns about the install method, because the shared
  config describes the Windows install. Claude itself runs normally. After Claude updates
  itself in the container, `installMethod` in the shared `~/.claude.json` says `global`
  (npm), which `claude doctor` on Windows may then report.
* `state/` in `.claude` is read-only too, because it has the organization's cached settings
  and consent for hooks and plugins next to counters. So some counters and "don't ask
  again" choices made in the container aren't saved. With some organization sign-ins,
  Claude also locks a file there, and may not run the organization's commands if it can't
  (not tested).

## Updates

Claude Code comes from the definition, like any other tool: the
[template](../../crates/agent-dev-container/src/supported/claude.devcontainer.json) is the
`mcr.microsoft.com/devcontainers/base:ubuntu` image, as user `vscode`, with the
[`claude-code` feature](https://github.com/craigloewen-msft/devcontainer-claude-code/tree/main/src/claude-code),
which installs `@anthropic-ai/claude-code` with npm (and Node 22 if the image has none).
Any image works if Claude Code ends up on `PATH`; the feature also works on Alpine and on
images that already have Node 22 or later.

* It's installed for `remoteUser`, so Claude's own updater (and `claude update`) works in
  the container, but an update lasts only until claude exits.
* Each run starts from the cached image, with the version from when the image was built.
  The image is rebuilt when the base image or the feature changes. `--rebuild` always
  installs the feature again, which updates Claude.
* Pin a version, or use another npm registry (e.g. where `registry.npmjs.org` is blocked),
  with the feature's options:

```jsonc
"features": {
  "ghcr.io/craigloewen-msft/devcontainer-claude-code/claude-code:1": { "version": "2.1.311" }
}
```

| Option | Default | |
|---|---|---|
| `version` | `latest` | `latest`, `stable` or a version |
| `registry` | `https://registry.npmjs.org/` | npm registry |
| `nodeVersion` | `22` | Node major version installed when the image has no Node |
| `nodeMirror` | `https://nodejs.org/dist` | Where that Node comes from |
