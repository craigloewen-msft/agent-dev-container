//! `agent-dev-container-pty-shim`: runs a command on a pseudo-terminal inside a container.
//!
//! ```text
//! agent-dev-container-pty-shim [--cols N] [--rows N] [--term TERM] -- <command> [args...]
//! agent-dev-container-pty-shim --attach -- <command> [args...]
//! ```
//!
//! stdin carries [`agent_dev_container_protocol`] frames (keystrokes, resizes, end of input); if it
//! closes without an EOF frame the host is gone and the session is hung up. stdout is the
//! raw terminal output, and the exit code is the command's (`128 + signal` if it was killed).
//! Diagnostics go to stderr.
//!
//! With `--attach` it becomes the command instead, on the terminal or pipes it was given, with
//! the environment of the container's first process.

#[cfg(target_os = "linux")]
fn main() {
    std::process::exit(linux::run());
}

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("agent-dev-container-pty-shim only runs on Linux (inside the container)");
    std::process::exit(127);
}

#[cfg(target_os = "linux")]
mod linux {
    use agent_dev_container_protocol::{read_frame, Frame};
    use std::ffi::{OsStr, OsString};
    use std::fs::File;
    use std::io::{self, Read, Write};
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::process::{CommandExt, ExitStatusExt};
    use std::process::{Command, ExitStatus, Stdio};
    use std::time::{Duration, Instant};

    const USAGE: &str =
        "usage: agent-dev-container-pty-shim [--attach | [--cols N] [--rows N] [--term TERM]] -- <command> [args...]";

    /// Variables of the container's first process that describe it rather than the run.
    const NOT_INHERITED: &[&[u8]] = &[b"PWD", b"OLDPWD", b"SHLVL", b"_", b"TERM"];

    /// Once the command has exited, the output counts as finished when nothing arrives for this long.
    const QUIET: Duration = Duration::from_millis(50);
    /// How long to wait for that quiet. After this, only output already in the terminal is taken.
    const DRAIN_TIME: Duration = Duration::from_millis(250);
    /// The most output to take after the command has exited, for a background process that never
    /// lets the terminal run empty. A terminal holds about 20 KB, so the command's own output fits.
    const DRAIN_BYTES: usize = 64 * 1024;

    struct Args {
        attach: bool,
        cols: u16,
        rows: u16,
        term: String,
        command: Vec<OsString>,
    }

    fn parse_args() -> Result<Args, String> {
        let mut args = Args { attach: false, cols: 80, rows: 24, term: "xterm-256color".into(), command: Vec::new() };
        let mut it = std::env::args_os().skip(1);
        while let Some(a) = it.next() {
            let flag = a.to_string_lossy().into_owned();
            let mut value =
                || it.next().map(|v| v.to_string_lossy().into_owned()).ok_or_else(|| format!("{flag} needs a value"));
            match flag.as_str() {
                "--attach" => args.attach = true,
                "--cols" => args.cols = value()?.parse().map_err(|_| "bad --cols")?,
                "--rows" => args.rows = value()?.parse().map_err(|_| "bad --rows")?,
                "--term" => args.term = value()?,
                "--" => {
                    args.command = it.collect();
                    break;
                }
                other => return Err(format!("unexpected argument {other:?}")),
            }
        }
        if args.command.is_empty() {
            return Err("missing command".into());
        }
        Ok(args)
    }

    pub fn run() -> i32 {
        let args = match parse_args() {
            Ok(a) => a,
            Err(e) => {
                eprintln!("agent-dev-container-pty-shim: {e}\n{USAGE}");
                return 2;
            }
        };
        let result = if args.attach { attach(&args.command) } else { run_with(args) };
        match result {
            Ok(code) => code,
            Err(e) => {
                eprintln!("agent-dev-container-pty-shim: {e}");
                1
            }
        }
    }

    /// Becomes `command`, so this only returns when that fails.
    fn attach(command: &[OsString]) -> io::Result<i32> {
        let environ = std::fs::read("/proc/1/environ")
            .map_err(|e| io::Error::new(e.kind(), format!("cannot read the container's environment: {e}")))?;
        let mut cmd = Command::new(&command[0]);
        cmd.args(&command[1..]);
        for pair in environ.split(|&b| b == 0) {
            let Some(end) = pair.iter().position(|&b| b == b'=') else { continue };
            let (key, value) = (&pair[..end], &pair[end + 1..]);
            if !key.is_empty() && !NOT_INHERITED.contains(&key) {
                cmd.env(OsStr::from_bytes(key), OsStr::from_bytes(value));
            }
        }
        Ok(cannot_start(&command[0], &cmd.exec()))
    }

    /// Reports that `program` can't be started, and returns the exit code a shell gives for it.
    fn cannot_start(program: &OsStr, e: &io::Error) -> i32 {
        eprintln!("agent-dev-container-pty-shim: cannot start {program:?}: {e}");
        if e.kind() == io::ErrorKind::NotFound {
            127
        } else {
            126
        }
    }

    fn run_with(args: Args) -> io::Result<i32> {
        let (master, slave) = open_pty(args.cols, args.rows)?;

        let mut cmd = Command::new(&args.command[0]);
        cmd.args(&args.command[1..])
            .env("TERM", &args.term)
            .stdin(Stdio::from(slave.try_clone()?))
            .stdout(Stdio::from(slave.try_clone()?))
            .stderr(Stdio::from(slave));
        if std::env::var_os("COLORTERM").is_none() {
            cmd.env("COLORTERM", "truecolor");
        }
        // SAFETY: only async-signal-safe calls between fork and exec.
        unsafe {
            cmd.pre_exec(|| {
                if libc::setsid() < 0 || libc::ioctl(0, libc::TIOCSCTTY as _, 0) < 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => return Ok(cannot_start(&args.command[0], &e)),
        };
        // Close our copies of the slave so reads on the master report EIO once the
        // command's side of the terminal is gone.
        drop(cmd);
        let session = child.id() as libc::pid_t;

        let input_master = File::from(master.try_clone()?);
        std::thread::spawn(move || input_loop(input_master, session));

        let master_fd = master.as_raw_fd();
        let mut master = File::from(master);
        let mut out = io::stdout().lock();
        let mut buf = vec![0u8; 32 * 1024];
        let mut exited: Option<ExitStatus> = None;
        let mut drain_until: Option<Instant> = None;
        let mut drained = 0;
        while drained < DRAIN_BYTES {
            if exited.is_none() {
                exited = child.try_wait()?;
                drain_until = exited.map(|_| Instant::now() + DRAIN_TIME);
            }
            // Once the command has exited, drain the terminal until it goes quiet. A background
            // process can keep printing, so the wait is limited.
            let timeout = match drain_until {
                Some(end) => end.saturating_duration_since(Instant::now()).min(QUIET),
                None => Duration::from_millis(100),
            };
            match poll_readable(master_fd, timeout.as_millis() as i32)? {
                false if exited.is_some() => break,
                false => continue,
                true => {}
            }
            match master.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    if exited.is_some() {
                        drained += n;
                    }
                    if out.write_all(&buf[..n]).and_then(|_| out.flush()).is_err() {
                        hang_up(session);
                        break;
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) if e.raw_os_error() == Some(libc::EIO) => break,
                Err(e) => return Err(e),
            }
        }

        let status = match exited {
            Some(s) => s,
            None => child.wait()?,
        };
        Ok(status.code().unwrap_or_else(|| 128 + status.signal().unwrap_or(0)))
    }

    fn input_loop(mut master: File, session: libc::pid_t) {
        let mut stdin = io::stdin().lock();
        loop {
            match read_frame(&mut stdin) {
                Ok(Some(Frame::Data(bytes))) => {
                    if master.write_all(&bytes).is_err() {
                        return;
                    }
                }
                Ok(Some(Frame::Resize { cols, rows })) => {
                    // The kernel delivers SIGWINCH to the terminal's foreground job.
                    let _ = set_size(master.as_raw_fd(), cols, rows);
                }
                Ok(Some(Frame::Eof)) => {
                    // "No more input", like ^D typed at a terminal, not a hangup: the
                    // program still gets to process what was already sent.
                    end_input(master);
                    return;
                }
                Ok(None) => {
                    hang_up(session);
                    return;
                }
                Err(e) => {
                    eprintln!("agent-dev-container-pty-shim: bad input stream: {e}");
                    hang_up(session);
                    return;
                }
            }
        }
    }

    /// Sends the EOF character each time the program is out of input, until the shim exits.
    /// Once isn't enough: after a partial line it only hands over that line, a shell switching
    /// to its prompt loses it, and it ends the input of just one of several readers.
    fn end_input(mut master: File) {
        let mut wait = Duration::from_millis(50);
        loop {
            let waiting = input_waiting(master.as_raw_fd());
            if !matches!(waiting, Ok(true)) {
                let sent = master.write_all(&[eof_char(master.as_raw_fd())]);
                if waiting.is_err() || sent.is_err() {
                    return;
                }
            }
            std::thread::sleep(wait);
            wait = (wait * 2).min(Duration::from_secs(1));
        }
    }

    /// Whether the terminal holds input (or an end of input) that the program hasn't read.
    fn input_waiting(master: RawFd) -> io::Result<bool> {
        // Opened for each check: an open slave would hide the command closing its side.
        let flags = libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC;
        // SAFETY: TIOCGPTPEER takes open flags and returns a new fd.
        let fd = unsafe { libc::ioctl(master, libc::TIOCGPTPEER as _, flags) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: the ioctl succeeded, so the fd is open and owned by us.
        let slave = unsafe { OwnedFd::from_raw_fd(fd) };
        poll_readable(slave.as_raw_fd(), 0)
    }

    fn eof_char(fd: libc::c_int) -> u8 {
        // SAFETY: tcgetattr fills a plain-old-data struct.
        unsafe {
            let mut t: libc::termios = std::mem::zeroed();
            if libc::tcgetattr(fd, &mut t) == 0 && t.c_cc[libc::VEOF] != 0 {
                t.c_cc[libc::VEOF]
            } else {
                0x04
            }
        }
    }

    fn hang_up(session: libc::pid_t) {
        // SAFETY: plain syscalls on the child's process group.
        unsafe {
            libc::kill(-session, libc::SIGHUP);
            libc::kill(-session, libc::SIGCONT);
        }
    }

    fn winsize(cols: u16, rows: u16) -> libc::winsize {
        libc::winsize { ws_row: rows.max(1), ws_col: cols.max(1), ws_xpixel: 0, ws_ypixel: 0 }
    }

    fn open_pty(cols: u16, rows: u16) -> io::Result<(OwnedFd, OwnedFd)> {
        let (mut master, mut slave) = (-1, -1);
        let ws = winsize(cols, rows);
        // SAFETY: valid out-pointers; name/termios are optional and passed as null.
        let rc = unsafe { libc::openpty(&mut master, &mut slave, std::ptr::null_mut(), std::ptr::null(), &ws) };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: openpty succeeded, so both fds are open and owned by us.
        let fds = unsafe { (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave)) };
        set_cloexec(fds.0.as_raw_fd())?;
        set_cloexec(fds.1.as_raw_fd())?;
        Ok(fds)
    }

    fn set_cloexec(fd: RawFd) -> io::Result<()> {
        // SAFETY: fcntl on an fd we own.
        if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    fn set_size(fd: RawFd, cols: u16, rows: u16) -> io::Result<()> {
        let ws = winsize(cols, rows);
        // SAFETY: TIOCSWINSZ reads a winsize struct.
        if unsafe { libc::ioctl(fd, libc::TIOCSWINSZ as _, &ws) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    fn poll_readable(fd: RawFd, timeout_ms: i32) -> io::Result<bool> {
        let mut pfd = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
        // SAFETY: one valid pollfd.
        let rc = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
        if rc < 0 {
            let e = io::Error::last_os_error();
            return if e.kind() == io::ErrorKind::Interrupted { Ok(false) } else { Err(e) };
        }
        Ok(rc > 0)
    }
}
