//! # hannibal
//!
//! Run AI agents inside **WSL containers** through **MXC**, with a real interactive
//! terminal.
//!
//! [`Sandbox`] names an image (and optionally a tar to import it from) and runs it
//! through [`mxc_sdk`]'s WSLC backend with full network access. WSLC has no TTY yet, so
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

mod console;
mod error;
mod interactive;
mod sandbox;
mod shim;

pub use error::{Error, Result};
pub use sandbox::{RunOutput, Sandbox};

pub use hannibal_protocol as protocol;
pub use mxc_sdk;
