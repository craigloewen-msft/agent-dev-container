//! # hannibal
//!
//! Run AI agents inside **WSL containers** through **MXC**, with a real interactive
//! terminal.
//!
//! [`Sandbox`] names an image (and optionally a tar to import it from) and runs it
//! through [`mxc_sdk`]'s WSLC backend with full network access. Host folders are shared
//! with [`Sandbox::working_dir`] and [`Sandbox::share`] and appear at their WSL location
//! ([`container_path`]: `C:\src\app` → `/mnt/c/src/app`); nothing is shared by default.
//! Each run gets a fresh container. [`agents`] keeps long-lived ones instead: **agent dev
//! containers**, one per workspace, built from its dev container definition
//! (`devcontainer.json`, read by the [`devcontainer_spec`] crate; image or Dockerfile,
//! features, lifecycle commands, environment, mounts). A missing definition is created
//! from the app's template, and a changed one recreates the container after asking. They
//! come with list/delete and the matching command-line flags ([`agents::AgentArgs`], for
//! `clap`).
//!
//! [`Sandbox::config`] shares the user's config ([`HostConfig`], e.g. `%USERPROFILE%\.my-agent`)
//! live and read-write, linked into the container user's home, so sign-ins and settings
//! are the same in every container and on Windows. [`tools`] keeps an agent's CLI installed
//! and updated on the host and injects it with [`Sandbox::tool`], so images and agents
//! never run a stale version.
//!
//! WSLC has no TTY yet, so
//! [`Sandbox::run_interactive`] starts the agent under `hannibal-pty-shim`, a static
//! Linux binary embedded in this library and mounted read-only into the container
//! automatically (images need nothing special). The shim allocates a pseudo-terminal and
//! talks to the host over MXC's stdio pipes ([`hannibal_protocol`]), while the host
//! console is switched to raw VT mode.
//!
//! Building hannibal needs the `x86_64-unknown-linux-musl` Rust target
//! (`rustup target add x86_64-unknown-linux-musl`).
//!
//! `wslcsdk.dll` (produced by the `mxc-sdk` build) must ship next to the executable.

#[cfg(windows)]
pub mod agents;
mod config;
mod console;
#[cfg(windows)]
mod containers;
#[cfg(windows)]
pub mod devcontainer;
mod error;
mod git;
mod interactive;
mod paths;
mod sandbox;
mod shim;
pub mod tools;

#[cfg(windows)]
pub use agents::{AgentArgs, AgentCommand, AgentInfo, AgentStatus, Agents, Session};
pub use config::HostConfig;
#[cfg(windows)]
pub use devcontainer::{Config as DevContainerConfig, DevContainer};
pub use error::{Error, Result};
pub use paths::{container_path, Access};
pub use sandbox::{RunOutput, Sandbox};

pub use devcontainer_spec;
pub use hannibal_protocol as protocol;
pub use mxc_sdk;
