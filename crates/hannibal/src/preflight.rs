//! Host readiness checks ("doctor").

use crate::paths::exe_dir;
use crate::shim::PtyShim;
use crate::Sandbox;
use std::fmt;

/// Runtime files that must sit next to the executable (copied there by `mxc-sdk`'s build).
pub const WSLC_SDK_DLL: &str = "wslcsdk.dll";
pub const GATEWAY_TAR: &str = "mxc-wslc-gateway.tar";

/// One readiness check.
#[derive(Debug, Clone)]
pub struct Check {
    pub name: &'static str,
    pub ok: bool,
    pub detail: String,
    /// How to fix a failed check.
    pub fix: Option<String>,
}

/// Results of [`Sandbox::preflight`].
#[derive(Debug, Clone, Default)]
pub struct Report {
    pub checks: Vec<Check>,
}

impl Report {
    pub fn is_ok(&self) -> bool {
        self.checks.iter().all(|c| c.ok)
    }

    pub fn push(&mut self, name: &'static str, ok: bool, detail: impl Into<String>, fix: Option<String>) {
        self.checks.push(Check { name, ok, detail: detail.into(), fix: if ok { None } else { fix } });
    }

    /// The failed checks.
    pub fn failures(&self) -> impl Iterator<Item = &Check> {
        self.checks.iter().filter(|c| !c.ok)
    }
}

impl fmt::Display for Report {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for c in &self.checks {
            writeln!(f, "[{}] {}: {}", if c.ok { " ok " } else { "FAIL" }, c.name, c.detail)?;
            if let Some(fix) = &c.fix {
                writeln!(f, "       fix: {fix}")?;
            }
        }
        Ok(())
    }
}

impl Sandbox {
    /// Checks that this host can run the sandbox: the WSLC backend is available, MXC's
    /// runtime files are beside the executable, the image tar exists, and (when
    /// `interactive`) the PTY shim can be found. Does not start a container.
    pub fn preflight(&self, interactive: bool) -> Report {
        let mut report = Report::default();
        let dir = exe_dir().unwrap_or_default();

        let dll = dir.join(WSLC_SDK_DLL);
        report.push(
            "WSLC SDK",
            dll.is_file(),
            dll.display().to_string(),
            Some(format!("copy {WSLC_SDK_DLL} (from the mxc-sdk build output) next to the executable")),
        );

        let support = mxc_sdk::v1::platform_support();
        let wslc = support.available_methods.iter().any(|m| m == "wslc");
        report.push(
            "WSL containers",
            wslc,
            if wslc {
                "MXC reports the wslc backend as available".to_string()
            } else {
                format!(
                    "wslc backend unavailable (available: {:?}{})",
                    support.available_methods,
                    support.reason.map(|r| format!("; {r}")).unwrap_or_default()
                )
            },
            Some("install or update WSL to 3.0.5 or later: `wsl --update`".into()),
        );

        if self.network_preset().needs_gateway() {
            let gateway = dir.join(GATEWAY_TAR);
            report.push(
                "Network filter",
                gateway.is_file(),
                gateway.display().to_string(),
                Some(format!("copy {GATEWAY_TAR} (from the mxc-sdk build output) next to the executable")),
            );
        }

        if let Some(tar) = self.image_tar_path() {
            report.push(
                "Image",
                tar.is_file(),
                format!("{} ({})", self.image(), tar.display()),
                Some("build the image tar (see the project's build script)".into()),
            );
        }

        if interactive {
            match PtyShim::locate() {
                Ok(shim) => report.push("PTY shim", true, shim.path().display().to_string(), None),
                Err(e) => report.push(
                    "PTY shim",
                    false,
                    e.to_string(),
                    Some("build it with `cargo build -p hannibal-pty-shim --release --target x86_64-unknown-linux-musl` and place it in <exe dir>\\linux\\".into()),
                ),
            }
        }
        report
    }
}
