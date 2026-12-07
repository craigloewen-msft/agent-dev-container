//! Git settings that let the container's git work on repositories shared from Windows or a
//! WSL distro.
//!
//! Shared host files appear owned by root, so git refuses them as "dubious ownership",
//! and Git for Windows usually checks files out with CRLF line endings (`core.autocrlf`),
//! which a Linux git without that setting reports as modified. The settings are passed as
//! `GIT_CONFIG_*` environment variables, so the image's git config is left alone. For a
//! workspace in a distro, `core.autocrlf` comes from the distro's git instead.

use std::path::Path;
use std::process::Command;

/// `GIT_CONFIG_*` variables trusting every repository and, when given, setting
/// `core.autocrlf` (the host's, from [`host_autocrlf`], or a WSL distro's).
pub(crate) fn environment(autocrlf: Option<String>) -> Vec<(String, String)> {
    let mut settings = vec![("safe.directory", "*".to_string())];
    if let Some(autocrlf) = autocrlf {
        settings.push(("core.autocrlf", autocrlf));
    }
    let mut env = vec![("GIT_CONFIG_COUNT".to_string(), settings.len().to_string())];
    for (i, (key, value)) in settings.into_iter().enumerate() {
        env.push((format!("GIT_CONFIG_KEY_{i}"), key.to_string()));
        env.push((format!("GIT_CONFIG_VALUE_{i}"), value));
    }
    env
}

/// The host git's `core.autocrlf` (as seen from `cwd`), if it has one.
pub(crate) fn host_autocrlf(cwd: Option<&Path>) -> Option<String> {
    let mut git = Command::new("git");
    git.args(["config", "--get", "core.autocrlf"]);
    if let Some(dir) = cwd {
        git.current_dir(dir);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        git.creation_flags(CREATE_NO_WINDOW);
    }
    let output = git.output().ok().filter(|o| o.status.success())?;
    let value = String::from_utf8_lossy(&output.stdout).trim().to_ascii_lowercase();
    matches!(value.as_str(), "true" | "false" | "input").then_some(value)
}
