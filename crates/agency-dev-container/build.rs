//! Builds `agency-dev-container-pty-shim` as a static Linux binary and embeds it in the executable,
//! so agency-dev-container can inject it into any container image at run time.

use std::env;
use std::path::PathBuf;
use std::process::Command;

fn main() {
    let manifest_dir = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").unwrap());
    let crates = manifest_dir.parent().unwrap();
    let out_dir = PathBuf::from(env::var_os("OUT_DIR").unwrap());

    let arch = env::var("CARGO_CFG_TARGET_ARCH").unwrap();
    let target = format!("{arch}-unknown-linux-musl");
    let target_dir = out_dir.join("pty-shim");

    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed={}", crates.join("agency-dev-container-pty-shim").display());
    println!("cargo:rerun-if-changed={}", crates.join("agency-dev-container-protocol").display());

    let cargo = env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let status = Command::new(cargo)
        .args(["build", "--release", "--target", &target, "--manifest-path"])
        .arg(crates.join("agency-dev-container-pty-shim").join("Cargo.toml"))
        .arg("--target-dir")
        .arg(&target_dir)
        // rust-lld links static musl binaries without a Linux toolchain.
        .args(["--config", &format!("target.{target}.linker=\"rust-lld\"")])
        // Don't let the outer build's flags and wrappers (e.g. clippy) leak into this one.
        .env_remove("CARGO_ENCODED_RUSTFLAGS")
        .env_remove("RUSTC_WORKSPACE_WRAPPER")
        .env_remove("CARGO_BUILD_TARGET")
        .env_remove("CARGO_TARGET_DIR")
        .status()
        .expect("failed to run cargo to build agency-dev-container-pty-shim");
    if !status.success() {
        panic!("building agency-dev-container-pty-shim failed (is the target installed? `rustup target add {target}`)");
    }

    let shim = target_dir.join(&target).join("release").join("agency-dev-container-pty-shim");
    println!("cargo:rustc-env=AGENCY_DEV_CONTAINER_PTY_SHIM={}", shim.display());
}
