# Adding an agent

Each agent agent-dev-container can run is a `Supported` entry in
[`crates/agent-dev-container/src/supported/`](../crates/agent-dev-container/src/supported), and becomes the
subcommand `agent-dev-container <name>` with the shared options (`--config`, `--rebuild`,
`--shell`).

1. Add a template, `supported/<name>.devcontainer.json`: the `devcontainer.json` written to
   workspaces without one. It must install the agent's CLI, ideally with a feature that
   installs it for `remoteUser` so the CLI can update itself. The template's features are
   what a run suggests adding when a workspace's definition doesn't have the agent.
2. Add `supported/<name>.rs` with a `Supported` const (see
   [`claude.rs`](../crates/agent-dev-container/src/supported/claude.rs) or
   [`copilot.rs`](../crates/agent-dev-container/src/supported/copilot.rs)):

   ```rust
   pub const COPILOT: Supported = Supported {
       name: "copilot",                 // agent-dev-container copilot
       title: "GitHub Copilot CLI",     // for help and messages
       program: "copilot",              // what runs in the container
       template: include_str!("copilot.devcontainer.json"),
       hosts: HOSTS,                    // reachable besides GitHub, npm and Anthropic
       share_config,                    // fn(Sandbox) -> Sandbox
       add_hint,                        // fn(hint, Sandbox, args) -> (Sandbox, args)
   };
   ```

3. Add `mod <name>;` and the const to `ALL` in
   [`supported/mod.rs`](../crates/agent-dev-container/src/supported/mod.rs), and a row to the
   README's table.

## Sharing the agent's config

`share_config` adds the user's Windows config with `Sandbox::config`, so a sign-in,
setting or history saved in any container or on Windows is there for all of them. The
path is shared read-write and linked into the container user's home:

```rust
fn share_config(sandbox: Sandbox) -> Sandbox {
    sandbox
        .config(HostConfig::home_dir(".claude"))              // %USERPROFILE%\.claude      ↔ ~/.claude
        .config(HostConfig::home_file(".claude.json", "{}"))  // %USERPROFILE%\.claude.json ↔ ~/.claude.json
    // or a folder exposed through an environment variable instead of a home link
    // (Copilot's COPILOT_HOME, when it's set on Windows):
    // .config(HostConfig::dir(r"D:\cfg").env("COPILOT_HOME"))
    // or linked at other places in the home, e.g. one Windows folder for both Linux folders:
    // .config(HostConfig::dir(appdata.join("devin")).link(".config/devin").link(".local/share/devin"))
}
```

* Nothing is copied, merged or locked. Concurrent runs share the config the way concurrent
  processes on Windows do.
* Config can make the agent on Windows run programs (hooks, MCP servers, plugins), so don't
  share it all writable. `.writable_only(names, settings, advice)` keeps only the named
  top-level entries of a folder writable (end a folder's name with `/`; `*.lock` matches
  every name ending in `.lock`); every other entry
  there at start is mounted read-only, and the `settings` entries are created first when
  missing so the container can't add them. A `settings` entry can be inside a writable
  folder (Devin's `cli/plugins/`), which makes just it read-only. The folder itself stays writable, since agents
  make lock folders and save files by renaming them into place. In a WSL distro, where only
  folders can be shared, only the other folders are read-only. New entries are warned about
  when the run ends.
  `.watch(rel, parts, advice)` warns when the run ends if `parts` of a file that must stay
  writable changed (Claude's MCP servers in `.claude.json`). If a run doesn't end cleanly,
  these checks run at the next start.
* Add what the agent may and may not write to the table in
  [`tests/isolation.rs`](../crates/agent-dev-container/src/tests/isolation.rs).
* A missing path is created first: a folder, or a file with the given content.
* The links (`ln -sfn`) are made at the start of every run. Writes through a symlinked
  single file work: the agent saving `~/.claude.json` updates the Windows file.
* `Sandbox::env` passes a secret the container can't get from the shared config, such as a
  sign-in the agent on Windows keeps in the Windows Credential Manager (Copilot's
  `COPILOT_GITHUB_TOKEN`).

## The hint

`add_hint` gets a short text telling the agent it runs in a dev container, where its
definition is (`$AGENT_DEV_CONTAINER_CONFIG`) and that editing it gets it tools or
folders. Pass it the agent's way (Claude uses `--append-system-prompt`), or return `args`
unchanged when the arguments are a subcommand that doesn't take it. An agent without a
prompt option can get it as a file instead: `sandbox.home_file(rel, contents)` writes a
file in the container's home at every start (Devin's always-on rule in `~/.devin/rules`,
Copilot's instructions file in a folder named in `COPILOT_CUSTOM_INSTRUCTIONS_DIRS`).
