//! End-to-end tests against a real WSL container. They need WSL ≥ 3.0.5, network access
//! to pull `alpine:latest`, and the musl shim build:
//!
//! ```text
//! cargo build -p hannibal-pty-shim --release --target x86_64-unknown-linux-musl
//! cargo test -p hannibal --test wslc -- --ignored --test-threads 1
//! ```

use hannibal::protocol::{data_frames, Frame};
use hannibal::{EgressRules, NetworkPreset, PtyShim, Sandbox};
use std::io::{Read, Write};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const IMAGE: &str = "alpine:latest";

fn setup() -> Sandbox {
    setup_with(IMAGE)
}

fn setup_with(image: &str) -> Sandbox {
    // wslcsdk.dll must sit beside the test exe (target\<profile>\deps\).
    let exe = std::env::current_exe().unwrap();
    let deps = exe.parent().unwrap();
    for name in ["wslcsdk.dll", "mxc-wslc-gateway.tar"] {
        let dst = deps.join(name);
        if !dst.is_file() {
            std::fs::copy(deps.parent().unwrap().join(name), dst).unwrap();
        }
    }
    let sandbox = Sandbox::new(image).store(std::env::var_os("HANNIBAL_TEST_STORE").map(Into::into)).network(NetworkPreset::Bridged);
    // Warm the store: filtered/isolated networking refuses registry pulls.
    assert_eq!(sandbox.run("true").unwrap().exit_code, 0);
    sandbox
}

fn stdout_of(sandbox: &Sandbox, cmd: &str) -> (i32, String) {
    let out = sandbox.run(cmd).unwrap();
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    eprintln!("$ {cmd}\n{text}{}", String::from_utf8_lossy(&out.stderr));
    (out.exit_code, text)
}

#[test]
#[ignore = "needs WSL containers"]
fn runs_commands_with_mounts_env_and_workdir() {
    let sandbox = setup();
    let dir = std::env::temp_dir().join(format!("hannibal-it-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("in.txt"), "from host").unwrap();

    let (code, out) = stdout_of(
        &sandbox.clone().mount_rw(&dir).workdir(&dir).env("GREETING", "hi there"),
        "cat in.txt; echo; echo \"$GREETING\"; pwd; echo written > out.txt; exit 3",
    );
    assert_eq!(code, 3);
    assert!(out.contains("from host") && out.contains("hi there"), "{out}");
    assert!(out.contains(&hannibal::container_path(&dir).unwrap()), "{out}");
    assert_eq!(std::fs::read_to_string(dir.join("out.txt")).unwrap().trim(), "written");

    let (code, _) = stdout_of(&sandbox.clone().mount_ro(&dir), &format!("echo x > {}/ro.txt", hannibal::container_path(&dir).unwrap()));
    assert_ne!(code, 0, "read-only mount was writable");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
#[ignore = "needs WSL containers"]
fn pty_shim_gives_a_resizable_terminal() {
    let sandbox = setup();
    let shim = PtyShim::locate().expect("build hannibal-pty-shim for x86_64-unknown-linux-musl first");
    let command = shim.command(&["sh"], 80, 24, "xterm-256color").unwrap();
    let mut process = sandbox.mount_ro(shim.mount_dir()).spawn(command).unwrap();

    let mut stdin = process.take_stdin().unwrap();
    let mut stdout = process.take_stdout().unwrap();
    let output = Arc::new(Mutex::new(Vec::new()));
    let sink = output.clone();
    let reader = std::thread::spawn(move || {
        let mut buf = [0u8; 4096];
        while let Ok(n) = stdout.read(&mut buf) {
            if n == 0 {
                break;
            }
            sink.lock().unwrap().extend_from_slice(&buf[..n]);
        }
    });
    let wait_for = |needle: &str| {
        let deadline = Instant::now() + Duration::from_secs(20);
        while Instant::now() < deadline {
            if String::from_utf8_lossy(&output.lock().unwrap()).contains(needle) {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!("timed out waiting for {needle:?}; got:\n{}", String::from_utf8_lossy(&output.lock().unwrap()));
    };
    let mut send = |f: Frame| {
        f.write_to(&mut stdin).unwrap();
        stdin.flush().unwrap();
    };

    for f in data_frames(b"tty; stty size; echo TERM=$TERM\r") {
        send(f);
    }
    wait_for("TERM=xterm-256color");
    send(Frame::Resize { cols: 132, rows: 43 });
    std::thread::sleep(Duration::from_millis(200));
    for f in data_frames(b"stty size; exit 7\r") {
        send(f);
    }
    reader.join().unwrap();
    let code = process.wait().unwrap();

    let text = String::from_utf8_lossy(&output.lock().unwrap()).into_owned();
    eprintln!("{text}");
    assert!(text.contains("/dev/pts/"), "not a tty:\n{text}");
    assert!(text.contains("24 80"), "initial size missing:\n{text}");
    assert!(text.contains("43 132"), "resize not applied:\n{text}");
    assert_eq!(code, hannibal::mxc_sdk::v1::WaitResult::Exited(7));
}

#[test]
#[ignore = "needs WSL containers"]
fn filtered_network_allows_public_https_only() {
    // Node's fetch honours the HTTPS_PROXY + NODE_USE_ENV_PROXY that MXC injects, which is how
    // Node-based agents (Claude Code) reach the egress gateway. (busybox wget can't CONNECT.)
    let sandbox = setup_with("node:latest").network(NetworkPreset::Filtered(EgressRules::https_public_only()));
    let script = r#"node -e '
        const urls = ["https://www.microsoft.com", "http://example.com", "https://192.168.1.1", "http://10.0.0.1"];
        (async () => { for (const u of urls) {
            try { const r = await fetch(u, { signal: AbortSignal.timeout(10000) });
                  console.log(r.status < 400 ? "OPEN" : "BLOCKED", u, r.status); }
            catch (e) { console.log("BLOCKED", u, e.cause?.code ?? e.name); }
        } })()'"#;
    let (_, out) = stdout_of(&sandbox, script);
    assert!(out.contains("OPEN https://www.microsoft.com"), "{out}");
    assert!(out.contains("BLOCKED http://example.com"), "port 80 should be blocked: {out}");
    assert!(out.contains("BLOCKED https://192.168.1.1"), "LAN should be blocked even on 443: {out}");
    assert!(out.contains("BLOCKED http://10.0.0.1"), "{out}");
}

#[test]
#[ignore = "needs WSL containers"]
fn isolated_network_has_no_egress() {
    let sandbox = setup().network(NetworkPreset::Isolated);
    let (_, out) = stdout_of(&sandbox, "wget -q -T 5 -O /dev/null https://www.microsoft.com && echo OPEN || echo BLOCKED");
    assert!(out.contains("BLOCKED"), "{out}");
}

#[test]
#[ignore = "needs WSL containers"]
fn concurrent_runs_use_separate_stores() {
    // A store serves one live session; the second run must fall back to a sibling store.
    let sandbox = setup().store(Some(hannibal_test_store())).network(NetworkPreset::Bridged);
    let mut first = sandbox.spawn("sleep 30").unwrap();
    let second = sandbox.run("echo second");
    let _ = first.kill();
    let _ = first.wait();
    let second = second.unwrap();
    assert_eq!((second.exit_code, String::from_utf8_lossy(&second.stdout).trim()), (0, "second"));
}

fn hannibal_test_store() -> std::path::PathBuf {
    std::env::temp_dir().join("hannibal-it-store")
}
