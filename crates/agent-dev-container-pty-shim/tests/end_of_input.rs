//! Runs the real shim and checks that commands end when their input does.
//!
//! Linux only. To run it from Windows, build for `x86_64-unknown-linux-musl` and run it in WSL.
#![cfg(target_os = "linux")]

use agent_dev_container_protocol::{data_frames, Frame};
use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

/// Every command here needs at most a few seconds once its input has ended.
const TIME_LIMIT: Duration = Duration::from_secs(15);

const BASH: &[&str] = &["bash", "--norc", "--noprofile"];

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

/// Sends `input` and then the end of input to `command`, and returns its exit code and
/// terminal output. Panics if it is still running after [`TIME_LIMIT`].
#[track_caller]
fn run(input: &str, command: &[&str]) -> (i32, String) {
    let mut child = Command::new(shim())
        .arg("--")
        .args(command)
        // Keep the test's commands out of the user's shell history.
        .env("HISTFILE", "")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();

    let mut stdout = child.stdout.take().unwrap();
    let output = thread::spawn(move || {
        let mut bytes = Vec::new();
        stdout.read_to_end(&mut bytes).unwrap();
        String::from_utf8_lossy(&bytes).into_owned()
    });

    // Kept open until the command ends: closing it without an EOF frame means a hangup.
    let mut stdin = child.stdin.take().unwrap();
    let mut frames = Vec::new();
    data_frames(input.as_bytes()).for_each(|f| f.encode_into(&mut frames));
    Frame::Eof.encode_into(&mut frames);
    stdin.write_all(&frames).unwrap();
    stdin.flush().unwrap();

    let started = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if started.elapsed() > TIME_LIMIT {
            child.kill().unwrap();
            child.wait().unwrap();
            let output = output.join().unwrap();
            panic!("{command:?} still running {TIME_LIMIT:?} after input {input:?} ended; output: {output:?}");
        }
        thread::sleep(Duration::from_millis(20));
    };
    (status.code().unwrap(), output.join().unwrap())
}

#[test]
fn complete_line() {
    let (code, output) = run("abc\n", &["sh", "-c", "cat; echo done"]);
    assert_eq!(code, 0, "{output:?}");
    assert!(output.ends_with("done\r\n"), "{output:?}");
}

#[test]
fn empty_input() {
    let (code, output) = run("", &["sh", "-c", "cat; echo done"]);
    assert_eq!(code, 0, "{output:?}");
    assert!(output.ends_with("done\r\n"), "{output:?}");
}

#[test]
fn partial_line() {
    let (code, output) = run("abc", &["sh", "-c", "cat; echo done"]);
    assert_eq!(code, 0, "{output:?}");
    assert!(output.ends_with("abcdone\r\n"), "{output:?}");
}

#[test]
fn two_readers() {
    let (code, output) = run("abc\n", &["sh", "-c", "cat; cat; echo done"]);
    assert_eq!(code, 0, "{output:?}");
    assert!(output.ends_with("done\r\n"), "{output:?}");
}

#[test]
fn bash_input_sent_at_once() {
    let (code, output) = run("echo $((6*7))\n", BASH);
    assert_eq!(code, 0, "{output:?}");
    assert!(output.contains("42\r\n"), "{output:?}");
}

#[test]
fn bash_runs_a_slow_command() {
    let (code, output) = run("sleep 2; echo $((6*7))\n", BASH);
    assert_eq!(code, 0, "{output:?}");
    assert!(output.contains("42\r\n"), "{output:?}");
}

#[test]
fn nested_bash() {
    let (code, output) = run("bash --norc --noprofile\n", BASH);
    assert_eq!(code, 0, "{output:?}");
}

#[test]
fn exit_code_is_kept() {
    let (code, output) = run("exit 3\n", BASH);
    assert_eq!(code, 3, "{output:?}");
}

/// The end of input must not pile up in the terminal while a program isn't reading.
#[test]
fn program_that_does_not_read_gets_one_eof() {
    let (code, output) = run("", &["sh", "-c", "stty raw -echo; sleep 3; dd bs=100 count=1 2>/dev/null | wc -c"]);
    assert_eq!(code, 0, "{output:?}");
    assert_eq!(output.trim(), "1", "{output:?}");
}
