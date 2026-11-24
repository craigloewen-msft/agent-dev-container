# Claude Code

`agency-dev-container claude [options] [-- claude args]` runs
[Claude Code](https://docs.anthropic.com/en/docs/claude-code) in the folder's
[agent dev container](../devcontainers.md). `--shell` runs `bash` instead.

* When it starts a session, claude gets `--append-system-prompt` telling it about its dev
  container (where the definition is, and that editing it gets it tools or folders). Not
  for its own subcommands (`claude mcp`, `claude update`, …).
* When its definition changed during a run, you're asked to approve the change, and if the
  container is recreated for it, claude is started again with `--continue`, picking up
  the conversation.

## Config

Claude in the container uses your **Windows Claude Code config**, live. Sign in once, on
Windows or in any container, and every run, every agent and Claude on Windows use it.

* `%USERPROFILE%\.claude` (settings, credentials, `CLAUDE.md`, agents, sessions) and
  `%USERPROFILE%\.claude.json` (onboarding, account, trusted projects, MCP servers) are
  shared **read-write** and linked into the container as `~/.claude` and `~/.claude.json`.
  Nothing is copied, merged or locked. A change on either side is visible on the other
  right away.
* The links (`ln -sfn`) are made at every start, so new containers and existing agents
  both get them. If the container already has a real file or folder there, it's left alone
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

## Updates

Claude Code comes from the definition, like any other tool: the
[template](../../crates/agency-dev-container/src/supported/claude.devcontainer.json) is the
`mcr.microsoft.com/devcontainers/base:ubuntu` image, as user `vscode`, with the
[`claude-code` feature](https://github.com/craigloewen-msft/devcontainer-features/tree/main/src/claude-code),
which installs `@anthropic-ai/claude-code` with npm (and Node 22 if the image has none).
Any image works if Claude Code ends up on `PATH`; the feature also works on Alpine and on
images that already have Node 22 or later.

* It's installed for `remoteUser`, so Claude's own updater (and `claude update`) works in
  the container. An agent dev container keeps itself up to date between runs.
* npm uses the feature's `registry` option, by default the corporate proxy
  `https://packagefeedproxy.microsoft.io/npm/`. It can lag a few releases behind npmjs.
* A new container starts from its cached image, with the version from when the image was
  built, and then updates itself. The image is rebuilt when the base image or the feature
  changes (`--rebuild` checks for both).
* Pin a version with the feature's options:

```jsonc
"features": {
  "ghcr.io/craigloewen-msft/devcontainer-features/claude-code:1": { "version": "2.1.311" }
}
```

| Option | Default | |
|---|---|---|
| `version` | `latest` | `latest`, `stable` or a version |
| `registry` | the proxy above | npm registry |
| `nodeVersion` | `22` | Node major version installed when the image has no Node |
| `nodeMirror` | `https://nodejs.org/dist` | Where that Node comes from |
