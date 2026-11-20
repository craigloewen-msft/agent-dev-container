# Agent dev containers

A plain `Sandbox` run gets a fresh container that's deleted afterwards. An **agent dev
container** is a long-lived one instead, built from the workspace's dev container
definition (`devcontainer.json`, the format VS Code, Codespaces and the `devcontainer` CLI
use). The definition is the source of truth: tools come from its image, Dockerfile and
features, and extra folders from its mounts. The container is a cache of it, reused while
the definition doesn't change and recreated (after asking) when it does.

```rust
use clap::Parser;
use hannibal::agents::{AgentArgs, AgentCommand, Agents};

#[derive(Parser)]
struct Cli {
    #[command(flatten)]
    agent: AgentArgs,  // --agent, --config, --rebuild, --temporary, --list-agents, --delete-agent
}

let cli = Cli::parse();
let agents = Agents::new("my-app")?                       // agent "dev" → container "my-app-dev"
    .template(include_str!("devcontainer.json"))          // for workspaces without a definition
    .provides_feature("ghcr.io/me/features/my-agent");    // the app injects this itself
let cwd = std::env::current_dir()?;
match cli.agent.command() {
    AgentCommand::Up => {
        let mut session = agents.up(&cli.agent, &cwd)?;
        session.sandbox(&cwd)?.run_interactive(&["my-agent"])?;
        if session.config_changed() {
            session = session.refresh()?;   // asks, then recreates the container
            if session.rebuilt() { /* run again, resuming */ }
        }
    }
    AgentCommand::List => print!("{}", agents.table()?.unwrap_or_default()),
    AgentCommand::Delete(name) => { /* name, or agents.workspace_agent(&cwd)? */ }
}
```

## What `up` does

1. **Workspace:** the nearest folder (cwd or above) with `.devcontainer\devcontainer.json`
   or `.devcontainer.json`, else the git root, else cwd.
2. **Agent:** `--temporary` none; `--agent NAME` (created if new); else the workspace's
   first agent that isn't running; else a new one named after the folder (`My Project` →
   `my-project`, `my-project-2`, …).
3. **Definition:** `--config FILE`, else the agent's, else the workspace's, else the app's
   template written to `.devcontainer\devcontainer.json`.
4. **Build:** the image (or Dockerfile) plus features with `wslc build`, saved as a tar and
   cached by content hash in `%LOCALAPPDATA%\hannibal\images\`. `--rebuild` pulls the
   base image and fetches the features again.
5. **Compare:** if the container exists and its mounts, image or create commands changed,
   it lists the changes and asks `Recreate its container now? [Y/n]`. Without a terminal,
   it warns and keeps the old container. Environment and start commands apply without
   recreating.

Each run starts in cwd when it's inside the workspace, otherwise in the workspace.
`HANNIBAL_DEVCONTAINER_CONFIG` holds the definition's container path, so the agent can
read and edit its own environment.

## Supported definition

| Property | On MXC |
|---|---|
| `image`, `build.dockerfile`/`context`/`args`/`target` | `wslc build` |
| `features` | OCI (`ghcr.io/...`) and local (`./x`) features, installed in `installsAfter`/`dependsOn` order with options as env. Features the app provides are skipped |
| `containerEnv`, `remoteEnv` | Process environment; image metadata (`devcontainer.metadata` label) merges first |
| `containerUser`, `remoteUser` | The user everything runs as (the image's last `USER`) |
| `mounts` with `type=bind` | Extra shares: `source` is the Windows path, `target` must be its WSL path (`/mnt/d/...`); `readonly` works |
| `onCreateCommand`, `updateContentCommand`, `postCreateCommand` | Once per container, in the workspace; a failure stops the run |
| `postStartCommand`, `postAttachCommand` | Every run; a failure warns |
| Variables | `${localWorkspaceFolder}`, `${containerWorkspaceFolder}`, their `Basename`s, `${localEnv:X}`, `${containerEnv:X}`, `${devcontainerId}` |

Warned about and ignored: `initializeCommand` (never runs on the host), `runArgs`,
`privileged`, `capAdd`, `securityOpt`, `init`, ports, `workspaceMount`, a different
`workspaceFolder`, volume mounts, feature container settings. Compose definitions fail.
Parsing, features and merging come from the [`devcontainer-spec`](../crates/devcontainer-spec)
crate.

## Need to know

* **Changing a definition can add host mounts**, and an agent can edit its own
  definition. That's why changes that need a new container are only applied after an
  interactive confirm that lists them.
* Recreating loses anything installed outside the definition. Project files and
  [host config](host-config.md) are on Windows and are kept.
* Agents always mount hannibal's PTY-shim folder and [tool store](tools.md) read-only, so
  tool updates never change their mounts.
* One run per agent at a time. `<name>.lock` is held while a `Session` is alive. That's how
  `list` shows "running" and why `delete` refuses it.
* Records are in `%LOCALAPPDATA%\hannibal\agents\<app>\<name>.json`. Records from before dev
  containers need `--rebuild`. Features are cached in `%LOCALAPPDATA%\hannibal\features\`.
* Image tars aren't pruned. Delete old ones in `%LOCALAPPDATA%\hannibal\images\` to free space.
* `WSLC_SESSION` picks the wslc session builds run in.
* Needs MXC named containers (`WslcConfig::name`) from the MXC branch
  `user/crloewen/wslc-named-containers`. The workspace patches `mxc-sdk` to a local checkout
  at `C:\cDev\mxc` (`[patch.crates-io]` in `Cargo.toml`).
