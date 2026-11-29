//! NFS mounts in the container, for folders served from WSL distros ([`wsl`](crate::wsl)).
//!
//! MXC can only share Windows folders, and the WSLC SDK can't run commands in a session's
//! VM, so the mounts are made with the `wslc` CLI attached to the run's MXC session
//! (`wslc --session NAME system session run`), which runs as root in the VM. MXC names a
//! run's session after its container: the `container_name` every run is given
//! ([`run_name`]).
//!
//! The run's command starts with [`Mounts::wait`], which waits for the mounts and carries a
//! token unique to the run. Once MXC has started the run, [`Mounts::mount`] finds a process
//! in the VM whose command line has the token (in another mount namespace than the VM's),
//! enters its mount namespace with `nsenter -m`, and makes each mount point and mount there.
//! Checks of what is already mounted read `/proc/PID/mounts` from the VM's side, because
//! inside the namespace `/proc/self` belongs to the container's PID namespace. Named volumes
//! inside an NFS mount (e.g. `node_modules` in the workspace) are mounted by Docker before it,
//! so they're bound aside and back on top of it, and the command also waits for that.

use crate::{Error, Result};
use std::hash::{BuildHasher, Hasher};
use std::io::Read;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// How long the mount step may take, including waiting for the servers and the command.
const MOUNT_TIMEOUT: Duration = Duration::from_secs(90);
/// How long the command waits for its mounts, in tenths of a second.
const WAIT_TENTHS: u32 = 900;
/// The first part of a run's token, which [`Mounts::mount`] joins to the rest only in the VM so
/// its own command line doesn't have it.
const TOKEN_PREFIX: &str = "adcnfs";

/// An NFSv3 export to mount in the container, with the options `vers=3,proto=tcp,nolock,hard`
/// and the server's port for both NFS and MOUNT.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NfsMount {
    /// The server's IP address, as seen from the WSLC session VM (e.g. `127.0.0.1`).
    pub address: String,
    /// The server's port, used for both the NFS and MOUNT protocols.
    pub port: u16,
    /// The exported path on the server (e.g. `/home/me/proj`).
    pub export: String,
    /// The absolute path to mount it at in the container.
    pub container_path: String,
    pub read_only: bool,
}

fn random_hex() -> String {
    format!("{:016x}", std::collections::hash_map::RandomState::new().build_hasher().finish())
}

/// A fresh `container_name` for a run, which names its MXC session (also used to remove old
/// images from MXC's store).
pub(crate) fn run_name() -> String {
    format!("agency-dev-container-run-{}", random_hex())
}

/// The NFS mounts of one run.
#[derive(Debug, Clone)]
pub(crate) struct Mounts {
    session: String,
    /// The token's part after [`TOKEN_PREFIX`].
    token: String,
    mounts: Vec<NfsMount>,
    /// The container paths of the run's named volumes. Docker mounts them before the NFS
    /// mounts are made, so one inside an NFS mount is moved on top of it.
    volumes: Vec<String>,
}

impl Mounts {
    /// `mounts` (outer folders first) for the run in MXC session `session`, which has named
    /// volumes at container paths `volumes`.
    pub(crate) fn new(session: String, mounts: Vec<NfsMount>, mut volumes: Vec<String>) -> Self {
        // Outer volumes first, so they're moved back before the ones inside them.
        volumes.sort();
        Self { session, token: random_hex(), mounts, volumes }
    }

    pub(crate) fn mounts(&self) -> &[NfsMount] {
        &self.mounts
    }

    /// The volumes inside NFS mount `mount`.
    fn volumes_in<'a>(&'a self, mount: &'a NfsMount) -> impl Iterator<Item = &'a str> {
        self.volumes.iter().map(|v| v.as_str()).filter(move |v| is_under(v, target(mount)))
    }

    /// Shell code, run first in the container, that waits until every mount is in place.
    pub(crate) fn wait(&self) -> String {
        let mut script = format!("__adc_run={TOKEN_PREFIX}{}; ", self.token);
        let wait = |condition: String, what: &str| {
            format!(
                "__adc_i=0; while ! {condition}; do \
                 __adc_i=$((__adc_i+1)); if [ \"$__adc_i\" -ge {WAIT_TENTHS} ]; then \
                 echo {msg} >&2; exit 125; fi; sleep 0.1; done; ",
                msg = sh_quote(&format!("agency-dev-container: {what} did not appear")),
            )
        };
        for mount in &self.mounts {
            let needle = sh_quote(&format!(" {} nfs ", mounts_escape(target(mount))));
            script += &wait(
                format!("grep -qF -- {needle} /proc/self/mounts"),
                &format!("the NFS mount {}", target(mount)),
            );
        }
        // A volume is in place once it's mounted after every NFS mount around it.
        for volume in &self.volumes {
            let around: Vec<&NfsMount> = self.mounts.iter().filter(|m| is_under(volume, target(m))).collect();
            if around.is_empty() {
                continue;
            }
            let needle = sh_quote(&format!(" {} ", mounts_escape(volume)));
            let mut patterns = format!("-e {needle}");
            for mount in around {
                patterns += &format!(" -e {}", sh_quote(&format!(" {} nfs ", mounts_escape(target(mount)))));
            }
            script += &wait(
                format!("grep -F {patterns} /proc/self/mounts | tail -n 1 | grep -qF -- {needle}"),
                &format!("the volume at {volume}"),
            );
        }
        script + "unset __adc_run __adc_i; "
    }

    /// Mounts the exports in the run's container, once MXC has started it.
    pub(crate) fn mount(&self) -> Result<()> {
        let failed = |e: String| Error::io("mounting WSL folders in the container", std::io::Error::other(e));
        let mut child = Command::new("wslc")
            .args(["--session", &self.session, "system", "session", "run", "sh", "-c"])
            .arg(self.mount_script())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| failed(format!("could not run wslc.exe (install WSL 3.0.5 or later): {e}")))?;
        let mut stderr = child.stderr.take();
        let reader = std::thread::spawn(move || {
            let mut text = String::new();
            if let Some(stderr) = stderr.as_mut() {
                let _ = stderr.read_to_string(&mut text);
            }
            text
        });
        let started = Instant::now();
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) if started.elapsed() < MOUNT_TIMEOUT => std::thread::sleep(Duration::from_millis(50)),
                Ok(None) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(failed(format!("timed out after {}s", MOUNT_TIMEOUT.as_secs())));
                }
                Err(e) => return Err(failed(format!("waiting for wslc.exe: {e}"))),
            }
        };
        let stderr = reader.join().unwrap_or_default();
        if status.success() {
            Ok(())
        } else {
            let stderr = stderr.trim();
            Err(failed(if stderr.is_empty() { format!("wslc.exe failed ({status})") } else { stderr.to_string() }))
        }
    }

    /// The script run as root in the session VM that finds the run's container and mounts the
    /// exports in it.
    fn mount_script(&self) -> String {
        // grep reads the token from stdin, so no command line here has it whole.
        let mut script = format!(
            "set -e; p1={TOKEN_PREFIX}; p2={token}; vm=$(readlink /proc/self/ns/mnt); PID=; i=0; \
             while [ -z \"$PID\" ]; do \
             for f in $(printf '%s%s\\n' \"$p1\" \"$p2\" | grep -lF -f - /proc/[0-9]*/cmdline 2>/dev/null); do \
             p=${{f#/proc/}}; p=${{p%/cmdline}}; n=$(readlink /proc/$p/ns/mnt 2>/dev/null || :); \
             if [ -n \"$n\" ] && [ \"$n\" != \"$vm\" ]; then PID=$p; break; fi; done; \
             if [ -z \"$PID\" ]; then i=$((i+1)); \
             if [ $i -ge 300 ]; then echo 'the container did not start its command' >&2; exit 1; fi; \
             sleep 0.1; fi; done; ",
            token = self.token,
        );
        for mount in &self.mounts {
            let target = target(mount);
            let server = format!("{}/{}", mount.address, mount.port);
            // Volumes inside the mount are bound aside before it hides them, and back on top
            // after (at a folder made in the export if it has none).
            let (mut aside, mut back) = (String::new(), String::new());
            for (i, volume) in self.volumes_in(mount).enumerate() {
                let v = sh_quote(volume);
                aside += &format!(
                    "A{i}=$(nsenter -t \"$PID\" -m mktemp -d); nsenter -t \"$PID\" -m mount --bind {v} \"$A{i}\"; "
                );
                back += &format!(
                    "nsenter -t \"$PID\" -m mkdir -p {v} || {{ echo {cannot} >&2; exit 1; }}; \
                     nsenter -t \"$PID\" -m mount --bind \"$A{i}\" {v}; \
                     nsenter -t \"$PID\" -m umount \"$A{i}\"; nsenter -t \"$PID\" -m rmdir \"$A{i}\"; ",
                    cannot = sh_quote(&format!("cannot make the folder for the volume at {volume} in {target}")),
                );
            }
            script += &format!(
                "T={t}; M={m}; \
                 i=0; until timeout 1 sh -c {probe} 2>/dev/null; do i=$((i+1)); \
                 if [ $i -ge 40 ]; then echo {unreachable} >&2; exit 1; fi; sleep 0.25; done; \
                 if grep -F -- \" $M nfs \" /proc/$PID/mounts | grep -qF -- {port_opt}; then :; else \
                 if grep -qF -- \" $M nfs \" /proc/$PID/mounts; then nsenter -t \"$PID\" -m umount -l \"$T\"; fi; \
                 {aside}nsenter -t \"$PID\" -m mkdir -p \"$T\"; \
                 nsenter -t \"$PID\" -m mount -i -t nfs -o {opts} {source} \"$T\"; {back}fi; ",
                t = sh_quote(target),
                m = sh_quote(&mounts_escape(target)),
                probe = sh_quote(&format!("exec 3<>/dev/tcp/{server}")),
                unreachable = sh_quote(&format!(
                    "cannot reach the NFS server at {}:{} from the WSLC session",
                    mount.address, mount.port
                )),
                port_opt = sh_quote(&format!(",port={},", mount.port)),
                opts = sh_quote(&options(mount)),
                source = sh_quote(&format!(":{}", mount.export)),
            );
        }
        script
    }
}

/// `s` quoted for a POSIX shell.
fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// `path` as `/proc/*/mounts` writes it (space, tab, newline and backslash octal-escaped).
fn mounts_escape(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    for c in path.chars() {
        match c {
            ' ' => out.push_str(r"\040"),
            '\t' => out.push_str(r"\011"),
            '\n' => out.push_str(r"\012"),
            '\\' => out.push_str(r"\134"),
            c => out.push(c),
        }
    }
    out
}

fn target(mount: &NfsMount) -> &str {
    match mount.container_path.trim_end_matches('/') {
        "" => "/",
        path => path,
    }
}

/// Whether container path `path` is inside folder `dir` (and not `dir` itself).
fn is_under(path: &str, dir: &str) -> bool {
    path.strip_prefix(dir).is_some_and(|rest| dir == "/" && !rest.is_empty() || rest.starts_with('/'))
}

/// The mount options for `mount`. `hard`, not `soft`: when the connection to the server
/// stalls, `soft` fails I/O after its retries, which let programs truncate and rewrite files
/// in the user's distro (a parallel build lost source files that way); `hard` waits for the
/// server instead, and a stuck process can still be killed.
fn options(mount: &NfsMount) -> String {
    let port = mount.port;
    format!(
        "{}vers=3,addr={},port={port},mountport={port},mountvers=3,mountproto=tcp,proto=tcp,nolock,hard,timeo=600,retrans=3",
        if mount.read_only { "ro," } else { "" },
        mount.address,
    )
}
