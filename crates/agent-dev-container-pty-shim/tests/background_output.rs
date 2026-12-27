//! Runs the real shim and checks that a run ends when its command does, whatever the command
//! left running in the background.
//!
//! Linux only. To run it from Windows, build for `x86_64-unknown-linux-musl` and run it in WSL.
#![cfg(target_os = "linux")]

use std::io::Read;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::{Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

/// Every command here exits at once, so this is only reached when the run doesn't end.
const TIME_LIMIT: Duration = Duration::from_secs(5);

/// Bash that prints every 10 ms, until its terminal is gone. It waits with `read` on a pipe that
/// stays empty: starting a `sleep` each time can take over 50 ms on a busy machine, and the shim
/// takes a gap that long for the end of the output.
const PRINT_LOOP: &str = "exec 3<> <(:); while echo tick; do read -rt 0.01 -u 3; done";

/// Held during a run, so that a busy test can't slow another one's printing down.
static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

/// The shim cargo built for this test. A Windows build gives a Windows path, which WSL has to
/// translate.
fn shim() -> PathBuf {
    let path = env!("CARGO_BIN_EXE_agent-dev-container-pty-shim");
    if !path.contains('\\') {
        return path.into();
    }
    let output = Command::new("wslpath").args(["-a", path]).output().expect("cannot run wslpath");
    assert!(output.status.success(), "wslpath failed for {path}");
    String::from_utf8(output.stdout).unwrap().trim_end().into()
}

/// Runs `command` and returns its exit code and terminal output, which is only read once
/// `reader_stall` has passed. Panics if the run hasn't ended [`TIME_LIMIT`] after that.
#[track_caller]
fn run(command: &[&str], reader_stall: Duration) -> (i32, String) {
    let _guard = ONE_AT_A_TIME.lock().unwrap_or_else(PoisonError::into_inner);
    // Stdin stays open until the run ends: closing it means a hangup.
    let mut child =
        Command::new(shim()).arg("--").args(command).stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();

    let mut stdout = child.stdout.take().unwrap();
    let output = thread::spawn(move || {
        thread::sleep(reader_stall);
        let mut bytes = Vec::new();
        stdout.read_to_end(&mut bytes).unwrap();
        String::from_utf8_lossy(&bytes).into_owned()
    });

    let started = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if started.elapsed() > reader_stall + TIME_LIMIT {
            child.kill().unwrap();
            child.wait().unwrap();
            let bytes = output.join().unwrap().len();
            panic!("{command:?} still running after {:?}; it printed {bytes} bytes", started.elapsed());
        }
        thread::sleep(Duration::from_millis(20));
    };
    (status.code().unwrap(), output.join().unwrap())
}

#[test]
fn quiet_background_process() {
    let (code, output) = run(&["sh", "-c", "trap '' HUP; sleep 10 & echo done; exit 7"], Duration::ZERO);
    assert_eq!(code, 7, "{output:?}");
    assert_eq!(output, "done\r\n");
}

#[test]
fn background_process_that_keeps_printing() {
    let script = format!("trap '' HUP; ({PRINT_LOOP}) & exit 7");
    let (code, _) = run(&["bash", "-c", &script], Duration::ZERO);
    assert_eq!(code, 7);
}

/// `yes` always has more output waiting, so the terminal is never empty.
#[test]
fn background_process_that_prints_non_stop() {
    let (code, _) = run(&["sh", "-c", "trap '' HUP; yes & exit 7"], Duration::ZERO);
    assert_eq!(code, 7);
}

/// The command's output overfills the pipe to the stalled reader, so its end is still in the
/// terminal long after the command has exited.
#[test]
fn slow_reader_gets_all_of_the_commands_output() {
    let script = format!("trap '' HUP; head -c 70000 /dev/zero | tr '\\0' x; echo END; ({PRINT_LOOP}) & exit 7");
    let (code, output) = run(&["bash", "-c", &script], Duration::from_secs(1));
    assert_eq!(code, 7);
    let end = output.find("END\r\n").expect("the end of the command's output is missing");
    assert_eq!(output[..end].matches('x').count(), 70000);
}
