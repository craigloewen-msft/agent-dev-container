# How it works

```
your-app.exe ──> hannibal ──> mxc-sdk [wslc] ──> wslcsdk.dll ──> WSLC utility VM
     │                                                               │
 Windows console (raw VT)                                container (fresh per run, or an agent's)
     ⇅ framed stdin / raw stdout over MXC pipes  ⇄  hannibal-pty-shim ── openpty ── agent
```

WSLC has no TTY API yet, so the agent runs under `hannibal-pty-shim`, a static Linux binary.
`build.rs` compiles it for `x86_64-unknown-linux-musl` and embeds it in the library. At run
time hannibal writes it to `%LOCALAPPDATA%\hannibal\pty-shim\hannibal-pty-shim-<hash>`,
mounts that folder read-only and starts the agent through it. Images need nothing special,
just `/bin/sh`. The shim runs the agent on a pseudo-terminal and uses a small framing
protocol over MXC's stdin and stdout pipes: `DATA`, `RESIZE{cols,rows}` and `EOF`.

| Crate | What it is |
|---|---|
| `crates/hannibal` | The library: `Sandbox`, `HostConfig`, `agents`, `devcontainer`, `tools` |
| `crates/devcontainer-spec` | `devcontainer.json` and Features: parsing, ordering, merging, feature build (engine-independent) |
| `crates/hannibal-protocol` | Framing codec shared by the host and the shim |
| `crates/hannibal-pty-shim` | In-container PTY helper, built and embedded by `crates/hannibal/build.rs` |

## Host folders

Everything is under `%LOCALAPPDATA%\hannibal\`:

| Folder | Contents |
|---|---|
| `pty-shim\` | The embedded shim, by hash |
| `tools\<tool>\` | Injected tools, see [tools.md](tools.md) |
| `agents\<app>\` | Agent records, see [devcontainers.md](devcontainers.md) |
| `images\` | Built dev container images (tars), by content hash |
| `features\` | Downloaded Features |

## Known limitations

* When stdin is piped, the agent still sees a TTY. Input is forwarded as keystrokes, and
  the end of input arrives as `^D`.
* MXC's default store allows **one live session at a time**. A concurrent run fails with a
  sharing violation (`0x80070020`). The same happens for up to a minute after a crashed
  run, until WSLC reaps its session.
* Windows/x64 hosts only. Containers run x86-64 Linux images.
