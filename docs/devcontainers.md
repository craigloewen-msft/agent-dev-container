# Dev containers

`agent-dev-container <agent>` runs the agent in a **temporary dev container**: a fresh
container built from the workspace's dev container definition (`devcontainer.json`, the
format VS Code, Codespaces and the `devcontainer` CLI use), deleted when the agent exits.
The definition is the source of truth: tools come from its image, Dockerfile and features,
and extra folders from its mounts.

## Options

| Option | Meaning |
|---|---|
| `--config <file>` | Use this definition instead of the workspace's |
| `--rebuild` | Rebuild the image from the definition: pull the base image and features again, and reinstall the features. A Dockerfile is built again without the cache, but its `FROM` image isn't pulled again |
| `--shell` | Runs `bash` instead of the agent, e.g. `agent-dev-container claude --shell -c "sudo apt-get install -y jq"` |
| `--attach` | Opens a shell in the container a run of the agent is already running for this folder (see [Attaching](#attaching)) |

## Attaching

`agent-dev-container claude --attach` opens a shell in the dev container another
`agent-dev-container claude` is running for the same workspace (found like a run finds
it), instead of starting a new one. Run it in a second terminal while claude runs, e.g. to
watch what it does or try a command in its environment.

* The shell is the container user's default shell (from `/etc/passwd`; else `bash`, else
  `sh`), with the run's environment (proxy, git and `AGENT_DEV_CONTAINER_CONFIG`
  variables), in the current folder when it's in the workspace and in the workspace
  otherwise. Arguments go to the shell: `agent-dev-container claude --attach -- -c "ps aux"`.
* With several runs for the workspace, it attaches to the newest. With none, it fails
  and starts nothing.
* Exiting the shell leaves the run alone. When the run ends, its container is deleted, and
  the attached shell with it.
* It runs `wslc --session <run's session> exec -it`, so it needs the `wslc` CLI (WSL ≥ 3.0.5).
  Runs record themselves in `%LOCALAPPDATA%\agent-dev-container\runs\` while their
  container runs.

## What a run does

1. **Workspace:** the nearest folder (cwd or above) with `.devcontainer\devcontainer.json`
   or `.devcontainer.json`, else the git root, else cwd.
2. **Definition:** `--config FILE`, else the workspace's, else the agent's template
   written to `.devcontainer\devcontainer.json` (commit it with your project).
3. **Approve:** nothing in the definition is used until you approve it. If the definition,
   its Dockerfile, a local feature or a file the Dockerfile copies differs from the version
   you last approved for that definition file, the changes are listed and you're asked
   `Approve it? [y/N]` (see [Approval](#approval)). Declining, or running without a terminal,
   runs the version approved before; a definition that was never approved doesn't run. The
   agent's own template needs no approval.
4. **Build:** the approved image (or Dockerfile) plus features with `wslc build`, tagged by
   content hash. It's built straight into the MXC image store the run uses (see the notes
   below), so it's ready to start. A new store has no disk yet, so there the image is built
   in `wslc`'s store and saved as a tar in `%LOCALAPPDATA%\agent-dev-container\images\`
   for MXC to import.
5. **Run:** a fresh container starts, runs the create and start commands, then the agent,
   in cwd when it's inside the workspace, otherwise in the workspace. If the container
   doesn't have the agent (e.g. the definition was created for another one), the run stops
   with exit code 127 and names the feature to add.
   `AGENT_DEV_CONTAINER_CONFIG` holds the definition's container path, and the agent is
   told it may edit it to get tools or folders. When the agent exits, the container is
   deleted. If the definition changed during the run, you're asked to approve it as
   above: approved, its image is built into the run's image store, which the next run
   reuses, so the next run starts it at once. Nothing is started, since every run runs the
   lifecycle commands in its own fresh container. Declined, the definition, its Dockerfile
   and its local features are restored to the approved version. Changed build context files
   aren't, as they can be your work: they're not used, and you're asked again on the next run.

## Approval

The agent can edit its own definition, and a definition reaches beyond the container:
`${localEnv:X}` copies a Windows environment variable into it, mounts share host folders,
and the image build reads the Dockerfile's build context and local features, wherever they
are. So the version that runs is always one you approved:

* Approved versions (the definition's text, its Dockerfile's and the files its build reads)
  are kept per definition file in `%LOCALAPPDATA%\agent-dev-container\approved\`, which is
  never shared with a container. Every run using that file shares the approval.
* The review lists each changed property (`+` added, `-` removed, `~` changed), with
  variables as written, so environment variables show by name, never by value; then the
  changed Dockerfile lines; then the changed files of local features and the build context,
  with their changed lines (for the build context, the first 400); then notes: which Windows
  environment variables it reads (new ones marked), which host folders it newly shares, which
  ports it newly forwards, and build inputs outside the workspace. Comments and formatting
  don't count as changes. Control and text-direction characters are shown as escapes, e.g.
  `\u{1b}`.
* Nothing on a network share (`\\server\share`, or a link to one) is opened before you
  approve it, since Windows could sign in to that server. The definition and its Dockerfile
  are read for the review, so they can't be on one; use a mapped drive. A build context or
  local feature can, and the review names the share. Its files aren't shown or checked for
  changes, so approving it approves whatever is there when it's built.
* A definition you didn't write (e.g. one committed to a repository you cloned) is
  reviewed in full before its first run.
* Of the build context, only what the Dockerfile uses counts: the sources of its `COPY`, `ADD`
  and `RUN --mount=type=bind`, without what `.dockerignore` ignores. If a source has a variable
  or the Dockerfile has another `# syntax`, that's the whole context. Changing any other file
  needs no approval, so with `COPY . .`, use a `.dockerignore` to be asked less often.
* Builds get a copy of the approved files, so nothing else is in their build context. A link to
  a file is copied as that file, wherever it is, and the review says where; links to folders
  and network shares are left out, and the review names them. So are all links in a WSL
  distro's folders, which Windows can't follow. Files only an `ONBUILD` of the base image uses
  aren't found, so `COPY` them yourself.
* Up to 100 MB of these files are kept per definition. The review says when there's more.
  Changes to such files still need approval, but once they've changed, the approved version
  can't be built again: declining then uses its image if it's still there (a build context's
  only), and otherwise the run stops.
* Versions up to 1.1 didn't record these files, so a definition with local features or copied
  files is reviewed once more after updating, and doesn't run without a terminal until then.
* `--rebuild` rebuilds the approved version. To forget approvals, delete the folder.
* If the workspace or a read-write mount contains `%LOCALAPPDATA%\agent-dev-container`,
  the agent could approve its own changes, and you're warned.

### What the build can read

The limits in [folder-access.md](folder-access.md) are for the container the agent runs in, not
for the image build. The definition is yours and you approve it, so its build may read any host
file it points to: a build context or local feature outside the workspace, and the files that
links in either lead to. It can also use the network. The agent can read what ends up in the
image, so check what the build reads before you approve a definition you didn't write.

A downloaded feature is someone else's files, and the review doesn't show them. So one with a
link that could lead out of its own folder is refused when it's downloaded.

## Supported definition

| Property | On MXC |
|---|---|
| `image`, `build.dockerfile`/`context`/`args`/`target` | `wslc build` |
| `features` | OCI (`ghcr.io/...`) and local (`./x`) features, installed in `installsAfter`/`dependsOn` order with options as env |
| `containerEnv`, `remoteEnv` | Process environment; image metadata (`devcontainer.metadata` label) merges first |
| `containerUser`, `remoteUser` | The user everything runs as (the image's last `USER`) |
| `mounts` with `type=bind` | Extra shares: `source` is the Windows path, `target` must be its WSL path (`/mnt/d/...`); `readonly` works. In a [WSL distro](wsl.md) workspace, a Linux `source` is a distro folder and `target` must be the same path |
| `mounts` with `type=volume` | Named volumes that last across runs, for folders to keep but not share with Windows, e.g. `"source=${devcontainerId}-node_modules,target=${containerWorkspaceFolder}/node_modules,type=volume"`. See [Volumes](#volumes) |
| `onCreateCommand`, `updateContentCommand`, `postCreateCommand` | Every run (each is a new container), in the workspace; a failure stops the run |
| `forwardPorts`, `appPort` | Windows `127.0.0.1:<port>` forwards to the container's port (MXC port mappings, TCP, relayed by MXC's filtering proxy, so network filtering stays on). `appPort` takes Docker's `windows:container` form. Like Docker's `-p`, only servers listening on `0.0.0.0` are reachable, so start dev servers with e.g. `vite --host`. If a port is already in use on Windows, the run goes without that port, with a warning. From a WSL distro, `localhost:<port>` reaches it only with mirrored networking; use a Windows browser otherwise |
| `postStartCommand`, `postAttachCommand` | Every run; a failure warns |
| Variables | `${localWorkspaceFolder}`, `${containerWorkspaceFolder}`, their `Basename`s, `${localEnv:X}`, `${containerEnv:X}`, `${devcontainerId}` |

Warned about and ignored: `initializeCommand` (never runs on the host), `runArgs`,
`privileged`, `capAdd`, `securityOpt`, `init`, `portsAttributes`, other hosts' ports in
`forwardPorts`, `workspaceMount`, a different
`workspaceFolder`, volume mounts without a `source` (they'd be gone after every run), other
mount types (`tmpfs`, ...), feature container settings, options a feature doesn't have (if a
newer version of the feature has the option, `--rebuild` downloads the feature again).
Compose definitions fail.
Parsing, features and merging come from the [`devcontainer-spec`](../crates/devcontainer-spec)
crate.

## Volumes

A `type=volume` mount keeps a container folder across runs in a disk of its own, without
sharing it with Windows. It suits dependencies and caches that are slow on a share and don't
need to be on Windows, such as `node_modules` in the workspace:

```jsonc
"mounts": [
  "source=${devcontainerId}-node_modules,target=${containerWorkspaceFolder}/node_modules,type=volume"
]
```

* `source` names the volume: letters, digits, `_`, `.` and `-`, starting with a letter or
  digit. Case is ignored. Definitions that use the same name share the volume, so include
  `${devcontainerId}` (or `${localWorkspaceFolderBasename}`) to keep it to one workspace.
* The first run that uses a volume creates it, up to 128 GB, growing as it's used. It's owned
  by the container's user, and filled with what the image has at `target`, if anything.
  `readonly` mounts it read-only.
* The volume hides that folder of the workspace in the container: Windows keeps its own
  `node_modules` (an empty folder is made for the mount if there's none), and the container
  sees the volume's.
* Volumes live in the run's MXC store (`store\slot-<n>\volumes\<name>.vhdx`), so a run uses
  the free store that has its volumes. A run alongside another that holds that store gets a
  new, empty volume in its own store (the run says which volumes are new). A store that
  passes 20 GB is deleted with its volumes (only its image disk counts toward that), and so
  is an unused store other than the first after 30 days. To start a volume over, give it a
  new name.
* In a [WSL distro](wsl.md) workspace, a volume inside the workspace is moved on top of the
  NFS mount of the workspace before the command starts.

## Need to know

* **Changing a definition can add host mounts or pass Windows environment variables in**,
  and an agent can edit its own definition. That's why a changed definition only runs
  after you approve it in a terminal (see [Approval](#approval)).
* **Limiting which registries images come from is up to WSL.** Images are pulled and built by
  `wslc`, which applies WSL's own policy, "Allowlist for WSL container registries"
  (`HKLM\SOFTWARE\Policies\WSL\WSLContainerRegistryAllowlist`). MXC's allowlist
  (`HKLM\SOFTWARE\Policies\Mxc\WslcAllowedImageRegistries`) only covers images MXC pulls
  itself, so it doesn't apply to dev containers.
* Anything installed outside the definition is gone when the agent exits. Project files
  and the agent's config are on Windows and are kept.
* The agent's own CLI comes from the definition too, typically as a feature. It can update
  itself during a run, but the update is gone afterwards; `--rebuild` picks up the latest,
  for the definition it's run with.
* Runs can run at once, also in the same folder. Each uses its own MXC store in
  `%LOCALAPPDATA%\agent-dev-container\store\`, since a store allows one live session, so
  the first run alongside another builds and imports its image into a new store (see
  [Known limitations](architecture.md#known-limitations)). Each store lists the images
  built into it in `store\slot-<n>\images.txt`. The first build into a store pulls the
  definition's base image there once, by digest, so it matches `wslc`'s.
* Images are `agent-dev-container:<hash>`, so each change to a definition builds a new one.
  Only each definition file's current image is kept: older ones are removed from
  `%LOCALAPPDATA%\agent-dev-container\images\`, the `wslc` build store and MXC's store.
  A definition not used for 30 days (or deleted) loses its image too; one in a WSL distro
  isn't checked for deletion, so its image stays for the 30 days. Images less than an
  hour old are never removed. Removing images doesn't shrink a store's disk, so a store is
  deleted before a run once it passes 20 GB, and that run builds and imports its image
  again.
  Features are cached in `%LOCALAPPDATA%\agent-dev-container\features\`.
* `WSLC_SESSION` picks the wslc session builds run in.
