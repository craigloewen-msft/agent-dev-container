# hannibal

Run AI agents in **WSL containers (WSLC)** with **MXC** containment policies applied and a
real interactive terminal, from any Rust application on Windows.

```rust
use hannibal::{Agent, Sandbox};

let agent = Agent::new(
    "my-agent",
    Sandbox::new("my-agent:1.0-3f2a9c").image_tar(r"C:\my-app\my-agent.tar"),
    ["my-agent"],
)?
.pass_env("MY_AGENT_API_KEY");

let exit_code = agent.launch(&std::env::current_dir()?, &["--some-flag"])?;
```

That one call:

1. starts a fresh WSL container from the image, importing the tar on first use;
2. mounts the workspace read-write as the working directory;
3. mounts a persistent home (`%LOCALAPPDATA%\hannibal\agents\<name>\home`) as `HOME`;
4. forwards only the environment variables you list, and only if they are set;
5. applies the network policy (by default, egress only to TCP 443 on public addresses);
6. puts the Windows console in raw VT mode and connects it to a pseudo-terminal in the
   container, with keystrokes, Ctrl+C, colours, Unicode and window resizes all forwarded;
7. returns the agent's exit code and restores the console.

## How it works

```
your-app.exe ──> hannibal ──> mxc-sdk [wslc] ──> wslcsdk.dll ──> WSLC utility VM
     │                                                               │
 Windows console (raw VT)                                   container (fresh per run)
     ⇅ framed stdin / raw stdout over MXC pipes  ⇄  hannibal-pty-shim ── openpty ── agent
```

* **MXC** ([microsoft/mxc](https://github.com/microsoft/mxc), crate `mxc-sdk`) turns a
  policy (filesystem, network, environment, resources) into a WSLC container. For filtered
  networking it starts an egress gateway (proxy) container and points `HTTPS_PROXY`,
  `NODE_USE_ENV_PROXY=1` and related variables at it.
* **WSLC has no TTY API yet**, so hannibal ships `hannibal-pty-shim`, a static Linux binary
  that is mounted read-only into the container at launch. It runs the agent on a
  pseudo-terminal and speaks a small framing protocol (`hannibal-protocol`) over MXC's
  stdin and stdout pipes: `DATA`, `RESIZE{cols,rows}` and `EOF`. When MXC and WSLC gain
  native TTY support, the shim can be replaced without changing the public API.

## Crates

| Crate | What it is |
|---|---|
| `crates/hannibal` | The library: `Sandbox`, `Agent`, `NetworkPreset`/`EgressRules`, preflight checks, interactive console bridge |
| `crates/hannibal-protocol` | Framing codec shared by the host and the shim |
| `crates/hannibal-pty-shim` | In-container PTY helper (Linux, build for `x86_64-unknown-linux-musl`) |

## Requirements

* Windows 11 with **WSL ≥ 3.0.5** (`wsl --update`). Check with `wslc version`.
* Rust ≥ 1.93 (MSVC), plus `rustup target add x86_64-unknown-linux-musl` for the shim.
  Linking uses `rust-lld` (see `.cargo/config.toml`), so no Linux toolchain is needed.

## Shipping an app built on hannibal

These files must sit **next to your exe**:

| File | From |
|---|---|
| `wslcsdk.dll` | Staged into `target\<profile>\` by `mxc-sdk`'s build script. It is loaded only from the exe's directory. |
| `mxc-wslc-gateway.tar` | Same as above. Needed only for `NetworkPreset::Filtered`. |
| `linux\hannibal-pty-shim` | `cargo build -p hannibal-pty-shim --release --target x86_64-unknown-linux-musl`. Needed only for interactive runs. |
| your image tar | `wslc build -t name:tag ...` then `wslc save -o image.tar name:tag` |

`Sandbox::preflight` / `Agent::preflight` check all of this, plus whether WSLC is available
on the machine, and return a printable report with a fix for each failed check.

`PtyShim::locate` looks for the shim in `%HANNIBAL_PTY_SHIM%`, then `<exe dir>\linux\`,
then `<exe dir>\`, then cargo's musl output directories next to the exe's target directory.

See [`claude-code-wslc-mxc`](../claude-code-wslc-mxc) for a complete example, including a
`build.ps1` that produces a self-contained `dist\` folder.

## API overview

```rust
use hannibal::{EgressRules, NetworkPreset, PtyShim, Sandbox};

let sandbox = Sandbox::new("alpine:latest")
    .cpus(4)
    .memory_mb(4096)
    .mount_rw(r"C:\src\project")          // visible at /mnt/c/src/project
    .mount_ro(r"C:\tools")
    .workdir(r"C:\src\project")
    .env("FOO", "bar")
    .network(NetworkPreset::Filtered(
        EgressRules::https_public_only().allow_tcp_port(22),
    ));

let out = sandbox.run("ls -la && id")?;                        // captured, non-interactive
let process = sandbox.spawn("long-running-thing")?;            // live mxc_sdk::v1::MxcProcess
let code = sandbox.run_interactive(&["sh"], &PtyShim::locate()?)?; // interactive TTY
```

Network presets:

| Preset | Behaviour |
|---|---|
| `Filtered(EgressRules)` (default: `https_public_only()`) | Egress denied by default. Allows the listed TCP ports to any address *except* loopback, RFC 1918, link-local, CGNAT, multicast and reserved ranges (`hannibal::network::NON_PUBLIC_IPV4`). Ingress and host loopback are denied. Enforced by MXC's egress gateway. |
| `Isolated` | No network, including DNS. |
| `Bridged` | Unrestricted. |

### Image stores

Images are cached in a WSLC session store (default `%LOCALAPPDATA%\hannibal\store`).

* **Use content-versioned tags.** If the tag is already in the store, the tar is *not*
  re-imported, so reusing a tag silently runs stale content.
* **One live session per store.** WSLC lets only one live session use a store at a time.
  If the store is busy (a concurrent run, or a crashed run whose session WSLC hasn't reaped
  yet, which takes up to about a minute), hannibal falls back to `store-1`, `store-2`, ...
  (`Sandbox::store_slots`, default 4). Each store imports the image on its first use.
* Filtered and isolated networking refuse registry pulls. Supply a tar, or warm the store
  with a `Bridged` run first.

## Development

```powershell
cargo build --workspace
cargo clippy --workspace --all-targets
cargo test --workspace                                   # unit tests

# End-to-end tests against real WSL containers
cargo build -p hannibal-pty-shim --release --target x86_64-unknown-linux-musl
cargo test -p hannibal --test wslc -- --ignored --test-threads 1

# Interactive shell in a sandbox (cwd mounted read-write). Bridged by default, because
# filtered and isolated networking can't pull images that aren't in the store yet.
cargo run -p hannibal --example shell -- --net bridged node:24 bash
```

## Known limitations

* **Network filtering is by IP and port, not by domain.** `https_public_only()` allows
  HTTPS to *any* public address. DNS is forwarded whenever any egress is allowed, which
  makes DNS-based exfiltration possible (a known MXC limitation).
* Only HTTP(S)-proxy-aware clients get through the filter: MXC enforces it with a proxy
  rather than transparently. Tools that ignore `HTTPS_PROXY` fail to connect. On Node, use
  Node ≥ 24 so `NODE_USE_ENV_PROXY` is honoured, and note that busybox `wget` can't `CONNECT`.
* When stdin is not a console (piped), the agent still sees a TTY. Input is forwarded
  as typed keystrokes, and the end of input is delivered as `^D`.
* If the host process is killed, WSLC tears down the container when it reaps the
  orphaned session, which takes up to about a minute.
* Windows/x64 hosts only. Containers run x86-64 Linux images.
