# Agent dev containers

`agency-dev-container <agent>` runs the agent in an **agent dev container** unless you ask for
`--temporary`: a container that's kept between runs, built from the workspace's dev
container definition (`devcontainer.json`, the format VS Code, Codespaces and the
`devcontainer` CLI use). The definition is the source of truth: tools come from its image,
Dockerfile and features, and extra folders from its mounts. The container is a cache of
it, reused while the definition doesn't change and recreated (after asking) when it does.

## Options

| Option | Meaning |
|---|---|
| (none) | The workspace's agent dev container for this agent, created if needed |
| `--agent <name>` | A specific one, from any folder; created for this workspace if new |
| `--config <file>` | Use this definition (remembered by the agent) |
| `--rebuild` | Recreate the container from the definition, pulling the base image and features again |
| `--temporary` | A fresh container from the definition, deleted when the agent exits |
| `--shell` | Runs `bash` instead of the agent, e.g. `agency-dev-container claude --shell -c "sudo apt-get install -y jq"` |
| `agency-dev-container --list-agents` | Every agent dev container: agent, status, folder, definition, times and disk size |
| `agency-dev-container --delete-agent [<name>]` | Deletes the container (this workspace's by default), not the folder or definition |

## What a run does

1. **Workspace:** the nearest folder (cwd or above) with `.devcontainer\devcontainer.json`
   or `.devcontainer.json`, else the git root, else cwd.
2. **Agent dev container:** `--temporary` none; `--agent NAME` (created if new; it must
   run the same agent); else the workspace's first one for this agent that isn't running;
   else a new one named after the folder (`My Project` → `my-project`, `my-project-2`, …).
3. **Definition:** `--config FILE`, else the agent dev container's, else the workspace's,
   else the agent's template written to `.devcontainer\devcontainer.json` (commit it with
   your project).
4. **Build:** the image (or Dockerfile) plus features with `wslc build`, saved as a tar and
   cached by content hash in `%LOCALAPPDATA%\agency-dev-container\images\`.
5. **Compare:** if the container exists and its mounts, image or create commands changed,
   the changes are listed (mounts first) and you're asked `Recreate its container now?
   [Y/n]`. Declining, or running without a terminal, keeps the old container. Environment
   and start commands apply without recreating.
6. **Run:** the agent starts in cwd when it's inside the workspace, otherwise in the
   workspace. `AGENCY_DEV_CONTAINER_CONFIG` holds the definition's container path, and the
   agent is told it may edit it to get tools or folders. If it changed during the run,
   you're asked as above, and the agent continues its conversation in the new container.

## Supported definition

| Property | On MXC |
|---|---|
| `image`, `build.dockerfile`/`context`/`args`/`target` | `wslc build` |
| `features` | OCI (`ghcr.io/...`) and local (`./x`) features, installed in `installsAfter`/`dependsOn` order with options as env |
| `containerEnv`, `remoteEnv` | Process environment; image metadata (`devcontainer.metadata` label) merges first |
| `containerUser`, `remoteUser` | The user everything runs as (the image's last `USER`) |
| `mounts` with `type=bind` | Extra shares: `source` is the Windows path, `target` must be its WSL path (`/mnt/d/...`); `readonly` works |
| `onCreateCommand`, `updateContentCommand`, `postCreateCommand` | Once per container, in the workspace; a failure stops the run |
| `postStartCommand`, `postAttachCommand` | Every run; a failure warns |
| Variables | `${localWorkspaceFolder}`, `${containerWorkspaceFolder}`, their `Basename`s, `${localEnv:X}`, `${containerEnv:X}`, `${devcontainerId}` |

Warned about and ignored: `initializeCommand` (never runs on the host), `runArgs`,
`privileged`, `capAdd`, `securityOpt`, `init`, ports, `workspaceMount`, a different
`workspaceFolder`, volume mounts, feature container settings. Compose definitions fail.
Parsing, features and merging come from the [`devcontainer-spec`](../crates/devcontainer-spec)
crate.

## Need to know

* **Changing a definition can add host mounts**, and an agent can edit its own
  definition. That's why changes that need a new container are only applied after an
  interactive confirm that lists them.
* **Your organization's image policy applies.** When an administrator sets MXC's registry
  allowlist (`HKLM\SOFTWARE\Policies\Mxc\WslcAllowedImageRegistries`), a definition whose
  `image` (or Dockerfile `FROM`) is from another registry fails before anything is pulled
  or started, saying which registries are allowed and how to fix it. This applies even to
  images already cached.
* Recreating loses anything installed outside the definition. Project files and the
  agent's config are on Windows and are kept.
* The agent's own CLI comes from the definition too, typically as a feature. Installed for
  `remoteUser`, it can update itself in the container, and a rebuild picks up the latest.
* One run per agent dev container at a time (`<name>.lock` is held while it runs). While
  one runs, another run in the same workspace creates a second one. `--delete-agent`
  refuses a running one.
* Agent dev containers take disk space (see `--list-agents`). Delete ones you no longer
  need. Image tars aren't pruned: delete old ones in `%LOCALAPPDATA%\agency-dev-container\images\`.
* Records are `%LOCALAPPDATA%\agency-dev-container\agents\<name>.json`. Containers are MXC named
  containers `agency-dev-container-<name>`; images are `agency-dev-container:<hash>`. Features are
  cached in `%LOCALAPPDATA%\agency-dev-container\features\`.
* `WSLC_SESSION` picks the wslc session builds run in.
