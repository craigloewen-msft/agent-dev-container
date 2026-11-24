# agency-dev-container

Runs AI agent CLIs on Windows inside **WSL containers (WSLC)** through **MXC**, with a real
interactive terminal. Each folder gets an **agent dev container**: a container that's kept
between runs, built from the folder's standard `devcontainer.json`.

```powershell
cd C:\src\my-project
agency-dev-container claude                        # Claude Code in this folder's agent dev container
agency-dev-container claude --rebuild              # recreate it from the definition
agency-dev-container claude --config ..\other.json # use another definition
agency-dev-container claude --agent dev            # a named one (created if new)
agency-dev-container claude --temporary            # a fresh container, deleted afterwards
agency-dev-container claude --shell                # bash instead of claude
agency-dev-container claude -- --help              # everything after agency-dev-container's options goes to claude
agency-dev-container --list-agents
agency-dev-container --delete-agent [dev]          # this folder's, or a named one
```

## Supported agents

| Command | Agent | Docs |
|---|---|---|
| `agency-dev-container claude` | [Claude Code](https://docs.anthropic.com/en/docs/claude-code) | [docs/agents/claude.md](docs/agents/claude.md) |

More can be added: see [docs/adding-agents.md](docs/adding-agents.md).

* **`devcontainer.json` is the source of truth.** A folder without one gets the agent's
  template as `.devcontainer\devcontainer.json`. Tools and extra folders go there, and the
  agent knows it can edit it. A changed definition only runs once you approve it. See
  [docs/devcontainers.md](docs/devcontainers.md).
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
cargo install --path crates\agency-dev-container
Copy-Item target\release\wslcsdk.dll $env:USERPROFILE\.cargo\bin\
```

`agency-dev-container.exe` needs `wslcsdk.dll` next to it (the build stages it into `target\<profile>\`).
Images are built on first run.

**From a WSL distro**, after installing on Windows, run `bash scripts/install-wsl.sh` in the
distro (or `curl | bash` it): `agency-dev-container` then works there too, on distro folders
as well as `/mnt/c`. See [docs/wsl.md](docs/wsl.md).

[`crates/devcontainer-spec`](crates/devcontainer-spec) is a standalone `devcontainer.json` and
Features library, usable without agency-dev-container.
