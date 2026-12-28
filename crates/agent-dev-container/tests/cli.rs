//! Runs the real executable with scratch data and temp folders. It can't download features or
//! find `wslc`, so the run fails before it builds or starts anything, but after it leased its
//! image store.

use std::path::Path;
use std::process::{Command, Stdio};

/// `%TEMP%\mxc-wslc-sessions` is where MXC keeps the images of programs that don't give it a
/// `storage_path`, so it isn't agent-dev-container's to delete.
#[test]
fn a_run_keeps_the_default_store_of_other_mxc_programs() {
    let scratch = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("default-store-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&scratch);
    let [local, temp, workspace, path] = ["local", "temp", "workspace", "path"].map(|name| scratch.join(name));
    let default_store = temp.join("mxc-wslc-sessions");
    let definition = workspace.join(".devcontainer");
    for dir in [&local, &default_store, &definition, &path] {
        std::fs::create_dir_all(dir).unwrap();
    }
    let disk = default_store.join("storage.vhdx");
    std::fs::write(&disk, "another program's images").unwrap();
    // Claude's own template, which needs no approval.
    let template = include_str!("../src/supported/claude.devcontainer.json");
    std::fs::write(definition.join("devcontainer.json"), template).unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_agent-dev-container"))
        .arg("claude")
        .current_dir(&workspace)
        .env("LOCALAPPDATA", &local)
        .env("TEMP", &temp)
        .env("TMP", &temp)
        .env("PATH", &path)
        // Nothing listens there, so no features are downloaded.
        .env("HTTPS_PROXY", "http://127.0.0.1:1")
        .env("ALL_PROXY", "http://127.0.0.1:1")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    let leased = local.join("agent-dev-container").join("store").join("slot-0.lock").exists();
    let kept = disk.exists();
    let _ = std::fs::remove_dir_all(&scratch);

    assert!(leased, "the run didn't get as far as leasing an image store:\n{stderr}");
    assert!(kept, "the run deleted {}, which other MXC programs use:\n{stderr}", disk.display());
}
