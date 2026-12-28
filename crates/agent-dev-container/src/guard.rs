//! Keeps a container from planting code that Windows would run: in git repositories, and in
//! the agent's shared config ([Check]).
//!
//! Git runs programs named in a repository's hooks and config (`core.fsmonitor` runs on
//! every `git status`, including VS Code's background refresh). So every `.git` and bare
//! repository in the read-write shares is mounted read-only (unless its path is too long, which
//! the user is warned about), and what the container can still do is reported when the run
//! ends:
//!
//! * a new repository (`git init`, `git clone`, a planted `.git` or bare repository), whose
//!   hooks and config git on Windows would trust, since its files belong to the user;
//! * changes to the hooks and config of a bare repository that has to stay writable
//!   ([`must_stay_writable`]);
//! * changes to a `core.hooksPath` folder in the work tree (e.g. `.husky`), whose hooks run
//!   on the next commit on Windows. For Husky 9's `.husky/_`, that includes `.husky`.
//!
//! Config checks report changes to shared config files that the agent on Windows would run,
//! such as its MCP servers. Nothing is undone: the user is warned and decides.
//!
//! The checks are kept on disk while the run lasts ([`Pending`]), so a run that doesn't end
//! cleanly (it crashed, was killed, or its console was closed) is checked when the next run
//! starts.

use crate::devcontainer::{data_dir, Messages};
use crate::paths::wsl_path;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs::{self, File, OpenOptions};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::SystemTime;

/// Folders not searched for repositories: dependencies and build output.
const SKIPPED: &[&str] = &["node_modules", "target", ".venv", "venv", "__pycache__"];
/// How many folders of each share, or hooks folder, are searched. The user is warned about a
/// share with more.
const MAX_FOLDERS: usize = 100_000;
/// WSLC can't create a container with a mount whose Windows path is longer (`MAX_PATH`, less
/// the terminator). The user is warned about a repository with a longer one, which stays
/// writable.
const MAX_MOUNT_PATH: usize = 259;
/// How many `git` processes run at once.
const MAX_GIT: usize = 8;
/// Larger files are compared by size and time, so they can't hold up the end of a run.
const MAX_HASHED: u64 = 64 << 20;

pub(crate) struct Guard {
    roots: Vec<PathBuf>,
    /// Each `.git` (folder or gitfile) and bare repository found before the run.
    repos: Vec<PathBuf>,
    /// The roots that weren't searched completely before the run.
    cut_short: Vec<PathBuf>,
    /// The `repos` that [`must_stay_writable`], with their [`settings`] before the run.
    writable: Vec<(PathBuf, Snapshot)>,
    /// Each folder in a share that `core.hooksPath` runs hooks from, as it was before the run.
    hooks: Vec<(PathBuf, Snapshot)>,
    checks: Vec<Check>,
    messages: Option<Messages>,
    reported: bool,
    /// What the run is checked against, on disk until it's reported.
    pending: Option<Pending>,
}

/// Finds the repositories in the `readwrite` shares, before the run. First reports what
/// earlier runs that didn't end cleanly left.
pub(crate) fn scan(readwrite: &[String], checks: Vec<Check>, messages: Option<Messages>) -> Guard {
    let roots: Vec<PathBuf> = readwrite.iter().map(PathBuf::from).collect();
    let (repos, cut_short) = find(&roots);
    let writable: Vec<_> = repos
        .iter()
        .filter(|repo| must_stay_writable(repo, &roots, &repos))
        .map(|repo| (repo.clone(), settings(repo)))
        .collect();
    let hooks = hooks_paths(&repos)
        .into_iter()
        .flatten()
        .flat_map(with_husky)
        .filter(|folder| roots.iter().any(|r| folder.starts_with(r)))
        // Work trees of one repository can share a folder.
        .collect::<BTreeSet<_>>()
        .into_iter()
        .map(|folder| {
            let listing = listing(&folder);
            (folder, listing)
        })
        .collect();
    let mut guard =
        Guard { roots, repos, cut_short, writable, hooks, checks, messages, reported: false, pending: None };
    guard.warn(guard.cut_short.iter().map(|root| {
        format!(
            "{} has more than {MAX_FOLDERS} folders, so not all of it was searched for git repositories. The \
             container can change any that weren't found, and git on Windows (including VS Code) runs their hooks \
             and settings. Share a smaller folder to protect them.",
            root.display()
        )
    }));
    guard.warn(guard.repos.iter().filter(|r| exposed(r, &guard.repos, &guard.writable)).map(|repo| {
        format!(
            "The path of {} is too long to mount it read-only (more than {MAX_MOUNT_PATH} characters), so the \
             container can change it, and git on Windows (including VS Code) runs the hooks and settings in it. \
             Move the repository to a shorter path to protect it.",
            repo.display()
        )
    }));
    let dir = data_dir().join("pending");
    for state in unfinished(&dir) {
        // A config check is compared with this run's, taken just now.
        let checks = state.checks.iter().map(|(path, advice, before)| {
            let changed =
                guard.checks.iter().find(|c| c.path == *path).map_or_else(Vec::new, |c| diff(before, &c.before));
            (path.clone(), advice.clone(), changed)
        });
        let warnings = warnings(&state.roots, &state.repos, &state.cut_short, &state.writable, &state.hooks, checks);
        guard
            .warn(warnings.into_iter().map(|w| format!("An earlier run didn't end cleanly, so it's checked now: {w}")));
    }
    let state = State {
        roots: guard.roots.clone(),
        repos: guard.repos.clone(),
        cut_short: guard.cut_short.clone(),
        writable: guard.writable.clone(),
        hooks: guard.hooks.clone(),
        checks: guard.checks.iter().map(|c| (c.path.clone(), c.advice.clone(), c.before.clone())).collect(),
    };
    guard.pending = Pending::create(&dir, &state).ok();
    guard
}

impl Guard {
    /// The `.git` folders, gitfiles and bare repositories to mount read-only.
    pub(crate) fn readonly_paths(&self) -> Vec<String> {
        self.repos.iter().filter(|r| is_mounted(r, &self.writable)).map(|p| p.to_string_lossy().into_owned()).collect()
    }

    /// Warns about what the container left that git on Windows would run. Runs once, when
    /// the run ends (or the guard is dropped).
    pub(crate) fn report(&mut self) {
        if std::mem::replace(&mut self.reported, true) {
            return;
        }
        let checks = self.checks.iter().map(|c| (c.path.clone(), c.advice.clone(), c.changed()));
        let warnings = warnings(&self.roots, &self.repos, &self.cut_short, &self.writable, &self.hooks, checks);
        self.warn(warnings);
        self.pending = None;
    }

    fn warn(&self, warnings: impl IntoIterator<Item = String>) {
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

/// What changed since `repos`, `writable` and `hooks` were found in `roots` (of which
/// `cut_short` weren't searched completely), and config checks' `(path, advice, changed
/// parts)`.
fn warnings(
    roots: &[PathBuf],
    repos: &[PathBuf],
    cut_short: &[PathBuf],
    writable: &[(PathBuf, Snapshot)],
    hooks: &[(PathBuf, Snapshot)],
    checks: impl Iterator<Item = (String, String, Vec<String>)>,
) -> Vec<String> {
    let mut warnings = Vec::new();
    let (found, still_cut_short) = find(roots);
    for repo in found.into_iter().filter(|r| !repos.contains(r) || exposed(r, repos, writable)) {
        let what = if repos.contains(&repo) {
            "A git repository whose path is too long to mount it read-only, so the container could change it, is"
        } else if cut_short.iter().any(|root| repo.starts_with(root)) {
            // It may have been there all along.
            "A git repository that wasn't found before the run, so the container could change it, is"
        } else {
            "A git repository was created in the container"
        };
        warnings.push(format!(
            "{what} at {}. Git on Windows (including VS Code) runs its hooks and settings such as core.fsmonitor, \
             so check its config and hooks (and those of the folder it points to, if it's a .git file or has a \
             commondir file) before using it there, or delete it.",
            repo.display()
        ));
    }
    for root in still_cut_short {
        warnings.push(format!(
            "{} has more than {MAX_FOLDERS} folders, so not all of it was searched for git repositories created in \
             the container. Check the config and hooks of any you don't recognize before using git there.",
            root.display()
        ));
    }
    for (repo, before) in writable {
        let changed = diff(before, &settings(repo));
        if !changed.is_empty() {
            warnings.push(format!(
                "The git repository {} changed during the session ({}). Git on Windows (including VS Code) runs its \
                 hooks and settings such as core.fsmonitor, so review them before using it there.",
                repo.display(),
                changed.join(", ")
            ));
        }
    }
    let changed: Vec<&PathBuf> =
        hooks.iter().filter(|(folder, before)| listing(folder) != *before).map(|(folder, _)| folder).collect();
    // A folder inside another one that changed is part of that one's warning.
    for folder in changed.iter().filter(|f| !changed.iter().any(|other| f != &other && f.starts_with(other))) {
        warnings.push(format!(
            "The git hooks in {} changed during the session. Git on Windows runs them, so review them before \
             your next commit.",
            folder.display()
        ));
    }
    for (path, advice, changed) in checks {
        if !changed.is_empty() {
            warnings.push(format!("{path} changed during the session ({}). {advice}", changed.join(", ")));
        }
    }
    warnings
}

/// What a run is checked against when it ends.
#[derive(Serialize, Deserialize)]
struct State {
    roots: Vec<PathBuf>,
    repos: Vec<PathBuf>,
    /// Not in the states of version 1.1.0 and earlier.
    #[serde(default)]
    cut_short: Vec<PathBuf>,
    /// Not in the states of version 1.1.0 and earlier.
    #[serde(default)]
    writable: Vec<(PathBuf, Snapshot)>,
    // Not named `hooks`: versions up to 1.1.0 kept sizes and times there.
    #[serde(default, rename = "hook_files")]
    hooks: Vec<(PathBuf, Snapshot)>,
    /// Each config check's path, advice and snapshot.
    checks: Vec<(String, String, Snapshot)>,
}

/// A run's [`State`] in `<id>.json` while the run lasts, with a lock held on `<id>.lock`, so
/// one whose lock nobody holds is from a run that didn't end cleanly.
struct Pending {
    json: PathBuf,
    lock_path: PathBuf,
    _lock: File,
}

impl Pending {
    fn create(dir: &Path, state: &State) -> std::io::Result<Pending> {
        fs::create_dir_all(dir)?;
        let nanos = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
        let id = format!("{}-{nanos}", std::process::id());
        let lock_path = dir.join(format!("{id}.lock"));
        let lock = OpenOptions::new().create(true).truncate(false).write(true).open(&lock_path)?;
        lock.lock()?;
        let json = dir.join(format!("{id}.json"));
        fs::write(&json, serde_json::to_vec(state)?)?;
        Ok(Pending { json, lock_path, _lock: lock })
    }
}

impl Drop for Pending {
    fn drop(&mut self) {
        // The state first, while the lock is still held.
        let _ = fs::remove_file(&self.json);
        let _ = fs::remove_file(&self.lock_path);
    }
}

/// The states in `dir` of runs that didn't end cleanly, which are removed.
fn unfinished(dir: &Path) -> Vec<State> {
    let Ok(files) = fs::read_dir(dir) else { return Vec::new() };
    let mut states = Vec::new();
    for json in files.flatten().map(|f| f.path()).filter(|p| p.extension().is_some_and(|e| e == "json")) {
        let lock_path = json.with_extension("lock");
        let lock = OpenOptions::new().write(true).open(&lock_path);
        // Held: the run is still going (or another run is reporting it).
        if let Ok(Err(_)) = lock.as_ref().map(File::try_lock) {
            continue;
        }
        states.extend(fs::read(&json).ok().and_then(|bytes| serde_json::from_slice(&bytes).ok()));
        let _ = fs::remove_file(&json);
        drop(lock);
        let _ = fs::remove_file(&lock_path);
    }
    states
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
    pub(crate) fn new(
        path: impl Into<String>,
        advice: impl Into<String>,
        snapshot: impl Fn() -> Snapshot + Send + 'static,
    ) -> Self {
        let before = snapshot();
        Self { path: path.into(), advice: advice.into(), snapshot: Box::new(snapshot), before }
    }

    /// The parts that changed since it was made.
    pub(crate) fn changed(&self) -> Vec<String> {
        diff(&self.before, &(self.snapshot)())
    }
}

/// The parts that differ between `before` and `now`.
fn diff(before: &Snapshot, now: &Snapshot) -> Vec<String> {
    let parts: BTreeSet<&String> = before.keys().chain(now.keys()).collect();
    parts.into_iter().filter(|p| before.get(*p) != now.get(*p)).cloned().collect()
}

/// Every `.git` and bare repository in `roots` (which can be one), breadth-first, skipping
/// [`SKIPPED`] folders, and the roots with more than [`MAX_FOLDERS`] folders, where the search
/// was cut short.
fn find(roots: &[PathBuf]) -> (Vec<PathBuf>, Vec<PathBuf>) {
    let (mut found, mut cut_short) = (Vec::new(), Vec::new());
    for root in roots {
        let mut queue = VecDeque::from([root.clone()]);
        let mut visited = 0;
        while let Some(dir) = queue.pop_front() {
            visited += 1;
            if visited > MAX_FOLDERS {
                cut_short.push(root.clone());
                break;
            }
            let Ok(entries) = fs::read_dir(&dir) else { continue };
            let mut names = BTreeSet::new();
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().to_lowercase();
                if let Ok(kind) = entry.file_type() {
                    if name == ".git" {
                        found.push(entry.path());
                    } else if kind.is_dir() && !SKIPPED.contains(&name.as_str()) {
                        queue.push_back(entry.path());
                    }
                }
                names.insert(name);
            }
            if is_git_dir(&names) {
                found.push(dir);
            }
        }
    }
    (found, cut_short)
}

/// Whether `repo` is mounted read-only: it isn't one of the `writable` ones, and the container
/// can start with its path mounted. Paths in a WSL distro are served over NFS instead, without
/// the limit.
fn is_mounted(repo: &Path, writable: &[(PathBuf, Snapshot)]) -> bool {
    let path = repo.to_string_lossy();
    let fits = wsl_path(&path).is_some() || path.encode_utf16().count() <= MAX_MOUNT_PATH;
    fits && !writable.iter().any(|(w, _)| w == repo)
}

/// Whether the container can change `repo` only because its path is too long: it isn't one of
/// the `writable` ones, and neither it nor a repository it's in is mounted read-only.
fn exposed(repo: &Path, repos: &[PathBuf], writable: &[(PathBuf, Snapshot)]) -> bool {
    !writable.iter().any(|(w, _)| w == repo)
        && !repos.iter().any(|outer| repo.starts_with(outer) && is_mounted(outer, writable))
}

/// Whether git may use a folder with entries `names` (in lower case) as a repository, whatever
/// the folder is called. A `commondir` file names the folder that has the rest. Git also
/// checks what's in `HEAD`, which the container could fix up later.
fn is_git_dir(names: &BTreeSet<String>) -> bool {
    let has = |name: &str| names.contains(name);
    has("head") && (has("commondir") || (has("objects") && has("refs")))
}

fn is_dot_git(path: &Path) -> bool {
    path.file_name().is_some_and(|name| name.eq_ignore_ascii_case(".git"))
}

/// Whether making `repo` read-only would keep the container from its work: it's a share
/// itself, or a bare repository with work trees in it. Only a `.git` tells of a work tree:
/// git's own `worktrees/<name>` folders look like bare repositories.
fn must_stay_writable(repo: &Path, roots: &[PathBuf], repos: &[PathBuf]) -> bool {
    roots.iter().any(|root| root == repo)
        || repos.iter().any(|other| other != repo && is_dot_git(other) && other.starts_with(repo))
}

/// A fingerprint of each file in git directory `repo` that can make git run a program. It's
/// of the contents, since the container can set a file's modified time.
fn settings(repo: &Path) -> Snapshot {
    let hooks = fs::read_dir(repo.join("hooks")).into_iter().flatten().flatten();
    let hooks = hooks.map(|hook| format!("hooks\\{}", hook.file_name().to_string_lossy()));
    ["config", "config.worktree", "commondir"]
        .map(String::from)
        .into_iter()
        .chain(hooks)
        .filter_map(|file| {
            let contents = fs::read(repo.join(&file)).ok()?;
            let hash = Sha256::digest(contents).iter().map(|b| format!("{b:02x}")).collect();
            Some((file, hash))
        })
        .collect()
}

/// Each repository's [`hooks_path`], in the order of `repos`. Looked up in parallel, up to
/// [`MAX_GIT`] at once, since each launches `git`.
fn hooks_paths(repos: &[PathBuf]) -> Vec<Option<PathBuf>> {
    let next = AtomicUsize::new(0);
    let worker = || {
        let mut found = Vec::new();
        while let Some((i, repo)) = repos.iter().enumerate().nth(next.fetch_add(1, Ordering::Relaxed)) {
            found.push((i, hooks_path(repo)));
        }
        found
    };
    let mut found: Vec<(usize, Option<PathBuf>)> = std::thread::scope(|scope| {
        let workers: Vec<_> = (0..MAX_GIT.min(repos.len())).map(|_| scope.spawn(worker)).collect();
        // A panic is passed on, so no hooks folder is silently left unchecked.
        workers.into_iter().flat_map(|w| w.join().unwrap_or_else(|e| std::panic::resume_unwind(e))).collect()
    });
    found.sort_unstable_by_key(|(i, _)| *i);
    found.into_iter().map(|(_, folder)| folder).collect()
}

/// The repository's `core.hooksPath` folder, if it sets one. It's relative to the work tree,
/// or to a bare repository itself.
fn hooks_path(repo: &Path) -> Option<PathBuf> {
    let base = if is_dot_git(repo) { repo.parent()? } else { repo };
    let output = Command::new("git")
        .arg("-C")
        .arg(base)
        .args(["config", "--get", "core.hooksPath"])
        .env_remove("GIT_DIR")
        .output()
        .ok()?;
    let value = String::from_utf8_lossy(&output.stdout).trim().to_string();
    (output.status.success() && !value.is_empty()).then(|| base.join(value))
}

/// The hooks folder, and the one above it when it's Husky 9's `_`, whose scripts run the
/// hook of the same name there.
fn with_husky(hooks: PathBuf) -> Vec<PathBuf> {
    let above = hooks.parent().filter(|_| hooks.ends_with("_")).map(Path::to_path_buf);
    std::iter::once(hooks).chain(above).collect()
}

/// What's in `folder` and its subfolders, except [`SKIPPED`] ones. Links aren't followed: the
/// container could point one at a network path, which Windows would then open.
fn listing(folder: &Path) -> Snapshot {
    let mut found = Snapshot::new();
    let mut queue = VecDeque::from([folder.to_path_buf()]);
    let mut visited = 0;
    while let Some(dir) = queue.pop_front() {
        visited += 1;
        if visited > MAX_FOLDERS {
            break;
        }
        let Ok(entries) = fs::read_dir(&dir) else { continue };
        for entry in entries.flatten() {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().to_lowercase();
            let Ok(kind) = entry.file_type() else { continue };
            let print = if kind.is_symlink() { stamp(&path) } else { fingerprint(&path) };
            found.insert(path.strip_prefix(folder).unwrap_or(&path).to_string_lossy().into_owned(), print);
            if kind.is_dir() && name != ".git" && !SKIPPED.contains(&name.as_str()) {
                queue.push_back(path);
            }
        }
    }
    found
}

/// A hash of the file's contents, since the container can fake its size and time. Those are
/// used only if it can't be read or is over [`MAX_HASHED`].
pub(crate) fn fingerprint(path: &Path) -> String {
    match fs::metadata(path) {
        Err(_) => "gone".into(),
        Ok(meta) if meta.is_dir() => "folder".into(),
        // Not opened: a pipe in a distro looks like this, and opening one waits forever.
        Ok(meta) if meta.len() == 0 => "empty".into(),
        Ok(meta) if meta.len() > MAX_HASHED => stamp(path),
        Ok(_) => fs::read(path)
            .map_or_else(|_| stamp(path), |bytes| Sha256::digest(&bytes).iter().map(|b| format!("{b:02x}")).collect()),
    }
}

/// The size, time and target of a file or link, without opening it.
fn stamp(path: &Path) -> String {
    let meta = fs::symlink_metadata(path).ok().map(|m| (m.len(), m.modified().ok()));
    format!("{meta:?} {:?}", fs::read_link(path).ok())
}
