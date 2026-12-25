# agent-dev-container

Runs AI agent CLIs on Windows inside **WSL containers (WSLC)** through **MXC**, with a real
interactive terminal. Every run gets a fresh container, built from the folder's standard
`devcontainer.json` and deleted when the agent exits.

```powershell
cd C:\src\my-project
agent-dev-container claude                        # Claude Code in a temporary dev container for this folder
agent-dev-container claude --rebuild              # rebuild the image, pulling the base image and features again
agent-dev-container claude --config ..\other.json # use another definition
agent-dev-container claude --shell                # bash instead of claude
agent-dev-container claude --attach               # a shell in the container claude is running for this folder
agent-dev-container claude -- --help              # everything after agent-dev-container's options goes to claude
```

## Quick start

Needs Windows 11 with WSL 3.0.5 or later (`wsl --update`).

```powershell
irm https://raw.githubusercontent.com/craigloewen-msft/agent-dev-container/main/scripts/install.ps1 | iex
cd C:\src\my-project
agent-dev-container claude
```

The installer puts the [latest release](https://github.com/craigloewen-msft/agent-dev-container/releases/latest)
in `%LOCALAPPDATA%\Programs\agent-dev-container` and adds it to your `PATH`. Run it again to
update. The first run builds the container image, which takes a few minutes.

**In a WSL distro**, after installing on Windows, run this there ([docs/wsl.md](docs/wsl.md)):

```bash
curl -fsSL https://raw.githubusercontent.com/craigloewen-msft/agent-dev-container/main/scripts/install-wsl.sh | bash
```

## Supported agents

| Command | Agent | Docs |
|---|---|---|
| `agent-dev-container claude` | [Claude Code](https://docs.anthropic.com/en/docs/claude-code) | [docs/agents/claude.md](docs/agents/claude.md) |
| `agent-dev-container copilot` | [GitHub Copilot CLI](https://docs.github.com/copilot/how-tos/copilot-cli) | [docs/agents/copilot.md](docs/agents/copilot.md) |
| `agent-dev-container devin` | [Devin CLI](https://docs.devin.ai/cli) | [docs/agents/devin.md](docs/agents/devin.md) |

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

## Building from source

Requirements: Windows 11 with **WSL ≥ 3.0.5** (`wsl --update`), Rust ≥ 1.93 (MSVC) with
`rustup target add x86_64-unknown-linux-musl`. MXC (`mxc-sdk` 1.2.0) is patched with one
commit adding named volumes that isn't in a release yet (see `[patch]` in
[Cargo.toml](Cargo.toml)); building needs access to github.com.

```powershell
cargo install --path crates\agent-dev-container
# With older Cargo versions, both files are in target\release\ instead.
Copy-Item target\release\build\wslcsdk.dll, target\release\build\mxc-wslc-gateway.tar $env:USERPROFILE\.cargo\bin\
```

`agent-dev-container.exe` needs `wslcsdk.dll` and `mxc-wslc-gateway.tar` (the image of MXC's
filtering proxy) next to it. The build stages both into `target\<profile>\build\`
(`target\<profile>\` with older Cargo versions). Copy both again
after every update: the proxy image must match the MXC version built into the executable.
Images are built on first run.

[`crates/devcontainer-spec`](crates/devcontainer-spec) is a standalone `devcontainer.json` and
Features library, usable without agent-dev-container.

## Contributing

See [CONTRIBUTING.md](CONTRIBUTING.md). Report security issues privately, as described in
[SECURITY.md](SECURITY.md).

## License

[MIT](LICENSE). [`third_party/wslc-remote`](third_party/wslc-remote) is
[MIT](third_party/wslc-remote/LICENSE) too.
