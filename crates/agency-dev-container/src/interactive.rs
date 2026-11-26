//! Running commands in a container: interactive sessions (a real terminal inside a WSL
//! container, bridged over MXC pipes), and commands without a terminal.

use crate::console::Terminal;
use crate::paths;
use crate::shim;
use crate::{Error, Result, Sandbox};
use agency_dev_container_protocol::{data_frames, Frame};
use mxc_sdk::v1::WaitResult;
use std::io::{self, IsTerminal, Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

const TERM: &str = "xterm-256color";
/// Size used when the host has no console window (e.g. output is redirected).
const DEFAULT_SIZE: (u16, u16) = (80, 24);
const RESIZE_POLL: Duration = Duration::from_millis(200);
const INPUT_POLL_MS: u32 = 100;

type SharedStdin = Arc<Mutex<Box<dyn Write + Send>>>;

impl Sandbox {
    /// Runs `argv` on a pseudo-terminal inside the container, wired to the host console:
    /// keystrokes (including Ctrl+C) go to the container, its output is rendered here,
    /// and window resizes are forwarded. The console mode is restored afterwards.
    /// Returns the exit code.
    ///
    /// agency-dev-container mounts its embedded `agency-dev-container-pty-shim` read-only into the container to
    /// provide the terminal, so the image needs nothing extra beyond `/bin/sh`.
    /// Windows paths in `argv` are rewritten to container paths and shared.
    /// If stdin is not a console, its bytes are forwarded as-is and its end is
    /// delivered as the terminal's EOF character (like typing `^D`).
    pub fn run_interactive<S: AsRef<str>>(&self, argv: &[S]) -> Result<i32> {
        let terminal = Terminal::detect();
        let (cols, rows) = terminal.size().unwrap_or(DEFAULT_SIZE);
        let (argv, arg_mounts) = paths::translate_args(argv)?;
        let shim = shim::install()?;
        let command = shim::command(&shim, &argv, cols, rows, TERM)?;
        let (request, mut run) = self.build_request(command, &arg_mounts)?;
        let starting = self.announce(&request, &run);
        let mut process = mxc_sdk::v1::spawn(request, Default::default())?;
        // The command waits for these.
        if let Err(e) = run.mount() {
            let _ = process.kill();
            let _ = process.wait();
            return Err(e);
        }
        if let Some(starting) = starting {
            starting.started();
        }
        run.prune_images();

        let missing =
            |what| Error::io("starting the container", io::Error::other(format!("MXC did not provide {what}")));
        let stdin: SharedStdin = Arc::new(Mutex::new(process.take_stdin().ok_or_else(|| missing("stdin"))?));
        let stdout = process.take_stdout().ok_or_else(|| missing("stdout"))?;
        let stderr = process.take_stderr().ok_or_else(|| missing("stderr"))?;

        let raw_mode = terminal.enter_raw();
        let stop = Arc::new(AtomicBool::new(false));
        let console_out = terminal.output_is_console();

        let out_pump = thread::spawn(move || pump(stdout, io::stdout(), console_out, false));
        // Stderr isn't the shim's terminal (it carries the lifecycle commands' output, which
        // run before the shim), so its bare LFs need a CR in the raw-mode console.
        let err_pump = thread::spawn(move || pump(stderr, io::stderr(), console_out, true));

        let mut workers = Vec::new();
        if let Some(mut reader) = terminal.reader() {
            let (stdin, stop) = (stdin.clone(), stop.clone());
            workers.push(thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    match reader.read(INPUT_POLL_MS) {
                        Ok(Some(bytes)) if !send_data(&stdin, &bytes) => break,
                        Ok(_) => {}
                        Err(_) => break,
                    }
                }
            }));
        } else {
            // Not a console: forward raw bytes. This thread may stay blocked in read()
            // after the session ends, so it is not joined.
            let stdin = stdin.clone();
            thread::spawn(move || {
                let mut buf = [0u8; 8192];
                let mut input = io::stdin();
                loop {
                    match input.read(&mut buf) {
                        Ok(0) | Err(_) => {
                            let _ = send(&stdin, &Frame::Eof);
                            break;
                        }
                        Ok(n) if !send_data(&stdin, &buf[..n]) => break,
                        Ok(_) => {}
                    }
                }
            });
        }
        if terminal.output_is_console() {
            let (stdin, stop) = (stdin.clone(), stop.clone());
            workers.push(thread::spawn(move || {
                let terminal = Terminal::detect();
                let mut last = (cols, rows);
                while !stop.load(Ordering::Relaxed) {
                    thread::sleep(RESIZE_POLL);
                    if let Some(size) = terminal.size().filter(|s| *s != last) {
                        last = size;
                        if !send(&stdin, &Frame::Resize { cols: size.0, rows: size.1 }) {
                            break;
                        }
                    }
                }
            }));
        }

        let _ = out_pump.join();
        let _ = err_pump.join();
        let outcome = process.wait();
        stop.store(true, Ordering::Relaxed);
        for w in workers {
            let _ = w.join();
        }
        drop(raw_mode);
        // Warns about repositories or hooks the container left. On the error paths above,
        // dropping the run does it.
        run.guard.report();

        match outcome.map_err(|e| Error::io("waiting for the container", e))? {
            WaitResult::Exited(code) => Ok(code),
            _ => Err(Error::TimedOut),
        }
    }

    /// Runs POSIX shell command `command` (after the setup, if any) in the container without
    /// a terminal or input; its output goes to stderr. Returns the exit code.
    pub(crate) fn run(&self, command: &str) -> Result<i32> {
        let (request, mut run) = self.build_request(command, &[])?;
        let starting = self.announce(&request, &run);
        let mut process = mxc_sdk::v1::spawn(request, Default::default())?;
        if let Err(e) = run.mount() {
            let _ = process.kill();
            let _ = process.wait();
            return Err(e);
        }
        if let Some(starting) = starting {
            starting.started();
        }
        run.prune_images();
        drop(process.take_stdin());
        let console = io::stderr().is_terminal();
        let pumps: Vec<_> = [process.take_stdout(), process.take_stderr()]
            .into_iter()
            .flatten()
            .map(|from| thread::spawn(move || pump(from, io::stderr(), console, false)))
            .collect();
        for p in pumps {
            let _ = p.join();
        }
        let outcome = process.wait();
        run.guard.report();
        match outcome.map_err(|e| Error::io("waiting for the container", e))? {
            WaitResult::Exited(code) => Ok(code),
            _ => Err(Error::TimedOut),
        }
    }
}

fn send(stdin: &SharedStdin, frame: &Frame) -> bool {
    let mut w = stdin.lock().unwrap_or_else(|e| e.into_inner());
    frame.write_to(&mut *w).and_then(|_| w.flush()).is_ok()
}

fn send_data(stdin: &SharedStdin, bytes: &[u8]) -> bool {
    data_frames(bytes).all(|f| send(stdin, &f))
}

/// Copies container output to a host stream. Consoles only accept valid UTF-8 through
/// Rust's std handles, so console output is sanitized (keeping split code points intact).
/// With `crlf`, a bare LF written to a console becomes CRLF.
fn pump(mut from: Box<dyn Read + Send>, mut to: impl Write, console: bool, crlf: bool) {
    let mut buf = vec![0u8; 32 * 1024];
    let mut utf8 = Utf8Stream::default();
    let mut after_cr = false;
    loop {
        let n = match from.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        };
        let written = if console {
            let mut text = utf8.push(&buf[..n]);
            if crlf {
                text = add_cr(&text, &mut after_cr);
            }
            to.write_all(text.as_bytes())
        } else {
            to.write_all(&buf[..n])
        };
        if written.and_then(|_| to.flush()).is_err() {
            break;
        }
    }
}

/// `text` with a CR before each LF that doesn't follow one; `after_cr` carries whether the
/// previous chunk ended with a CR.
fn add_cr(text: &str, after_cr: &mut bool) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if c == '\n' && !*after_cr {
            out.push('\r');
        }
        out.push(c);
        *after_cr = c == '\r';
    }
    out
}

/// Incremental lossy UTF-8 decoder that carries incomplete trailing sequences over.
#[derive(Default)]
struct Utf8Stream {
    tail: Vec<u8>,
}

impl Utf8Stream {
    fn push(&mut self, bytes: &[u8]) -> String {
        self.tail.extend_from_slice(bytes);
        let mut out = String::with_capacity(self.tail.len());
        let mut rest: &[u8] = &self.tail;
        loop {
            match std::str::from_utf8(rest) {
                Ok(s) => {
                    out.push_str(s);
                    rest = &[];
                    break;
                }
                Err(e) => {
                    let (valid, after) = rest.split_at(e.valid_up_to());
                    // SAFETY: from_utf8 validated this prefix.
                    out.push_str(unsafe { std::str::from_utf8_unchecked(valid) });
                    match e.error_len() {
                        Some(bad) => {
                            out.push(char::REPLACEMENT_CHARACTER);
                            rest = &after[bad..];
                        }
                        None => {
                            rest = after;
                            break;
                        }
                    }
                }
            }
        }
        self.tail = rest.to_vec();
        out
    }
}
