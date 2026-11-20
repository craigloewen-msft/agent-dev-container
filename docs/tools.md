# Injected tools

`hannibal::tools` keeps an agent's CLI on the **host** and injects it into containers.
Images don't include it, and [agents](devcontainers.md) never go stale, because every run uses
the version the host has now. The app says where the tool comes from. hannibal downloads,
verifies, updates and mounts it.

```rust
use hannibal::tools::{self, BoxError, Libc, Tool, ToolFile, ToolSource};

struct MySource;
impl ToolSource for MySource {
    fn latest_version(&self) -> Result<String, BoxError> {
        Ok(tools::get_text("https://example.com/my-agent/latest")?.trim().to_string())
    }
    fn files(&self, version: &str, libc: Libc) -> Result<Vec<ToolFile>, BoxError> {
        Ok(vec![ToolFile { path: "my-agent".into(), url: format!("https://example.com/my-agent/{version}/{libc}"), sha256: None, size: None }])
    }
}

let tool = Tool::new("my-agent", MySource).env("MY_AGENT_DISABLE_AUTOUPDATE", "1");
let libc = Libc::detect("my-image:1", None)?;   // once per image; cache it
let mut installed = tool.ensure(libc)?;         // first time: downloads; later: instant
Sandbox::new("my-image:1").tool(&installed).run_interactive(&["my-agent"])?;
let _ = installed.finish(std::time::Duration::ZERO); // result of a background update, if done
```

## How updates work

* `ensure` blocks only when nothing is installed. `on_progress` reports that download.
* Otherwise it uses the installed version right away and asks the source for the latest.
  If that's different, the new version downloads **in the background**, and the next run
  uses it. `finish(wait)` reports the result.
* If the check fails (offline), the installed version is used.
* `.pin(Some(version))` uses a fixed version. It's installed if missing, and the current
  version is left unchanged.

## Store

```text
%LOCALAPPDATA%\hannibal\tools\<tool>\
  state.json                    {"current": "...", "previous": "..."}
  update.lock                   held while installing or updating
  versions\<ver>\<gnu|musl>\    the files; first on PATH in the container
  versions\<ver>\<libc>.partial\ an unfinished download, resumed next time
  versions\<ver>\.in-use        shared-locked while a run uses this version
```

* The store is mounted **read-only**. [Agents](devcontainers.md) always mount it, so their fixed
  mounts don't change when tools are added or updated.
* Downloads resume where they stopped and are checked against the source's size and
  SHA-256. HTTP uses the Windows certificate store, so it works behind TLS-inspecting
  proxies, and honors `HTTPS_PROXY`.
* Two versions are kept (current and previous). Older ones are removed after an update,
  unless a run still uses them.
* The tool's folder goes first on `PATH` (`.bin_dir(rel)` picks a subfolder), and its
  `.env` is set.
* **MXC quirk:** MXC drops the image's environment once any variable is set. So runs with
  configs or tools get a default `PATH` and `HOME` (from `/etc/passwd`) in a short shell
  prelude.
