# Sharing folders

Nothing on the host is visible to the container unless you share it. A shared path
appears at its WSL location (`C:\src\app` → `/mnt/c/src/app`). Under `/mnt` the container
sees only the shared paths and the directories leading to them.

| Call | Effect |
|---|---|
| `.working_dir(dir)` | Shares `dir` read-write and starts the command there |
| `.share(path, Access::ReadOnly \| Access::ReadWrite)` | Shares another folder or a single file |
| `run_interactive(argv)` | Rewrites Windows paths in `argv` (`C:\x`, `c:/x`, `--flag=C:\x`) to container paths and shares the ones that exist read-write. Turn this off with `.translate_path_args(false)` |
| `hannibal::container_path(p)` | The container path for host path `p` |
| `.env(key, value)` | Sets an environment variable. Host environment variables are not passed through |
| `.config(HostConfig)` | Shares the user's config live, see [host-config.md](host-config.md) |

## Need to know

* Paths are resolved to their real location (symlinks, junctions, letter case). Overlapping
  shares are combined. A share inside another with the same access is dropped. One with
  different access overrides that subtree.
* **git:** shared files are owned by root ("dubious ownership"), and Git for Windows
  usually checks out CRLF line endings. When anything is shared, hannibal sets `GIT_CONFIG_*`
  variables that mark every repository safe and copy the host's `core.autocrlf`. Turn this
  off with `.git_interop(false)`.
* Shares are fixed when the container starts.
* Only paths on a drive letter can be shared. UNC paths (`\\server\share`) fail.
* Shared folders keep Windows semantics: names are case-insensitive, and host files
  appear as `root`, mode `777`.
