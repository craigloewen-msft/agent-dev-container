//! # hannibal
//!
//! Run AI agents inside **WSL containers** with **MXC** containment policies, with a
//! real interactive terminal.
//!
//! hannibal sits on top of [`mxc_sdk`] (WSLC backend): it turns a small builder
//! ([`Sandbox`]) into an MXC request with filesystem mounts, a network posture
//! ([`NetworkPreset`]) and resource limits, and adds what WSLC lacks today, a TTY. An
//! in-container helper, `hannibal-pty-shim`, allocates a pseudo-terminal and talks to
//! the host over MXC's stdio pipes ([`hannibal_protocol`]), while the host console is
//! switched to raw VT mode.
//!
//! [`Agent`] packages the common "agent in a workspace" shape: workspace mount,
//! persistent home, environment allowlist and an entry command.
//!
//! Runtime files that must ship next to the executable: `wslcsdk.dll` and
//! `mxc-wslc-gateway.tar` (both produced by the `mxc-sdk` build), plus
//! `linux\hannibal-pty-shim` for interactive sessions.

mod agent;
mod console;
mod error;
mod interactive;
pub mod network;
pub mod paths;
pub mod preflight;
mod sandbox;
pub mod shim;

pub use agent::Agent;
pub use error::{Error, Result};
pub use interactive::InteractiveOptions;
pub use network::{EgressRules, NetworkPreset};
pub use paths::{container_path, shell_join, shell_quote};
pub use preflight::{Check, Report};
pub use sandbox::{Mount, RunOutput, Sandbox};
pub use shim::PtyShim;

pub use hannibal_protocol as protocol;
pub use mxc_sdk;
