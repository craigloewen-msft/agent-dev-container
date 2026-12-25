//! `--rebuild` installs the features again, so it updates the agent CLI they install.
//!
//! This runs the real program with the real `wslc`, so it's ignored by default (CI has no
//! WSL containers). It takes a few minutes and downloads a small base image:
//!
//! ```text
//! cargo test -p agent-dev-container --test rebuild -- --ignored
//! ```

use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const BASE_IMAGE: &str = "mcr.microsoft.com/azurelinux/base/core:3.0";
const STARTING: &str = "Starting a temporary container from ";
const BUILDING_BASE: &str = "Building base image ";

/// Held by each test: they share `wslc`'s store, and remove the base image from it.
static WSLC: Mutex<()> = Mutex::new(());

/// A workspace whose one feature records when it was installed, and a data folder and Copilot
/// config of its own. Dropping it removes them and the images it built.
struct Scratch {
    root: PathBuf,
    images: HashSet<String>,
    had_base_image: bool,
    _wslc: MutexGuard<'static, ()>,
}

impl Scratch {
    fn new() -> Self {
        let unique = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let root = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("rebuild-{unique}"));
        let wslc_lock = WSLC.lock().unwrap_or_else(PoisonError::into_inner);
        let had_base_image = wslc(&["image", "inspect", BASE_IMAGE]);
        let scratch = Self { root, images: HashSet::new(), had_base_image, _wslc: wslc_lock };
        for dir in ["bin", "copilot", "workspace/.devcontainer/stamp"] {
            std::fs::create_dir_all(scratch.root.join(dir)).unwrap();
        }
        for dir in ["approved", "images"] {
            std::fs::create_dir_all(scratch.data().join(dir)).unwrap();
        }

        // The program needs these beside it; the `mxc-sdk` build puts them in `build`.
        let exe = Path::new(env!("CARGO_BIN_EXE_agent-dev-container"));
        std::fs::copy(exe, scratch.exe()).unwrap();
        for name in ["wslcsdk.dll", "mxc-wslc-gateway.tar"] {
            let dir = exe.parent().unwrap();
            let file = [dir.join("build").join(name), dir.join(name)].into_iter().find(|f| f.is_file());
            let file = file.unwrap_or_else(|| panic!("no {name} in {}", dir.display()));
            std::fs::copy(file, scratch.root.join("bin").join(name)).unwrap();
        }

        // Each run removes the images its index doesn't list from `wslc`'s store, which is the
        // user's, so start from the user's index. And leave MXC's own store alone.
        let user = PathBuf::from(std::env::var_os("LOCALAPPDATA").unwrap()).join("agent-dev-container");
        let index = user.join("images").join("index.json");
        if index.exists() {
            std::fs::copy(index, scratch.data().join("images").join("index.json")).unwrap();
        }
        std::fs::write(scratch.data().join("old-mxc-store-removed"), "").unwrap();

        let definition = scratch.definition();
        let feature = definition.join("stamp");
        std::fs::write(feature.join("devcontainer-feature.json"), r#"{"id":"stamp","version":"1.0.0","name":"stamp"}"#)
            .unwrap();
        std::fs::write(feature.join("install.sh"), format!("#!/bin/sh\n# {unique}\ndate +%s%N > /etc/stamp\n"))
            .unwrap();
        let text = format!(r#"{{"image":"{BASE_IMAGE}","features":{{"./stamp":{{}}}},"remoteUser":"root"}}"#);
        scratch.define(&text, None);
        scratch
    }

    fn definition(&self) -> PathBuf {
        self.root.join("workspace").join(".devcontainer")
    }

    fn data(&self) -> PathBuf {
        self.root.join("data").join("agent-dev-container")
    }

    fn exe(&self) -> PathBuf {
        self.root.join("bin").join("agent-dev-container.exe")
    }

    /// Writes the definition and its Dockerfile, and saves their approval, which the program only
    /// asks for on a terminal.
    fn define(&self, text: &str, dockerfile: Option<&str>) {
        let config = self.definition().join("devcontainer.json");
        std::fs::write(&config, text).unwrap();
        let dockerfile = dockerfile.map(|text| {
            let path = self.definition().join("Dockerfile");
            std::fs::write(&path, text).unwrap();
            serde_json::json!({ "path": path, "text": text })
        });
        let digest = Sha256::digest(config.to_string_lossy().to_lowercase());
        let key: String = digest.iter().take(8).map(|b| format!("{b:02x}")).collect();
        let approved =
            serde_json::json!({ "config": config, "definition": text, "dockerfile": dockerfile, "approvedAt": 1 });
        std::fs::write(self.data().join("approved").join(format!("{key}.json")), approved.to_string()).unwrap();
    }

    /// Runs the dev container with `options`, and returns when its stamp was installed.
    fn installed_at(&mut self, options: &[&str]) -> String {
        let output = Command::new(self.exe())
            .arg("copilot")
            .args(options)
            .args(["--shell", "--", "-c", "echo stamp=$(cat /etc/stamp)"])
            .current_dir(self.root.join("workspace"))
            .env("LOCALAPPDATA", self.root.join("data"))
            .env("COPILOT_HOME", self.root.join("copilot"))
            .stdin(Stdio::null())
            .output()
            .unwrap();
        let (stdout, stderr) = (String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
        eprintln!("--- copilot {options:?}\n{stderr}{stdout}");
        self.images.extend(stderr.lines().filter_map(|l| l.trim().strip_prefix(STARTING)).map(String::from));
        let bases = stderr.lines().filter_map(|l| l.trim().strip_prefix(BUILDING_BASE)?.split(' ').next());
        self.images.extend(bases.map(String::from));
        assert!(output.status.success(), "the run with {options:?} failed ({})", output.status);
        let stamp = stdout.lines().find_map(|l| l.trim().strip_prefix("stamp=")).unwrap_or_default();
        assert!(!stamp.is_empty(), "the run with {options:?} printed no stamp");
        stamp.to_string()
    }

    /// Removes the image tars, as the program does once no definition uses them.
    fn remove_tars(&self) {
        for entry in std::fs::read_dir(self.data().join("images")).unwrap().flatten() {
            if entry.path().extension().is_some_and(|e| e == "tar") {
                std::fs::remove_file(entry.path()).unwrap();
            }
        }
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        for image in &self.images {
            wslc(&["image", "rm", image]);
        }
        if !self.had_base_image {
            wslc(&["image", "rm", BASE_IMAGE]);
        }
        // The last run's session can hold the image store for a moment.
        for _ in 0..60 {
            if std::fs::remove_dir_all(&self.root).is_ok() {
                return;
            }
            std::thread::sleep(Duration::from_secs(1));
        }
        eprintln!("could not remove {}", self.root.display());
    }
}

/// Runs `wslc` quietly, and says whether it succeeded.
fn wslc(args: &[&str]) -> bool {
    let status = Command::new("wslc").args(args).stdout(Stdio::null()).stderr(Stdio::null()).status();
    status.expect("wslc runs (install WSL 3.0.5 or later)").success()
}

#[test]
#[ignore = "needs wslc, and takes minutes"]
fn rebuild_installs_the_features_again() {
    let mut scratch = Scratch::new();
    let first = scratch.installed_at(&[]);
    // The first image has a tar (there was no image store to build it into).
    let with_tar = scratch.installed_at(&["--rebuild"]);
    // Without a tar, images are built in the image store, which has its own layer cache.
    scratch.remove_tars();
    let in_store = scratch.installed_at(&["--rebuild"]);
    let in_store_again = scratch.installed_at(&["--rebuild"]);
    let ordinary = scratch.installed_at(&[]);

    let installs = [&first, &with_tar, &in_store, &in_store_again];
    assert_eq!(
        installs.iter().collect::<HashSet<_>>().len(),
        installs.len(),
        "--rebuild didn't install the feature again; installed at (first run, then three rebuilds): {installs:?}"
    );
    assert_eq!(ordinary, in_store_again, "a run without --rebuild didn't use the rebuilt image");
}

#[test]
#[ignore = "needs wslc, and takes minutes"]
fn rebuild_builds_the_dockerfile_again() {
    let mut scratch = Scratch::new();
    let unique = scratch.root.file_name().unwrap().to_string_lossy().into_owned();
    let dockerfile = format!("FROM {BASE_IMAGE}\nRUN : {unique} && date +%s%N > /etc/stamp\n");
    scratch.define(r#"{"build":{"dockerfile":"Dockerfile"},"remoteUser":"root"}"#, Some(&dockerfile));
    let first = scratch.installed_at(&[]);
    let rebuilt = scratch.installed_at(&["--rebuild"]);
    let rebuilt_again = scratch.installed_at(&["--rebuild"]);
    let ordinary = scratch.installed_at(&[]);

    let builds = [&first, &rebuilt, &rebuilt_again];
    assert_eq!(
        builds.iter().collect::<HashSet<_>>().len(),
        builds.len(),
        "--rebuild didn't build the Dockerfile again; built at (first run, then two rebuilds): {builds:?}"
    );
    assert_eq!(ordinary, rebuilt_again, "a run without --rebuild didn't use the rebuilt image");
}
