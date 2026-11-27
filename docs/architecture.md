# How it works

```
agency-dev-container.exe ──> mxc-sdk [wslc] ──> wslcsdk.dll ──> WSLC utility VM
     │                                                   │
 Windows console (raw VT)                    container (temporary, one per run)
     ⇅ framed stdin / raw stdout over MXC pipes  ⇄  agency-dev-container-pty-shim ── openpty ── agent
```

WSLC has no TTY API yet, so the agent runs under `agency-dev-container-pty-shim`, a static Linux binary.
`build.rs` compiles it for `x86_64-unknown-linux-musl` and embeds it in `agency-dev-container.exe`. At
run time agency-dev-container writes it to `%LOCALAPPDATA%\agency-dev-container\pty-shim\agency-dev-container-pty-shim-<hash>`,
mounts that folder read-only and starts the agent through it. Images need nothing special,
just `/bin/sh`. The shim runs the agent on a pseudo-terminal and uses a small framing
protocol over MXC's stdin and stdout pipes: `DATA`, `RESIZE{cols,rows}` and `EOF`.

| Crate | What it is |
|---|---|
| `crates/agency-dev-container` | The app: CLI (`main.rs`), supported agents (`supported/`), dev containers (`agents.rs`, `devcontainer/`), sandbox and terminal |
| `crates/devcontainer-spec` | `devcontainer.json` and Features: parsing, ordering, merging, feature build (engine-independent) |
| `crates/agency-dev-container-protocol` | Framing codec shared by the host and the shim |
| `crates/agency-dev-container-pty-shim` | In-container PTY helper, built and embedded by `crates/agency-dev-container/build.rs` |
| `third_party/wslc-remote` | [WSLc-remote](https://github.com/craigloewen-msft/WSLc-remote) (git subtree), installed in WSL distros to serve their folders over NFS; see [wsl.md](wsl.md) |
| `scripts/install-wsl.sh`, `scripts/wsl/` | The WSL installer and launcher |

To update WSLc-remote: `git subtree pull --prefix third_party/wslc-remote https://github.com/craigloewen-msft/WSLc-remote main --squash`.

## Host folders

Everything is under `%LOCALAPPDATA%\agency-dev-container\`:

| Folder | Contents |
|---|---|
| `pty-shim\` | The embedded shim, by hash |
| `images\` | Built dev container images by content hash (`<hash>.json`, plus a `<hash>.tar` when built outside a store), and `index.json`: each definition file's current image |
| `store\` | MXC's image stores (`slot-<n>\storage.vhdx`), where images are built (listed in `slot-<n>\images.txt`) or imported, and runs run containers: each run leases the first one no other run holds (`slot-<n>.lock`) |
| `runs\` | The runs whose containers are running (`<session>.json`, held by `<session>.lock`), for `--attach` |
| `features\` | Downloaded Features |

## Known limitations

* When stdin is piped, the agent still sees a TTY. Input is forwarded as keystrokes, and
  the end of input arrives as `^D`.
* An MXC store allows **one live session at a time** (otherwise `0x80070020`, a sharing
  violation), so a run started while another is live gets its own store, `slot-1` and up.
  That store starts empty (no disk to build into), so the run builds its image as a tar
  and imports it first (and the disk takes about
  twice the image's size). Stores other than `slot-0` not used for 30 days are deleted.
* Windows/x64 hosts only. Containers run x86-64 Linux images. From a WSL distro, the
  Windows exe runs through interop ([wsl.md](wsl.md)).
