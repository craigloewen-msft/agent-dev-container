# hannibal

Run AI agents in **WSL containers (WSLC)** through **MXC**, with a real interactive
terminal, from any Rust application on Windows.

```rust
use hannibal::Sandbox;

let exit_code = Sandbox::new("my-agent:1.0-3f2a9c")
    .image_tar(r"C:\my-app\my-agent.tar")
    .run_interactive(&["my-agent", "--some-flag"])?;
```

That call starts a fresh WSL container from the image (importing the tar on first use),
connects the Windows console to a pseudo-terminal inside it, and returns the agent's exit
code. The container gets **full network access** (MXC bridged networking). hannibal sets
nothing else: no host mounts and no host environment.

## How it works

```
your-app.exe ──> hannibal ──> mxc-sdk [wslc] ──> wslcsdk.dll ──> WSLC utility VM
     │                                                               │
 Windows console (raw VT)                                   container (fresh per run)
     ⇅ framed stdin / raw stdout over MXC pipes  ⇄  hannibal-pty-shim ── openpty ── agent
```

WSLC has no TTY API yet, so the agent runs under `hannibal-pty-shim`, a static Linux binary.
hannibal's `build.rs` compiles it for `x86_64-unknown-linux-musl` and embeds it in the
library. At run time hannibal writes it to `%LOCALAPPDATA%\hannibal\pty-shim\<hash>\`,
mounts that directory read-only into the container and starts the agent through it, so
**images need nothing special** (just `/bin/sh`). The shim runs the agent on a
pseudo-terminal and speaks a small framing protocol
(`hannibal-protocol`) over MXC's stdin and stdout pipes: `DATA`, `RESIZE{cols,rows}` and
`EOF`.

## Crates

| Crate | What it is |
|---|---|
| `crates/hannibal` | The library: `Sandbox` (`run`, `spawn`, `run_interactive`) |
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
