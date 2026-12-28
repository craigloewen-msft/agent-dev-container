# How it works

```
agent-dev-container.exe ──> mxc-sdk [wslc] ──> wslcsdk.dll ──> WSLC utility VM
     │                                                   │
 Windows console (raw VT)                    container (temporary, one per run)
     ⇅ framed stdin / raw stdout over MXC pipes  ⇄  agent-dev-container-pty-shim ── openpty ── agent
```

WSLC has no TTY API yet, so the agent runs under `agent-dev-container-pty-shim`, a static Linux binary.
`build.rs` compiles it for `x86_64-unknown-linux-musl` and embeds it in `agent-dev-container.exe`. At
run time agent-dev-container writes it to `%LOCALAPPDATA%\agent-dev-container\pty-shim\agent-dev-container-pty-shim-<hash>`,
mounts that folder read-only and starts the agent through it. Images need nothing special,
just `/bin/sh`. The shim runs the agent on a pseudo-terminal and uses a small framing
protocol over MXC's stdin and stdout pipes: `DATA`, `RESIZE{cols,rows}` and `EOF`.
`--attach` starts its shell through the shim too, which gives it the run's environment inside
the container, so attaching puts none of it on a Windows command line.

| Crate | What it is |
|---|---|
| `crates/agent-dev-container` | The app: CLI (`main.rs`), supported agents (`supported/`), dev containers (`agents.rs`, `devcontainer/`), sandbox and terminal |
| `crates/devcontainer-spec` | `devcontainer.json` and Features: parsing, ordering, merging, feature build (engine-independent) |
| `crates/agent-dev-container-protocol` | Framing codec shared by the host and the shim |
| `crates/agent-dev-container-pty-shim` | In-container PTY helper, built and embedded by `crates/agent-dev-container/build.rs` |
| `third_party/wslc-remote` | [WSLc-remote](https://github.com/craigloewen-msft/WSLc-remote) (git subtree), installed in WSL distros to serve their folders over NFS; see [wsl.md](wsl.md) |
| `scripts/install-wsl.sh`, `scripts/wsl/` | The WSL installer and launcher |

To update WSLc-remote: `git subtree pull --prefix third_party/wslc-remote https://github.com/craigloewen-msft/WSLc-remote main --squash`.

## Host folders

Everything is under `%LOCALAPPDATA%\agent-dev-container\`:

| Folder | Contents |
|---|---|
| `pty-shim\` | The embedded shim, by hash. Other versions' shims not used for 30 days are removed when no run is live |
| `builds\` | The files of image builds in progress. Folders older than a day, left by interrupted builds, are removed |
| `images\` | Built dev container images by content hash (`<hash>.json`, plus a `<hash>.tar` when built outside a store), and `index.json`: each definition file's current image and last `--rebuild` |
| `store\` | MXC's image stores (`slot-<n>\storage.vhdx`), where images are built (listed in `slot-<n>\images.txt`) or imported, and runs run containers: each run leases the first one no other run holds (`slot-<n>.lock`) |
| `runs\` | The runs whose containers are running (`<session>.json`, held by `<session>.lock`), for `--attach` |
| `pending\` | What each run's git and config checks compare against (`<id>.json`, held by `<id>.lock`), removed once the run has been checked. If a run doesn't end cleanly, the next run checks it |
| `features\` | Downloaded Features |
| `approved\` | The approved version of each definition file (`<key>.json`), and the files its image build reads (`<key>\`, by hash) |

## Known limitations

* When stdin is piped, the agent still sees a TTY. Input is forwarded as keystrokes, and
  the end of input arrives as `^D`, repeated whenever no input is waiting until the command
  exits. A program that ignores `^D` keeps running. So does bash when the input ends partway
  through a line at its prompt: end the input with a newline.
* An MXC store allows **one live session at a time** (otherwise `0x80070020`, a sharing
  violation), so a run started while another is live gets its own store, `slot-1` and up.
  That store starts empty (no disk to build into), so the run builds its image as a tar
  and imports it first (and the disk takes about
  twice the image's size). Stores other than `slot-0` not used for 30 days are deleted.
* Windows/x64 hosts only. Containers run x86-64 Linux images. From a WSL distro, the
  Windows exe runs through interop ([wsl.md](wsl.md)).
