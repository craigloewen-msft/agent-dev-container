# Running from WSL

`agent-dev-container` also runs from inside a WSL distro, on folders in the distro
(`~/src/my-project`) as well as Windows folders (`/mnt/c/...`):

```bash
cd ~/src/my-project
agent-dev-container claude          # same options as on Windows
```

The container sees distro folders **at the same path** (`/home/me/src/my-project`), owned
by you, with Linux semantics (case-sensitive names, permissions, symlinks).

## Installing

1. Install `agent-dev-container.exe` on Windows (see [Quick start](../README.md#quick-start)).
2. In the distro:

   ```bash
   curl -fsSL https://raw.githubusercontent.com/craigloewen-msft/agent-dev-container/main/scripts/install-wsl.sh | bash
   # or, from a clone (Windows or distro side):
   bash scripts/install-wsl.sh
   ```

The installer:

* finds `agent-dev-container.exe` at `$AGENT_DEV_CONTAINER_EXE`, else on the Windows
  `PATH`, else in `%LOCALAPPDATA%\Programs\agent-dev-container` or `%USERPROFILE%\.cargo\bin`;
* installs [WSLc-remote](https://github.com/craigloewen-msft/WSLc-remote) (`wslc`), from this
  repo's [`third_party/wslc-remote`](../third_party/wslc-remote) at the same ref, and the
  NFS server it needs, `wslc-remote-unfsd` (UNFS3 built from source with WSLc-remote's
  patches; stock `unfsd` builds empty files that are opened to append);
* installs the `agent-dev-container` launcher in `~/.local/bin` and records the `.exe`'s
  location in `~/.config/agent-dev-container/wsl.conf`;
* runs `wslc _check`, which checks that containers can reach the distro.

Options: `--ref REF` (git ref to install from, default `main`), `--dir DIR` (default
`~/.local/bin`), `--skip-deps` (don't build `wslc-remote-unfsd`).

Requirements: WSL ≥ 3.0.5, interop enabled in the distro, and WSL's localhost forwarding
(on by default with NAT networking, or `networkingMode=mirrored`).

## How it works

```
distro                               Windows                              container VM
──────                               ───────                              ────────────
agent-dev-container (launcher) ───► agent-dev-container.exe
                                       cwd \\wsl.localhost\<distro>\...
wslc _serve <folder> --json   ◄────── asks the distro to serve its folders
  unfsd on 127.0.0.1:<port>            once MXC starts the container, mounts ─► NFS mount at the
        ▲                              them with wslc.exe in its session         same Linux path
        └──────────────────── localhost forwarding ──────────────────────────┘
```

* **The launcher** runs `agent-dev-container.exe` through interop, so the run starts in
  `\\wsl.localhost\<distro>\<folder>`. It passes where WSLc-remote is and your distro
  user (`AGENT_DEV_CONTAINER_WSLC`, `AGENT_DEV_CONTAINER_WSL_USER`, through `WSLENV`) and
  turns `--config` paths into Windows paths. Everything else is passed as it is.
* **Distro folders** (the workspace, definition mounts, the definition's own folder) can't
  be shared over virtiofs like Windows folders. Instead, each is served from the distro by
  `wslc _serve`: a userspace NFS server on the distro's `127.0.0.1`, as your user.
  Read-only shares are exported read-only.
* **The mounts** are made by `agent-dev-container.exe` itself, not MXC (MXC only shares
  Windows folders). The run's command first waits for its mounts. Once MXC has started the
  container, `wslc.exe --session <session> system session run` (root in the container's
  VM) finds the container's process by a token in that command, then `nsenter`s its mount
  namespace and mounts each folder. MXC names a run's session after its container, and
  `agent-dev-container` gives each run a generated `container_name`. If a mount fails, the run is stopped.
* While a run uses a distro, a process in it keeps the distro running, so WSL doesn't stop
  it (and its servers) when started from Windows.
* Servers are reused across runs and restarted if the distro was. `wslc _served` lists
  them, `wslc _unserve <folder>` stops one.
* In a distro workspace, git settings come from the distro's git (`core.autocrlf`), and a
  new definition is written as your user.
* **Windows folders** (`/mnt/c/...`) work as on Windows: interop starts the run in
  `C:\...`, and they're shared over virtiofs at `/mnt/c/...`.

Mounts in a definition can use Linux paths. In a distro workspace, an absolute Linux path
is a folder in the same distro, and the target must be the same path:

```jsonc
"mounts": [ "source=/home/me/data,target=/home/me/data,type=bind,readonly" ]
```

## Limitations

* `agent-dev-container.exe` must be installed on Windows. The distro side is only the
  launcher and WSLc-remote.
* **Linux paths in the agent's arguments aren't shared or translated** (only Windows paths
  are, see [folder-access.md](folder-access.md)). Add the folder as a mount in the definition.
* The container image needs `sh`, `grep`, `mkdir` and `mount` (most images have them); the
  NFS client is in WSL's VM.
* NFS mounts are made after the container starts (the command waits up to 90s for them).
  If a mount fails, the run fails. They rely on MXC naming a run's WSLC session after its
  container, which isn't part of MXC's API.
* NFS mounts are `hard`: if the connection to a folder's server stalls (or its server is
  stopped during a run), programs using the folder wait for it rather than get I/O errors,
  which could leave files truncated. If a run hangs this way, end it (close the window, or
  kill the agent's process); its container and mounts go with it.
* A distro's root (`/`) can't be shared. Folders in another distro (`\\wsl.localhost\Other\...`)
  work only if WSLc-remote is installed there too, at `~/.local/bin/wslc`, for a user with
  your name.
* The NFS servers listen on the distro's `127.0.0.1` only, without authentication: other
  local processes and users could reach them while they run.
