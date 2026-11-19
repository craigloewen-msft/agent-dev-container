//! Interactive shell in a WSL container, with the current directory mounted read-write.
//!
//! ```text
//! cargo build -p hannibal-pty-shim --release --target x86_64-unknown-linux-musl
//! cargo run -p hannibal --example shell -- [--net bridged|filtered|isolated] [image] [command...]
//! ```
//!
//! Defaults to `alpine:latest` running `sh` with bridged networking (so the image can be
//! pulled on first use; filtered and isolated networking refuse registry pulls).

use hannibal::{NetworkPreset, PtyShim, Sandbox};
use std::path::Path;

fn main() {
    stage_runtime_files_for_cargo_run();

    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let mut network = NetworkPreset::Bridged;
    if args.first().map(String::as_str) == Some("--net") && args.len() >= 2 {
        network = match args[1].as_str() {
            "bridged" => NetworkPreset::Bridged,
            "filtered" => NetworkPreset::default(),
            "isolated" => NetworkPreset::Isolated,
            other => fail(&format!("unknown network preset {other:?}")),
        };
        args.drain(..2);
    }
    let image = if args.is_empty() { "alpine:latest".to_string() } else { args.remove(0) };
    let command = if args.is_empty() { vec!["sh".to_string()] } else { args };

    let cwd = std::env::current_dir().unwrap_or_else(|e| fail(&e.to_string()));
    let sandbox = Sandbox::new(image).network(network).mount_rw(&cwd).workdir(&cwd);

    let report = sandbox.preflight(true);
    if !report.is_ok() {
        eprint!("{report}");
        std::process::exit(1);
    }
    let shim = PtyShim::locate().unwrap_or_else(|e| fail(&e.to_string()));
    match sandbox.run_interactive(&command, &shim) {
        Ok(code) => std::process::exit(code),
        Err(e) => fail(&e.to_string()),
    }
}

fn fail(msg: &str) -> ! {
    eprintln!("shell: {msg}");
    std::process::exit(1);
}

/// `wslcsdk.dll` must sit beside the running exe. Cargo builds examples into
/// `target\<profile>\examples\` while mxc-sdk stages its files in `target\<profile>\`.
fn stage_runtime_files_for_cargo_run() {
    let Ok(exe) = std::env::current_exe() else { return };
    let Some(dir) = exe.parent() else { return };
    let Some(profile_dir) = dir.parent() else { return };
    for name in ["wslcsdk.dll", "mxc-wslc-gateway.tar"] {
        let (src, dst) = (profile_dir.join(name), dir.join(name));
        if src.is_file() && !Path::new(&dst).is_file() {
            let _ = std::fs::copy(&src, &dst);
        }
    }
}
