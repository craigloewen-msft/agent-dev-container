# hannibal

Runs AI agent CLIs on Windows inside **WSL containers (WSLC)** through **MXC**, with a real
interactive terminal. Each folder gets an **agent dev container**: a container that's kept
between runs, built from the folder's standard `devcontainer.json`.

```powershell
cd C:\src\my-project
hannibal claude                        # Claude Code in this folder's agent dev container
hannibal claude --rebuild              # recreate it from the definition
hannibal claude --config ..\other.json # use another definition
hannibal claude --agent dev            # a named one (created if new)
hannibal claude --temporary            # a fresh container, deleted afterwards
hannibal claude --shell                # bash instead of claude
hannibal claude -- --help              # everything after hannibal's options goes to claude
hannibal --list-agents
hannibal --delete-agent [dev]          # this folder's, or a named one
```

## Supported agents

| Command | Agent | Docs |
|---|---|---|
| `hannibal claude` | [Claude Code](https://docs.anthropic.com/en/docs/claude-code) | [docs/agents/claude.md](docs/agents/claude.md) |

More can be added: see [docs/adding-agents.md](docs/adding-agents.md).

* **`devcontainer.json` is the source of truth.** A folder without one gets the agent's
  template as `.devcontainer\devcontainer.json`. Tools and extra folders go there, and the
  agent knows it can edit it. See [docs/devcontainers.md](docs/devcontainers.md).
* **Your Windows config, live.** The agent's config (e.g. `~/.claude`) is shared, so you
  sign in once.
* Only the workspace, the definition's mounts and paths in the arguments are visible. See
  [docs/folder-access.md](docs/folder-access.md).
* How it works (PTY shim, crates, limitations): [docs/architecture.md](docs/architecture.md).

## Installing

Requirements: Windows 11 with **WSL ≥ 3.0.5** (`wsl --update`), Rust ≥ 1.93 (MSVC) with
`rustup target add x86_64-unknown-linux-musl`, and MXC with named containers checked out at
`C:\cDev\mxc` (the `user/crloewen/wslc-named-containers` branch; `[patch.crates-io]` in
`Cargo.toml` points at it).

```powershell
cargo install --path crates\hannibal
Copy-Item target\release\wslcsdk.dll $env:USERPROFILE\.cargo\bin\
```

`hannibal.exe` needs `wslcsdk.dll` next to it (the build stages it into `target\<profile>\`).
Images are built on first run.

[`crates/devcontainer-spec`](crates/devcontainer-spec) is a standalone `devcontainer.json` and
Features library, usable without hannibal.
