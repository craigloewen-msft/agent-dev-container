# Folder access

Nothing on the host is visible to the container unless it's shared. A shared path appears
at its WSL location (`C:\src\my-project` → `/mnt/c/src/my-project`). Under `/mnt` the
container sees only the shared paths and the directories leading to them.

* The **workspace** (see [devcontainers.md](devcontainers.md)) is shared read-write, and
  the agent starts in the current folder at its WSL path.
* The definition's **bind mounts** are shared too:
  `"mounts": ["source=D:\\data,target=/mnt/d/data,type=bind,readonly"]`. The target must be
  the source's WSL path. Changes apply on the next run (after you approve them).
* **Windows paths in the arguments** (`C:\x`, `c:/x`, `--flag=C:\x`) are rewritten to
  container paths and shared read-write if they exist: `agency-dev-container claude -- --add-dir
  D:\shared-lib` gives Claude `/mnt/d/shared-lib`.
* The agent's **Windows config** is shared read-write (e.g. [Claude's](agents/claude.md#config)).
* Nothing else on the host is visible. The container has network access, except to
  example.com's addresses (a hard-coded block list in `sandbox.rs`, enforced by MXC's
  filtering proxy, so only proxy-aware TCP clients such as curl, npm and pip reach out; a
  run with `forwardPorts` has full network access instead), and no host
  environment variables, except ones the definition names with `${localEnv:X}`. A
  definition only runs once you've approved it, so the agent can't add mounts or
  variables for itself (see [Approval](devcontainers.md#approval)).

## Need to know

* Paths are resolved to their real location (symlinks, junctions, letter case). Overlapping
  shares are combined.
* **git** works on shared repositories: shared files are owned by root ("dubious
  ownership"), and Git for Windows usually checks out CRLF line endings, so agency-dev-container sets
  `GIT_CONFIG_*` variables that mark every repository safe and copy the host's
  `core.autocrlf`.
* Only paths on a drive letter can be shared. UNC paths (`\\server\share`) fail, except
  folders in WSL distros (`\\wsl.localhost\<distro>\...`), which are shared over NFS at
  their Linux path: see [wsl.md](wsl.md).
* Shared folders keep Windows semantics: names are case-insensitive, and host files
  appear as `root`, mode `777`.
