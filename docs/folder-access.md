# Folder access

Nothing on the host is visible to the container unless it's shared. A shared path appears
at its WSL location (`C:\src\my-project` → `/mnt/c/src/my-project`). Under `/mnt` the
container sees only the shared paths and the directories leading to them.

This is about the running container. The image build isn't limited this way: see
[What the build can read](devcontainers.md#what-the-build-can-read).

* The **workspace** (see [devcontainers.md](devcontainers.md)) is shared read-write, and
  the agent starts in the current folder at its WSL path.
* The definition's **bind mounts** are shared too:
  `"mounts": ["source=D:\\data,target=/mnt/d/data,type=bind,readonly"]`. The target must be
  the source's WSL path. Changes apply on the next run (after you approve them).
* **Windows paths in the arguments** (`C:\x`, `c:/x`, `--flag=C:\x`) are rewritten to
  container paths and shared read-write if they exist: `agent-dev-container claude -- --add-dir
  D:\shared-lib` gives Claude `/mnt/d/shared-lib`.
* The agent's **Windows config** is shared, with only its data writable (e.g. [Claude's](agents/claude.md#config)).
* Nothing else on the host is visible. The container's network access is limited to a
  hard-coded allowlist (Anthropic, GitHub and npm on port 443: `ALLOWED_HOSTS`,
  `ALLOWED_RANGES` and `GITHUB_RANGES` in `sandbox.rs`, enforced by MXC's
  filtering proxy, so only proxy-aware TCP clients such as curl, git over HTTPS and npm reach out,
  also when the run forwards ports; images let `sudo` keep the proxy variables), and no host
  environment variables, except ones the definition names with `${localEnv:X}`. A
  definition only runs once you've approved it, so the agent can't add mounts or
  variables for itself (see [Approval](devcontainers.md#approval)).

## Need to know

* Paths are resolved to their real location (symlinks, junctions, letter case). Overlapping
  shares are combined.
* **git** works on shared repositories: shared files are owned by root ("dubious
  ownership"), and Git for Windows usually checks out CRLF line endings, so agent-dev-container sets
  `GIT_CONFIG_*` variables that mark every repository safe and copy the host's
  `core.autocrlf`.
* Only paths on a drive letter can be shared. UNC paths (`\\server\share`) fail, except
  folders in WSL distros (`\\wsl.localhost\<distro>\...`), which are shared over NFS at
  their Linux path: see [wsl.md](wsl.md). A mount can't be a link to a network share
  either; use a mapped drive.
* Shared folders keep Windows semantics: names are case-insensitive, and host files
  appear as `root`, mode `777`.

## Git repositories are read-only

Git on Windows runs programs named in a repository's hooks and config: `core.fsmonitor` on
every `git status`, including VS Code's background refresh. Hooks, pagers, filter drivers
and `sshCommand` work the same way. So every `.git` and bare repository in a read-write
share (found before the run, skipping `node_modules`, `target` and virtual environments) is
mounted **read-only**, and the container can't remount it. It still works for `git status`,
`diff`, `log` and `blame`. Commit, stage, stash, switch branches and `git config` fail: the
agent is told to leave its changes in the working tree for you to commit.

A bare repository is any folder that git would use as one, whatever its name: it has a
`HEAD`, and either `objects` and `refs` or a `commondir`. One that is the shared folder
itself, or has work trees in it, stays writable, since the agent works in there. The `.git`
of those work trees, and git's `worktrees\<name>` folders for them, are still read-only.

Up to 100,000 folders of each share are searched. You're warned before the run and when it
ends if a share has more: repositories that weren't found are writable in the container, so
share a smaller folder.

A repository whose `.git` (or own folder, if it's bare) has a Windows path longer than 259
characters can't be mounted read-only. The run still starts, but the repository is writable
in the container, and you're warned before the run and when it ends.

When the run ends, `src/guard.rs` warns (it doesn't undo anything) about:

* **a repository created in the container** (`git init`, `clone`, a planted `.git` or bare
  repository). Its files belong to you, so git on Windows trusts its hooks and settings.
  Check them before using it, or delete it.
* **changed hooks or settings of a bare repository that stayed writable**.
* **changes to a `core.hooksPath` folder** in the work tree (e.g. `.husky`) and its
  subfolders (with the same ones skipped). Those hooks run at your next commit. Husky 9 sets
  it to `.husky/_`, whose scripts run the hooks in `.husky`, so both folders are checked.
  Files are compared by their contents, or by size and date if they're over 64 MiB or can't
  be read. Links are compared, but not the files they lead to.

Not covered: a repository created in the container that VS Code opens *during* the session
(the warning only comes at exit), repositories inside skipped folders, behind links to
folders or past the first 100,000 folders of a share, and other files that Windows tools
run, such as `.vscode/settings.json` and tasks, `.envrc` and `package.json` scripts.