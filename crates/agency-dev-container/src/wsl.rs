//! Folders in WSL distros (`\\wsl.localhost\<distro>\...`), shared with the container over
//! NFS.
//!
//! MXC shares Windows folders over virtiofs, which can't reach a distro's own files, so a
//! distro folder is served from inside the distro by [WSLc-remote]'s `wslc _serve` (a
//! userspace `unfsd` on the distro's `127.0.0.1`, which WSL's localhost forwarding makes
//! reachable from the container's VM) and [`nfs`](crate::nfs) mounts it into the container at
//! the same path it has in the distro. Servers are reused across runs; `--delete-agent` stops the
//! ones no other agent uses. While a run uses a distro, a process in it keeps it running, so
//! WSL doesn't shut the distro (and its servers) down when started from Windows.
//!
//! WSLc-remote is installed in the distro by `scripts/install-wsl.sh`, which also installs
//! the `agency-dev-container` launcher; the launcher passes where it is in
//! [`WSLC_ENV`]. Without it, `~/.local/bin/wslc` is used.
//!
//! [WSLc-remote]: https://github.com/craigloewen-msft/WSLc-remote

use crate::nfs::NfsMount;
use crate::paths::{self, Access};
use crate::{Error, Result};
use std::collections::BTreeMap;
use std::process::{Child, Command, Stdio};

/// The path of WSLc-remote's `wslc` in the distro, set by the launcher.
pub(crate) const WSLC_ENV: &str = "AGENCY_DEV_CONTAINER_WSLC";
/// The distro user to serve folders as, set by the launcher (default: the distro's default user).
pub(crate) const USER_ENV: &str = "AGENCY_DEV_CONTAINER_WSL_USER";

/// Runs `wslc` (WSLc-remote) with the given arguments: `$1` is its path (empty for the
/// default), the rest go to it. Its folder and `~/.local/bin` (where `unfsd` is installed)
/// are put on `PATH`.
const RUN_WSLC: &str = r#"w=${1:-$HOME/.local/bin/wslc}; shift
if [ ! -x "$w" ]; then
  echo "WSLc-remote is not installed in this distro ($w is missing). Install it with agency-dev-container's WSL installer (scripts/install-wsl.sh)." >&2
  exit 3
fi
PATH="${w%/*}:$HOME/.local/bin:$PATH"; export PATH
"#;

/// The folders of distro shares served for one run, and what keeps their distros running.
#[derive(Default)]
pub(crate) struct Served {
    /// The NFS mounts to make in the container, outer folders first.
    pub mounts: Vec<NfsMount>,
    /// The distro git's `core.autocrlf` in the working directory, when that's in a distro.
    pub autocrlf: Option<String>,
    _keep_alive: Vec<KeepAlive>,
}

/// Serves `shares` (normalized host paths in WSL distros, see [`paths::wsl_path`]) and reads
/// the distro git's `core.autocrlf` in `git_dir` (a normalized host path) if that's in a
/// distro.
pub(crate) fn serve(shares: &[(String, Access)], git_dir: Option<&str>) -> Result<Served> {
    let git_dir = git_dir.and_then(paths::wsl_path);
    let mut by_distro: BTreeMap<String, Vec<(String, Access)>> = BTreeMap::new();
    for (host, access) in shares {
        let (distro, linux) = paths::wsl_path(host).expect("serve gets WSL paths");
        if linux == "/" {
            return Err(Error::Config(format!("cannot share {host}: the root of a distro can't be shared")));
        }
        by_distro.entry(distro).or_default().push((linux, *access));
    }
    if let Some((distro, _)) = &git_dir {
        by_distro.entry(distro.clone()).or_default();
    }
    let mut served = Served::default();
    for (distro, folders) in by_distro {
        served._keep_alive.push(KeepAlive::start(&distro));
        let git = git_dir.as_ref().filter(|(d, _)| *d == distro).map(|(_, linux)| linux.as_str());
        let mut script = String::from(RUN_WSLC);
        script += r#"g=$1; shift
if [ -n "$g" ]; then printf 'autocrlf=%s\n' "$(git -C "$g" config --get core.autocrlf 2>/dev/null)"; fi
while [ $# -gt 0 ]; do
  if [ "$2" = ro ]; then "$w" _serve "$1" --ro --json || exit; else "$w" _serve "$1" --json || exit; fi
  shift 2
done
"#;
        let mut args = vec![git.unwrap_or_default().to_string()];
        for (linux, access) in &folders {
            args.push(linux.clone());
            args.push(if *access == Access::ReadOnly { "ro" } else { "rw" }.into());
        }
        let output = run(&distro, &script, &args)
            .map_err(|e| Error::Config(format!("serving {} from WSL distro {distro}: {e}", describe(&folders))))?;
        let invalid = |what: String| Error::Config(format!("WSLc-remote in WSL distro {distro} printed {what}"));
        // One share is printed per folder, in order.
        let mut folders = folders.into_iter();
        for line in output.lines() {
            if let Some(value) = line.strip_prefix("autocrlf=") {
                let value = value.trim().to_ascii_lowercase();
                served.autocrlf = matches!(value.as_str(), "true" | "false" | "input").then_some(value);
            } else if line.starts_with('{') {
                let share: ServedShare =
                    serde_json::from_str(line).map_err(|e| invalid(format!("an invalid share ({e}): {line}")))?;
                let (linux, access) = folders.next().ok_or_else(|| invalid(format!("an extra share: {line}")))?;
                served.mounts.push(NfsMount {
                    address: share.address,
                    port: share.port,
                    export: share.export,
                    container_path: linux,
                    read_only: access == Access::ReadOnly || share.read_only,
                });
            }
        }
        if let Some((linux, _)) = folders.next() {
            return Err(invalid(format!("no share for {linux}")));
        }
    }
    served.mounts.sort_by_key(|m| m.container_path.matches('/').count());
    Ok(served)
}

/// Stops serving `shares` (normalized host paths; those not in a distro are skipped), unless
/// a `wslc` volume uses them. Failures are returned as messages.
pub(crate) fn unserve(shares: &[(String, Access)]) -> Vec<String> {
    let mut by_distro: BTreeMap<String, Vec<(String, Access)>> = BTreeMap::new();
    for (host, access) in shares {
        if let Some((distro, linux)) = paths::wsl_path(host) {
            by_distro.entry(distro).or_default().push((linux, *access));
        }
    }
    let mut failures = Vec::new();
    for (distro, folders) in by_distro {
        let script = String::from(RUN_WSLC)
            + r#"while [ $# -gt 0 ]; do
  if [ "$2" = ro ]; then "$w" _unserve "$1" --ro; else "$w" _unserve "$1"; fi
  shift 2
done
"#;
        let args: Vec<String> = folders
            .iter()
            .flat_map(|(linux, access)| [linux.clone(), if *access == Access::ReadOnly { "ro" } else { "rw" }.into()])
            .collect();
        if let Err(e) = run(&distro, &script, &args) {
            failures.push(format!("could not stop serving {} from WSL distro {distro}: {e}", describe(&folders)));
        }
    }
    failures
}

fn describe(folders: &[(String, Access)]) -> String {
    folders.iter().map(|(linux, _)| linux.as_str()).collect::<Vec<_>>().join(", ")
}

/// Creates file `host` (a normalized host path in a distro, see [`paths::wsl_path`]) and its
/// folders as the distro user, with `contents`. Through `\\wsl.localhost` they would belong to
/// the distro's default user instead.
pub(crate) fn create_file(host: &str, contents: &str) -> Result<()> {
    use std::io::Write;
    let (distro, linux) = paths::wsl_path(host).expect("create_file gets a WSL path");
    let failed = |e: String| Error::Config(format!("creating {linux} in WSL distro {distro}: {e}"));
    // noclobber: never replace a file created meanwhile.
    let mut child = wsl(&distro)
        .args(["--exec", "sh", "-c", r#"mkdir -p -- "${1%/*}" && set -C && cat >"$1""#, "sh", &linux])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| failed(format!("could not run wsl.exe: {e}")))?;
    let written = child.stdin.take().expect("stdin is piped").write_all(contents.as_bytes());
    let output = child.wait_with_output().map_err(|e| failed(e.to_string()))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(failed(if stderr.is_empty() { format!("wsl.exe failed ({})", output.status) } else { stderr }));
    }
    written.map_err(|e| failed(e.to_string()))
}

/// A share printed by `wslc _serve --json`.
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct ServedShare {
    address: String,
    port: u16,
    export: String,
    read_only: bool,
}

/// `wsl.exe` running `bash -c script` in `distro` (as [`USER_ENV`] when set).
fn wsl(distro: &str) -> Command {
    let mut wsl = Command::new("wsl.exe");
    wsl.args(["-d", distro]);
    if let Some(user) = std::env::var(USER_ENV).ok().filter(|u| !u.is_empty()) {
        wsl.args(["-u", &user]);
    }
    // wsl.exe's own messages are UTF-16 unless asked for UTF-8.
    wsl.env("WSL_UTF8", "1");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        wsl.creation_flags(CREATE_NO_WINDOW);
    }
    wsl
}

/// Runs `script` (starting with [`RUN_WSLC`]) in `distro` with `args` after the `wslc`
/// path, returning its output, or its errors when it fails.
fn run(distro: &str, script: &str, args: &[String]) -> std::result::Result<String, String> {
    let wslc = std::env::var(WSLC_ENV).unwrap_or_default();
    let output = wsl(distro)
        .args(["--exec", "bash", "-c", script, "bash", &wslc])
        .args(args)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("could not run wsl.exe: {e}"))?;
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    if output.status.success() {
        return Ok(stdout);
    }
    // WSLc-remote's messages are colored; keep just the text.
    let stderr = strip_ansi(&String::from_utf8_lossy(&output.stderr));
    let stderr = stderr.trim();
    Err(if stderr.is_empty() { format!("wsl.exe failed ({})", output.status) } else { stderr.to_string() })
}

fn strip_ansi(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            for c in chars.by_ref() {
                if c.is_ascii_alphabetic() {
                    break;
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// A process in a distro that keeps it running until dropped (or this process exits): it
/// waits for its stdin, a pipe from here, to close.
struct KeepAlive(Option<Child>);

impl KeepAlive {
    fn start(distro: &str) -> Self {
        let child = wsl(distro)
            .args(["--exec", "sh", "-c", "cat >/dev/null"])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .ok();
        Self(child)
    }
}

impl Drop for KeepAlive {
    fn drop(&mut self) {
        // It ends by itself once its stdin is closed.
        if let Some(mut child) = self.0.take() {
            drop(child.stdin.take());
        }
    }
}
