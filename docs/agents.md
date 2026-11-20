# Agents

A plain `Sandbox` run gets a fresh container that's deleted afterwards. An **agent** is a
long-lived container instead: it belongs to one app, is bound to the folder it was created
in, and keeps whatever is installed or changed in it between runs. `hannibal::agents` gives
every agent app the same feature and CLI flags. Apps are expected to run in an agent by
default: the current folder's, or a new one named after the folder.

```rust
use clap::Parser;
use hannibal::agents::{AgentArgs, AgentCommand, AgentSpec, AgentStatus, Agents};

#[derive(Parser)]
struct Cli {
    #[command(flatten)]
    agent: AgentArgs,                 // --new-agent/--agent/--temporary/--list-agents/--delete-agent
    // ...the app's own options
}

let cli = Cli::parse();
let agents = Agents::new("my-app")?;  // agent "dev" → container "my-app-dev"
let cwd = std::env::current_dir()?;
match cli.agent.command() {
    AgentCommand::Auto => {
        // The folder's most recently used free agent, or a new one named after the folder.
        match agents.in_folder(&cwd)?.into_iter().find(|a| a.status != AgentStatus::Running) {
            Some(info) => { let agent = agents.open(&info.name)?; agent.sandbox(&cwd)?.run_interactive(&argv)?; }
            None => {
                let agent = agents.create(&agents.new_name(&cwd)?, AgentSpec::new(tag, &cwd).image_tar(tar))?;
                agent.sandbox(&cwd)?.run_interactive(&argv)?;    // keep `agent` alive until the run ends
            }
        }
    }
    AgentCommand::New(name) => { /* agents.create(&name, …) as above */ }
    AgentCommand::Run(name) => { let agent = agents.open(&name)?; agent.sandbox(&cwd)?.run_interactive(&argv)?; }
    AgentCommand::Temporary => { /* a plain Sandbox: fresh container, deleted afterwards */ }
    AgentCommand::List => print!("{}", agents.table(&[("BASE", "base")])?.unwrap_or_default()),
    AgentCommand::Delete(name) => { agents.delete(&name)?; }
}
```

| API | Effect |
|---|---|
| `AgentArgs` | clap flags `--new-agent <NAME>`, `--agent <NAME>`, `--temporary`, `--list-agents`, `--delete-agent <NAME>` (at most one). Flatten it into your parser; `command()` says what was asked, `Auto` when none was given. Arg ids are the field names (`list_agents`, …) for `conflicts_with` |
| `Agents::new(app)` | The app's agents. `app` is `[a-z0-9-]`, up to 24 characters. Agent names are `[a-z0-9][a-z0-9_.-]*` and must fit the 63-character container name with `<app>-` |
| `in_folder(folder)` | The agents bound to exactly that folder, most recently used first |
| `new_name(folder)` | A short unused name from the folder's name: `My Project` → `my-project`, then `my-project-2`, … |
| `create(name, AgentSpec)` | Records a new agent: image (+ tar), folder and app labels. The first run creates the container |
| `open` / `get` / `list` | An agent / its `AgentInfo` / all of them, with status, times and disk size |
| `agent.sandbox(cwd)` | A `Sandbox` for the agent. It starts in `cwd` if that's inside the agent's folder, otherwise in the folder (`start_dir`) |
| `delete(name)` | Removes the container and the record, not the folder. Fails while the agent runs |
| `table(label_columns)` | The list as a text table |

## Need to know

* The first run creates the container; later runs reuse it. It's stopped between runs, and
  one run at a time.
* The image, the folder and other shares are **fixed at creation**. A run that asks for
  different ones fails with an `Error::Agent` listing the differences and suggesting
  `--temporary` or `--new-agent`. Starting in a subfolder, or a different command or
  environment, is fine.
* Agents always mount hannibal's PTY-shim folder and tool store read-only, so `run`,
  `spawn`, `run_interactive` and [injected tools](tools.md) all work, and tool updates
  never change an agent's mounts. [Host config](host-config.md) is linked in at every start.
* Records are in `%LOCALAPPDATA%\hannibal\agents\<app>\<name>.json`. `<name>.lock` is held
  while an `Agent` handle is alive. That's how `list` shows "running" and why `delete`
  refuses it.
* If a new agent's container never gets created (an early failure), dropping the `Agent`
  forgets it, so the name can be reused.
* MXC keeps the containers under `%LOCALAPPDATA%\Microsoft\MXC\wslc\named-containers\`.
* Needs MXC named containers (`WslcConfig::name`) from the MXC branch
  `user/crloewen/wslc-named-containers`. The workspace patches `mxc-sdk` to a local
  checkout at `C:\cDev\mxc` (`[patch.crates-io]` in `Cargo.toml`).