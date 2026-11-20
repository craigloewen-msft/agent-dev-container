# hannibal

Run AI agents in **WSL containers (WSLC)** through **MXC**, with a real interactive
terminal, from any Rust application on Windows.

```rust
use hannibal::{HostConfig, Sandbox};

let exit_code = Sandbox::new("my-agent:1.0-3f2a9c")
    .image_tar(r"C:\my-app\my-agent.tar")
    .working_dir(std::env::current_dir()?)
    .config(HostConfig::home_dir(".my-agent"))
    .run_interactive(&["my-agent", "--some-flag"])?;
```

This starts a fresh container from the image, shares the current folder read-write, links
the user's `~/.my-agent` config in live, and connects the Windows console to a terminal in
the container. The container has full network access and no host environment.

## Features

| Feature | Docs |
|---|---|
| Share folders, rewrite Windows paths in arguments, git interop | [docs/sharing.md](docs/sharing.md) |
| Share the user's Windows config live in every container | [docs/host-config.md](docs/host-config.md) |
| Keep the agent's CLI on the host, auto-updated and injected | [docs/tools.md](docs/tools.md) |
| Agent dev containers: long-lived, built from `devcontainer.json`, with shared CLI flags | [docs/devcontainers.md](docs/devcontainers.md) |
| PTY shim, crates, limitations | [docs/architecture.md](docs/architecture.md) |

## Requirements

* Windows 11 with **WSL ≥ 3.0.5** (`wsl --update`).
* Rust ≥ 1.93 (MSVC) and `rustup target add x86_64-unknown-linux-musl`.
* MXC with named containers, checked out at `C:\cDev\mxc` (see [docs/devcontainers.md](docs/devcontainers.md)).

## Shipping

Put `wslcsdk.dll` (staged into `target\<profile>\`) next to your exe, and pass your image
exported with `wslc save` to `image_tar`. Use content-versioned tags: a tag already in the
store isn't re-imported. See [`claude-code-wslc-mxc`](../claude-code-wslc-mxc) for a full
example.

[`crates/devcontainer-spec`](crates/devcontainer-spec) is a standalone `devcontainer.json` and
Features library, usable without hannibal.
