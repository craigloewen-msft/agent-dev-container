//! Keeps a container from planting code that Windows would run: in git repositories, and in
//! the agent's shared config ([Check]).
//!
//! Git runs programs named in a repository's hooks and config (`core.fsmonitor` runs on
//! every `git status`, including VS Code's background refresh). So every `.git` in the
//! read-write shares is mounted read-only, and what the container can still do is reported
//! when the run ends:
//!
//! * a new repository (`git init`, `git clone`, a planted `.git`), whose hooks and config
//!   git on Windows would trust, since its files belong to the user;
//! * changes to a `core.hooksPath` folder in the work tree (e.g. `.husky`), whose hooks run
//!   on the next commit on Windows.
//!
//! Config checks report changes to shared config files that the agent on Windows would run,
//! such as its MCP servers. Nothing is undone: the user is warned and decides.

use crate::devcontainer::Messages;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::SystemTime;

/// Folders not searched for repositories: dependencies and build output.
const SKIPPED: &[&str] = &["node_modules", "target", ".venv", "venv", "__pycache__"];
const MAX_DEPTH: usize = 12;
const MAX_FOLDERS: usize = 100_000;

/// A folder's entries: name, size and modified time.
type Listing = BTreeMap<String, (u64, Option<SystemTime>)>;

pub(crate) struct Guard {
    roots: Vec<PathBuf>,
    /// Each `.git` (folder or gitfile) found before the run.
    repos: Vec<PathBuf>,
    /// Each `core.hooksPath` folder in a share, as it was before the run.
    hooks: Vec<(PathBuf, Listing)>,
    checks: Vec<Check>,
    messages: Option<Messages>,
    reported: bool,
}

/// Finds the repositories in the `readwrite` shares, before the run.
pub(crate) fn scan(readwrite: &[String], checks: Vec<Check>, messages: Option<Messages>) -> Guard {
    let roots: Vec<PathBuf> = readwrite.iter().map(PathBuf::from).collect();
    let repos = find(&roots);
    let hooks = repos
        .iter()
        .filter_map(|dot_git| hooks_path(dot_git))
        .filter(|folder| roots.iter().any(|r| folder.starts_with(r)))
        .map(|folder| {
            let listing = listing(&folder);
            (folder, listing)
        })
        .collect();
    Guard { roots, repos, hooks, checks, messages, reported: false }
}

impl Guard {
    /// The `.git` folders and gitfiles to mount read-only.
    pub(crate) fn readonly_paths(&self) -> Vec<String> {
        self.repos.iter().map(|p| p.to_string_lossy().into_owned()).collect()
    }

    /// Warns about what the container left that git on Windows would run. Runs once, when
    /// the run ends (or the guard is dropped).
    pub(crate) fn report(&mut self) {
        if std::mem::replace(&mut self.reported, true) {
            return;
        }
        let mut warnings = Vec::new();
        for dot_git in find(&self.roots).into_iter().filter(|p| !self.repos.contains(p)) {
            warnings.push(format!(
                "A git repository was created in the container at {}. Git on Windows (including VS Code) runs its \
                 hooks and settings such as core.fsmonitor, so check its .git\\config and .git\\hooks before using it \
                 there, or delete it.",
                dot_git.display()
            ));
        }
        for (folder, before) in &self.hooks {
            if listing(folder) != *before {
                warnings.push(format!(
                    "The git hooks in {} changed during the session. Git on Windows runs them, so review them before \
                     your next commit.",
                    folder.display()
                ));
            }
        }
        for check in &self.checks {
            let changed = check.changed();
            if !changed.is_empty() {
                warnings.push(format!("{} changed during the session ({}). {}", check.path, changed.join(", "), check.advice));
            }
        }
        for warning in warnings {
            match &self.messages {
                Some(messages) => messages.warn(&warning),
                None => anstream::eprintln!("warning: {warning}"),
            }
        }
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        self.report();
    }
}

/// A fingerprint per part of a config (a file, a setting), to tell what changed.
pub(crate) type Snapshot = BTreeMap<String, String>;

/// A shared config file or folder whose changes are reported when the run ends.
pub(crate) struct Check {
    path: String,
    advice: String,
    snapshot: Box<dyn Fn() -> Snapshot + Send>,
    before: Snapshot,
}

impl Check {
    /// Takes `snapshot` of `path` now, to compare when the run ends. `advice` tells the user
    /// what to do about a change.
    pub(crate) fn new(path: impl Into<String>, advice: impl Into<String>, snapshot: impl Fn() -> Snapshot + Send + 'static) -> Self {
        let before = snapshot();
        Self { path: path.into(), advice: advice.into(), snapshot: Box::new(snapshot), before }
    }

    /// The parts that changed since it was made.
    pub(crate) fn changed(&self) -> Vec<String> {
        let now = (self.snapshot)();
        let parts: BTreeSet<&String> = self.before.keys().chain(now.keys()).collect();
        parts.into_iter().filter(|p| self.before.get(*p) != now.get(*p)).cloned().collect()
    }
}

/// Every `.git` in `roots`, breadth-first, skipping [`SKIPPED`] folders.
fn find(roots: &[PathBuf]) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut queue: VecDeque<(PathBuf, usize)> = roots.iter().map(|r| (r.clone(), 0)).collect();
    let mut visited = 0;
    while let Some((dir, depth)) = queue.pop_front() {
        visited += 1;
        if visited > MAX_FOLDERS {
            break;
        }
        let Ok(entries) = fs::read_dir(&dir) else { continue };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_lowercase();
            let Ok(kind) = entry.file_type() else { continue };
            if name == ".git" {
                found.push(entry.path());
            } else if kind.is_dir() && depth < MAX_DEPTH && !SKIPPED.contains(&name.as_str()) {
                queue.push_back((entry.path(), depth + 1));
            }
        }
    }
    found
}

/// The repository's `core.hooksPath` folder, if it sets one.
fn hooks_path(dot_git: &Path) -> Option<PathBuf> {
    let work_tree = dot_git.parent()?;
    let output = Command::new("git")
        .arg("-C")
        .arg(work_tree)
        .args(["config", "--get", "core.hooksPath"])
        .env_remove("GIT_DIR")
        .output()
        .ok()?;
    let value = String::from_utf8_lossy(&output.stdout).trim().to_string();
    (output.status.success() && !value.is_empty()).then(|| work_tree.join(value))
}

fn listing(folder: &Path) -> Listing {
    let Ok(entries) = fs::read_dir(folder) else { return Listing::new() };
    entries
        .flatten()
        .filter_map(|e| {
            let meta = e.metadata().ok()?;
            Some((e.file_name().to_string_lossy().into_owned(), (meta.len(), meta.modified().ok())))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn git(dir: &Path, args: &[&str]) {
        assert!(Command::new("git").arg("-C").arg(dir).args(args).status().unwrap().success());
    }

    #[test]
    fn finds_repositories_and_what_changed_in_them() {
        let root = std::env::temp_dir().join(format!("adc-guard-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("node_modules/dep")).unwrap();
        git(&root, &["init", "-q"]);
        git(&root, &["config", "core.hooksPath", ".husky"]);
        fs::create_dir(root.join(".husky")).unwrap();
        git(&root.join("node_modules/dep"), &["init", "-q"]);

        let mut guard = scan(&[root.to_string_lossy().into_owned()], Vec::new(), None);
        assert_eq!(guard.readonly_paths(), vec![root.join(".git").to_string_lossy().into_owned()]);
        assert_eq!(guard.hooks.len(), 1);

        fs::create_dir(root.join("sub")).unwrap();
        git(&root.join("sub"), &["init", "-q"]);
        fs::write(root.join(".husky").join("pre-commit"), "evil").unwrap();
        assert_eq!(find(&guard.roots).len(), 2);
        assert_ne!(listing(&root.join(".husky")), guard.hooks[0].1);
        guard.report();
        let _ = fs::remove_dir_all(&root);
    }
}
