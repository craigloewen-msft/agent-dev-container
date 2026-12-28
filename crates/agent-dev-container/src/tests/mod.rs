//! The suites for what agent-dev-container promises (see `AGENTS.md`). They're here instead of
//! in `tests/` because an executable has no public API; what can be checked by running the
//! executable is in `tests/cli.rs`.

mod approval;
mod cleanup;
mod isolation;
mod live;

use std::net::Ipv4Addr;
use std::ops::RangeInclusive;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

/// An empty folder for test `name`. The first call points the user's folders (config, stores,
/// approvals) at scratch ones, so every test that touches files starts with this. They're next
/// to the test executable, and emptied by the next run.
fn scratch(name: &str) -> PathBuf {
    static ROOT: LazyLock<PathBuf> = LazyLock::new(|| {
        let root = std::env::current_exe().unwrap().with_extension("scratch");
        let _ = std::fs::remove_dir_all(&root);
        for (var, folder) in [
            ("USERPROFILE", "profile"),
            ("APPDATA", r"profile\AppData\Roaming"),
            ("LOCALAPPDATA", r"profile\AppData\Local"),
        ] {
            std::fs::create_dir_all(root.join(folder)).unwrap();
            std::env::set_var(var, root.join(folder));
        }
        for var in ["CLAUDE_CONFIG_DIR", "COPILOT_HOME"] {
            std::env::remove_var(var);
        }
        root
    });
    let dir = ROOT.join(name);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Writes `text` to `path`, creating its folder.
fn write(path: impl AsRef<Path>, text: &str) {
    std::fs::create_dir_all(path.as_ref().parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

/// The addresses in IPv4 range `cidr`.
fn addresses(cidr: &str) -> RangeInclusive<u32> {
    let (address, prefix) = cidr.split_once('/').expect(cidr);
    let first = u32::from(address.parse::<Ipv4Addr>().expect(cidr));
    first..=first | u32::MAX.checked_shr(prefix.parse().expect(cidr)).unwrap_or(0)
}
