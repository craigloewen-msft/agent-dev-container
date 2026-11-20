# Host config

`Sandbox::config` makes the agent use the user's Windows config, live. The path is shared
read-write and linked into the container user's home. A sign-in, setting or history saved
in any container (fresh or persistent) or on Windows is there for all of them.

```rust
use hannibal::{HostConfig, Sandbox};

Sandbox::new("my-agent:1.0")
    .config(HostConfig::home_dir(".my-agent"))               // %USERPROFILE%\.my-agent      ↔ ~/.my-agent
    .config(HostConfig::home_file(".my-agent.json", "{}"))   // %USERPROFILE%\.my-agent.json ↔ ~/.my-agent.json
    // or a folder exposed through an environment variable instead of a home link:
    // .config(HostConfig::dir(r"D:\cfg").env("MY_AGENT_CONFIG_DIR"))
    .run_interactive(&["my-agent"])?;
```

## Need to know

* Nothing is copied, merged or locked. Concurrent runs share the config the way concurrent
  processes on Windows do.
* A missing path is created first: a folder, or a file with the given content. Setup done
  in a container is then saved on Windows.
* The links (`ln -sfn`) are made at the start of every run, so new and persistent
  containers both get them. If the container already has a real file or folder there,
  it's left alone and a warning is printed on stderr.
* `.link(rel)` adds another `$HOME/<rel>` link. `.env(var)` sets `var` to the container path.
* Writes through a symlinked single file work: the agent saving `~/.my-agent.json` updates
  the Windows file and keeps the link.
