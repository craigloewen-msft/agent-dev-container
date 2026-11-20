# hannibal

Run AI agents in **WSL containers (WSLC)** through **MXC**, with a real interactive
terminal, from any Rust application on Windows.

```rust
use hannibal::Sandbox;

let exit_code = Sandbox::new("my-agent:1.0-3f2a9c")
    .image_tar(r"C:\my-app\my-agent.tar")
    .working_dir(std::env::current_dir()?)
    .run_interactive(&["my-agent", "--some-flag"])?;
```

That call starts a fresh WSL container from the image (importing the tar on first use),
shares the current directory read-write and starts the agent in it, connects the Windows
console to a pseudo-terminal inside the container, and returns the agent's exit code. The
container gets **full network access** (MXC bridged networking) and no host environment.

## Sharing folders

Nothing on the host is visible to the container unless you share it. Each shared path
appears at its WSL location (`C:\src\app` → `/mnt/c/src/app`), and under `/mnt` the
container sees only the shared paths and the directories leading to them, so the agent
can explore what it was given.

| Call | Effect |
|---|---|
| `.working_dir(dir)` | Shares `dir` read-write and starts the command there |
| `.share(path, Access::ReadOnly \| Access::ReadWrite)` | Shares another folder or a single file |
| `run_interactive(argv)` | Rewrites Windows paths in `argv` (`C:\x`, `c:/x`, `--flag=C:\x`) to container paths and shares the existing ones read-write. Turn this off with `.translate_path_args(false)` |
| `hannibal::container_path(p)` | Returns the container path for host path `p`, for building your own arguments |
| `.env(key, value)` | Sets an environment variable in the container, e.g. to point the agent at a shared config folder. Host environment variables are not passed through |

* Paths are resolved to their real location (symlinks, junctions, letter case), and
  overlapping shares are combined: a share inside another one with the same access is
  dropped, and one with different access overrides that subtree (e.g. a read-only
  folder inside a read-write one).
* Shared files appear owned by root, which git refuses as "dubious ownership", and
  Git for Windows usually checks out CRLF line endings. So when anything is shared,
  hannibal passes `GIT_CONFIG_*` environment variables that mark all repositories safe
  and copy the host's `core.autocrlf`. Turn this off with `.git_interop(false)`.
* Shares are fixed when the container starts; a running agent can't be given more.
* Only paths on a drive letter can be shared. UNC paths (`\\server\share`) fail.
* Shared folders keep Windows semantics: names are case-insensitive, and files created
  on the host appear owned by `root` with mode `777`.

## Persistent containers

By default each run gets a fresh container that is deleted afterwards. Give the sandbox a
name to keep one instead:

```rust
Sandbox::new("my-agent:1.0-3f2a9c")
    .image_tar(r"C:\my-app\my-agent.tar")
    .name("my-agent-dev")                 // [a-z0-9][a-z0-9_.-]{0,62}
    .working_dir(r"C:\src\app")
    .run_interactive(&["my-agent"])?;

for c in hannibal::list_containers()? {   // name, image, mounts, created/last used…
    println!("{} {} {:?}", c.name, c.image, c.last_used_at);
}
hannibal::remove_container("my-agent-dev")?;
```

* The first run creates the container; later runs reuse it, with everything installed or
  changed in it (packages, files outside the shares, the home directory). It is stopped
  between runs.
* The image, the shares (folder and access) and the networking are fixed when the
  container is created. A later run that asks for different ones fails with a list of the
  differences; use the same settings, remove the container, or use another name. Starting
  in a subfolder of a share is fine, and so is a different command or environment.
* MXC keeps the containers (WSLC can't list them itself), each in its own store under
  `%LOCALAPPDATA%\Microsoft\MXC\wslc\named-containers\`. `list_containers` includes
  containers other MXC users made, so prefix your names.
* One run at a time per container.
* This needs MXC's named containers (`WslcConfig::name`), from the MXC branch
  `user/crloewen/wslc-named-containers`. The workspace patches `mxc-sdk` to a local
  checkout at `C:\cDev\mxc` (`[patch.crates-io]` in `Cargo.toml`).

## Agents

`hannibal::agents` builds on persistent containers to give every agent app (Claude Code,
Codex, …) the same "keep my agent around" feature and the same CLI flags. An **agent** is a
named persistent container that belongs to one app and is bound to the folder it was created
in:

```rust
use hannibal::agents::{self, AgentCommand, AgentSpec, Agents};

let mut args: Vec<String> = std::env::args().skip(1).collect();
let command = agents::take_agent_args(&mut args)?;   // strips --agent/--new-agent/--list-agents/--delete-agent
let agents = Agents::new("my-app")?;                  // agent "dev" → container "my-app-dev"
let cwd = std::env::current_dir()?;
match command {
    Some(AgentCommand::New(name)) => {
        let agent = agents.create(&name, AgentSpec::new(tag, &cwd).image_tar(tar).label("version", v))?;
        agent.sandbox(&cwd)?.run_interactive(&argv)?;    // keep `agent` alive until the run ends
    }
    Some(AgentCommand::Run(name)) => { let agent = agents.open(&name)?; agent.sandbox(&cwd)?.run_interactive(&argv)?; }
    Some(AgentCommand::List) => print!("{}", agents.table(&[("VERSION", "version")])?.unwrap_or_default()),
    Some(AgentCommand::Delete(name)) => { agents.delete(&name)?; }
    None => { /* a throwaway Sandbox, as before */ }
}
```

| API | Effect |
|---|---|
| `take_agent_args(&mut args)` | Removes one of `--new-agent <name>`, `--agent <name>`, `--list-agents`, `--delete-agent <name>` (also `--flag=value`, not after `--`) and returns it as an `AgentCommand`. Two of them is an error |
| `Agents::new(app)` | The app's agents. `app` is `[a-z0-9-]`, up to 24 characters; agent names are `[a-z0-9][a-z0-9_.-]*` and fit the 63-character container name with `<app>-` |
| `create(name, AgentSpec)` | Records a new agent: image (+ tar), folder, and the app's labels (e.g. base image, tool version). Fails if the name is taken. The container is created by the first run |
| `open(name)` / `get(name)` / `list()` | An existing agent / its `AgentInfo` / all of them, with status, created, last used and disk size |
| `agent.sandbox(cwd)` | A `Sandbox` with the agent's container name, image and folder share, starting in `cwd` when it is inside the folder and in the folder otherwise (`start_dir`). Add shares, env and run it as usual |
| `delete(name)` | Removes the container and the record (not the folder). Fails while the agent runs |
| `table(label_columns)` | The list as a text table: AGENT, STATUS, the given labels, FOLDER, CREATED, LAST USED, SIZE |

* hannibal records agents in `%LOCALAPPDATA%\hannibal\agents\<app>\<name>.json`; MXC keeps
  the container. An `<name>.lock` file is held while an `Agent` handle is alive, which is how
  `list` shows an agent as running and why `delete` refuses it.
* If a new agent's container never gets created (the run failed early), dropping the
  `Agent` forgets it again, so the name can be reused.
* An agent's image and folder are fixed: a different image means a new agent. Shares
  outside the folder must be the same on every run (see "Persistent containers").

## How it works

```
your-app.exe ──> hannibal ──> mxc-sdk [wslc] ──> wslcsdk.dll ──> WSLC utility VM
     │                                                               │
 Windows console (raw VT)                                container (fresh per run, or named)
     ⇅ framed stdin / raw stdout over MXC pipes  ⇄  hannibal-pty-shim ── openpty ── agent
```

WSLC has no TTY API yet, so the agent runs under `hannibal-pty-shim`, a static Linux binary.
hannibal's `build.rs` compiles it for `x86_64-unknown-linux-musl` and embeds it in the
library. At run time hannibal writes it to `%LOCALAPPDATA%\hannibal\pty-shim\`
(`hannibal-pty-shim-<hash>`), mounts that directory read-only into the container and
starts the agent through it, so
**images need nothing special** (just `/bin/sh`). The shim runs the agent on a
pseudo-terminal and speaks a small framing protocol
(`hannibal-protocol`) over MXC's stdin and stdout pipes: `DATA`, `RESIZE{cols,rows}` and
`EOF`.

## Crates

| Crate | What it is |
|---|---|
| `crates/hannibal` | The library: `Sandbox` (`run`, `spawn`, `run_interactive`, folder sharing, persistent containers) |
| `crates/hannibal-protocol` | Framing codec shared by the host and the shim |
| `crates/hannibal-pty-shim` | In-container PTY helper (Linux; built and embedded by `crates/hannibal/build.rs`) |

## Requirements

* Windows 11 with **WSL ≥ 3.0.5** (`wsl --update`).
* Rust ≥ 1.93 (MSVC), plus `rustup target add x86_64-unknown-linux-musl` for the
  embedded shim. Linking uses `rust-lld`, so no Linux toolchain is needed.

## Shipping an app built on hannibal

* `wslcsdk.dll` must sit next to your exe. `mxc-sdk`'s build script stages it into
  `target\<profile>\`.
* Export your image with `wslc save -o image.tar name:tag` and pass it to `image_tar`. Use
  content-versioned tags: if the tag is already in the store, the tar is not re-imported.

If anything is missing or WSLC isn't available, the run fails with an error saying so.
See [`claude-code-wslc-mxc`](../claude-code-wslc-mxc) for a complete example.

## Known limitations

* When stdin is not a console (piped), the agent still sees a TTY. Input is forwarded as
  typed keystrokes, and the end of input is delivered as `^D`.
* MXC's default store allows one live session at a time, so concurrent runs fail with a
  sharing violation (HRESULT `0x80070020`). The same happens for up to about a minute
  after a crashed run, until WSLC reaps its session.
* Windows/x64 hosts only. Containers run x86-64 Linux images.
