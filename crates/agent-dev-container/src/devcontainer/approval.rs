//! Approved dev container definitions.
//!
//! The agent can edit its own definition, and parts of a definition reach the Windows host:
//! `${localEnv:NAME}` copies a Windows environment variable into the container, mounts share
//! host folders, and the image build reads its Dockerfile's build context and local
//! features. So a definition is only used once the user approved it: [`check`] compares the
//! definition file, its Dockerfile and the files the build reads (a [`Source`]) with the
//! version last approved for that file, shows the user what changed (environment variables by
//! name, never their values) and asks. Without a terminal to ask on, the approved version is
//! used instead. This runs before anything in the definition is fetched or built.
//!
//! Approved versions are kept per definition file in
//! `%LOCALAPPDATA%\agent-dev-container\approved`, which is never shared with a container:
//! `<key>.json`, and the files its build reads in `<key>\`, by hash.

use super::config::Config;
use super::inputs::{self, Input};
use super::Messages;
use crate::paths::{self, Access};
use crate::{Error, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// A Dockerfile and its text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Dockerfile {
    pub path: PathBuf,
    pub text: String,
}

/// A definition: the text of the definition file and of the Dockerfile it builds from, and the
/// other files its image build reads.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Source {
    /// The definition file.
    pub config: PathBuf,
    #[serde(rename = "definition")]
    pub text: String,
    pub dockerfile: Option<Dockerfile>,
    /// Empty in versions approved before these were recorded ([`Source::lists_inputs`]).
    #[serde(default)]
    pub inputs: Vec<Input>,
}

impl Source {
    /// Reads the definition `config` of host folder `workspace`, its Dockerfile, and what the
    /// image build reads. They're read to be reviewed, so before they're approved: the first two
    /// can't be on the network, and the rest isn't opened there.
    pub fn read(config: &Path, workspace: &Path) -> Result<Source> {
        paths::refuse_network(config, paths::chosen_folder(config, workspace))?;
        let config = PathBuf::from(paths::host_path(config)?);
        let text = read(&config)?;
        let spec = Config::parse_spec(&text, &config, workspace)?;
        let dockerfile = match spec.dockerfile() {
            Some((file, _)) => {
                let path = config.parent().unwrap_or(workspace).join(file);
                paths::refuse_network(&path, paths::chosen_folder(&config, workspace))?;
                let text = read(&path).map_err(|e| match e {
                    Error::Io { error, .. } => Error::io(format!("reading Dockerfile {}", path.display()), error),
                    e => e,
                })?;
                Some(Dockerfile { path, text })
            }
            None => None,
        };
        let dir = config.parent().unwrap_or(workspace);
        let inputs = inputs::wanted(&spec, dir, dockerfile.as_ref().map(|d| d.text.as_str()))?
            .into_iter()
            .map(|wanted| Input::list(wanted, paths::chosen_folder(&config, workspace)))
            .collect::<Result<_>>()?;
        Ok(Source { config, text, dockerfile, inputs })
    }

    /// Whether anything in it changed on disk since it was read for host folder `workspace`. What's
    /// now a link to the network has, and isn't opened.
    pub fn changed(&self, workspace: &Path) -> bool {
        !Source::read(&self.config, workspace).is_ok_and(|now| now.text == self.text && self.same(&now))
    }

    /// Writes this version back to its definition file, Dockerfile and local features,
    /// discarding what changed on disk since it was read for host folder `workspace`. It's an
    /// error if either of the first two is now a link to the network. The build context is left
    /// as it is: it can be the whole project, so what changed there may be work to keep.
    pub fn restore(&self, workspace: &Path) -> Result<()> {
        let chosen = paths::chosen_folder(&self.config, workspace);
        let write = |path: &Path, text: &str| {
            paths::refuse_network(path, chosen)?;
            std::fs::write(path, text).map_err(|e| Error::io(format!("writing {}", path.display()), e))
        };
        write(&self.config, &self.text)?;
        if let Some(dockerfile) = &self.dockerfile {
            write(&dockerfile.path, &dockerfile.text)?;
        }
        self.inputs.iter().filter(|i| i.feature.is_some()).try_for_each(Input::restore)
    }

    /// Whether `other` is the same definition: the same JSON (comments and formatting
    /// aside), the same Dockerfile and the same files for the build.
    pub fn same(&self, other: &Source) -> bool {
        let definition = match (self.raw(), other.raw()) {
            (Some(a), Some(b)) => a == b,
            _ => self.text == other.text,
        };
        definition
            && self.dockerfile == other.dockerfile
            && self.inputs.len() == other.inputs.len()
            && self.inputs.iter().zip(&other.inputs).all(|(a, b)| a.same(b))
    }

    /// Whether it lists the files its image build reads. Versions approved before those were
    /// recorded don't, so what they'd build isn't known.
    fn lists_inputs(&self, workspace: &Path) -> Result<bool> {
        let spec = Config::parse_spec(&self.text, &self.config, workspace)?;
        let dir = self.config.parent().unwrap_or(workspace);
        let wanted = inputs::wanted(&spec, dir, self.dockerfile.as_ref().map(|d| d.text.as_str()))?;
        Ok(wanted.iter().map(|w| &w.feature).eq(self.inputs.iter().map(|i| &i.feature)))
    }

    /// The definition's JSON, with its variables as written.
    fn raw(&self) -> Option<Value> {
        serde_json::from_str(&devcontainer_spec::strip_jsonc(&self.text)).ok()
    }
}

fn read(path: &Path) -> Result<String> {
    std::fs::read_to_string(path).map_err(|e| Error::io(format!("reading {}", path.display()), e))
}

/// The approved definitions.
#[derive(Debug, Clone)]
pub(crate) struct Approvals {
    dir: PathBuf,
}

/// An approved definition, as stored.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Approved {
    #[serde(flatten)]
    source: Source,
    /// Seconds since the Unix epoch.
    approved_at: u64,
}

impl Approvals {
    /// The approvals in `%LOCALAPPDATA%\agent-dev-container\approved`.
    pub fn new() -> Self {
        Self::in_dir(super::data_dir().join("approved"))
    }

    pub fn in_dir(dir: PathBuf) -> Self {
        Self { dir }
    }

    /// Where the approved version of definition `config` is kept: named by a hash of its
    /// path, ignoring case as Windows does.
    fn path(&self, config: &Path) -> PathBuf {
        let digest = Sha256::digest(config.to_string_lossy().to_lowercase());
        let key: String = digest.iter().take(8).map(|b| format!("{b:02x}")).collect();
        self.dir.join(format!("{key}.json"))
    }

    /// The approved version of definition `config`, if it was ever approved.
    pub fn get(&self, config: &Path) -> Result<Option<Source>> {
        let path = self.path(config);
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(Error::io(format!("reading {}", path.display()), e)),
        };
        let mut approved: Approved = serde_json::from_str(&text).map_err(|e| {
            Error::DevContainer(format!(
                "approved definition {} is invalid: {e}; delete it to review the definition again",
                path.display()
            ))
        })?;
        for input in &mut approved.source.inputs {
            input.kept_in = Some(path.with_extension(""));
        }
        let same_file = approved.source.config.to_string_lossy().eq_ignore_ascii_case(&config.to_string_lossy());
        Ok(same_file.then_some(approved.source))
    }

    /// Records `source` as the approved version of its definition file, with copies of the files
    /// its build reads.
    pub fn approve(&self, source: &Source) -> Result<()> {
        std::fs::create_dir_all(&self.dir).map_err(|e| Error::io(format!("creating {}", self.dir.display()), e))?;
        let approved_at = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
        let approved = Approved { source: source.clone(), approved_at };
        let text = serde_json::to_string_pretty(&approved).expect("approvals serialize") + "\n";
        // Write and rename, so a concurrent run never reads a partial file.
        let path = self.path(&source.config);
        let folder = path.with_extension("");
        let kept = keep_files(source, &folder)?;
        let partial = path.with_extension(format!("{}.partial", std::process::id()));
        std::fs::write(&partial, text).map_err(|e| Error::io(format!("writing {}", partial.display()), e))?;
        std::fs::rename(&partial, &path).map_err(|e| {
            let _ = std::fs::remove_file(&partial);
            Error::io(format!("writing {}", path.display()), e)
        })?;
        // The files of the version it replaces.
        for entry in std::fs::read_dir(&folder).into_iter().flatten().flatten() {
            if !entry.file_name().to_str().is_some_and(|name| kept.contains(name)) {
                let _ = std::fs::remove_file(entry.path());
            }
        }
        Ok(())
    }
}

/// Copies the files `source`'s build reads to `folder`, named by their hashes, which are returned.
fn keep_files(source: &Source, folder: &Path) -> Result<BTreeSet<String>> {
    let mut kept = BTreeSet::new();
    for input in inputs::kept(&source.inputs) {
        for file in input.files.iter().filter(|f| !f.path.ends_with('/')) {
            if kept.insert(file.sha256.clone()) {
                std::fs::create_dir_all(folder).map_err(|e| Error::io(format!("creating {}", folder.display()), e))?;
                let target = folder.join(&file.sha256);
                if target.is_file() {
                    continue;
                }
                let partial = target.with_extension(format!("{}.partial", std::process::id()));
                input.copy(file, &partial)?;
                std::fs::rename(&partial, &target)
                    .map_err(|e| Error::io(format!("writing {}", target.display()), e))?;
            }
        }
    }
    Ok(kept)
}

/// What [`check`] decided to run.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Checked {
    /// The definition as it is: it was approved before (or is the supported agent's
    /// template, which needs no approval).
    Unchanged,
    /// The definition as it is, approved just now.
    Approved,
    /// The version approved before, since the user declined the change.
    Declined(Source),
    /// The version approved before, since there was no terminal to ask on.
    Kept(Source),
}

/// Decides which version of definition `current` (for host folder `workspace`) to run. If
/// it isn't the approved version, `ask` is called with the review of the change (see
/// [`review`]) and returns whether the user approves it, or `None` when it can't ask. A
/// definition that was never approved and isn't approved now can't be run. `template`, the
/// supported agent's own template, is approved without asking.
pub(crate) fn check(
    approvals: &Approvals,
    current: &Source,
    template: &str,
    workspace: &Path,
    messages: &Messages,
    ask: &mut dyn FnMut(&str) -> Option<bool>,
) -> Result<Checked> {
    let approved = approvals.get(&current.config)?;
    if approved.as_ref().is_some_and(|a| a.same(current)) {
        return Ok(Checked::Unchanged);
    }
    let as_template =
        Source { config: current.config.clone(), text: template.to_string(), dockerfile: None, inputs: Vec::new() };
    if as_template.same(current) {
        approvals.approve(current)?;
        return Ok(Checked::Unchanged);
    }

    let path = visible(&current.config.display().to_string());
    let usable = approved.as_ref().is_some_and(|a| a.lists_inputs(workspace).unwrap_or(false));
    let mut text = match &approved {
        Some(_) if !usable => format!(
            "The dev container definition {path} was approved by a version of agent-dev-container that didn't check \
             the files its image build reads. Not approved yet:\n"
        ),
        Some(_) => format!("The dev container definition {path} changed since it was approved:\n"),
        None => format!("The dev container definition {path} hasn't been approved yet. It sets:\n"),
    };
    for line in review(approved.as_ref(), current, workspace) {
        text += &format!("  {}\n", visible(&line));
    }
    let text = text.trim_end();
    match (ask(text), approved.filter(|_| usable)) {
        (Some(true), _) => {
            approvals.approve(current)?;
            Ok(Checked::Approved)
        }
        (Some(false), Some(approved)) => Ok(Checked::Declined(approved)),
        (Some(false), None) => Err(Error::DevContainer(format!("{path} wasn't approved, so it can't be run"))),
        (None, Some(approved)) => {
            messages.warn(&format!(
                "{text}\nUsing the version approved before; run agent-dev-container in a terminal to review the change"
            ));
            Ok(Checked::Kept(approved))
        }
        (None, None) => {
            Err(Error::DevContainer(format!("{text}\nRun agent-dev-container in a terminal to review and approve it")))
        }
    }
}

/// `text` with the characters a terminal acts on instead of showing written as escapes (e.g.
/// `\u{1b}`), so a definition can't hide, reorder or add lines in its own review: control
/// characters except tab, text-direction characters, and line and paragraph separators.
fn visible(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '\t' => out.push(c),
            '\u{61c}' | '\u{200e}' | '\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}' => {
                out.extend(c.escape_default());
            }
            c if c.is_control() => out.extend(c.escape_default()),
            c => out.push(c),
        }
    }
    out
}

/// What changed from `old` (the approved version, or `None` if there's none) to `new`, for
/// host folder `workspace`, one line each: the definition's properties (`+` added, `-`
/// removed, `~` changed), the Dockerfile's lines, the files the build reads, and then notes on
/// what reaches the host (`note: ...`). Variables are shown as written, so environment
/// variables' values never appear. The lines hold the definition's text as it is: print them
/// with [`visible`].
fn review(old: Option<&Source>, new: &Source, workspace: &Path) -> Vec<String> {
    let raw = |s: Option<&Source>| s.and_then(Source::raw).unwrap_or_else(|| Value::Object(Map::new()));
    let (old_raw, new_raw) = (raw(old), raw(Some(new)));
    let mut out = Vec::new();
    diff("", Some(&old_raw), Some(&new_raw), &mut out);

    let old_dockerfile = old.and_then(|s| s.dockerfile.as_ref());
    if let Some(dockerfile) = new.dockerfile.as_ref().filter(|d| Some(*d) != old_dockerfile) {
        let before = old_dockerfile.filter(|d| d.path == dockerfile.path).map_or("", |d| d.text.as_str());
        out.push(format!("Dockerfile {}:", dockerfile.path.display()));
        out.extend(line_diff(before, &dockerfile.text).into_iter().map(|line| format!("  {line}")));
    }

    out.extend(inputs::review(old.map_or(&[], |s| &s.inputs), &new.inputs));

    let old_env = env_names(&old_raw);
    let new_env = env_names(&new_raw);
    if !new_env.is_empty() {
        let names: Vec<String> =
            new_env.iter().map(|n| if old_env.contains(n) { n.clone() } else { format!("{n} (new)") }).collect();
        out.push(format!(
            "note: reads Windows environment variables {}; their values can reach the container",
            names.join(", ")
        ));
    }
    let Ok(config) = Config::from_source(new, workspace) else {
        return out;
    };
    let old_shares = old.and_then(|s| Config::from_source(s, workspace).ok()).map(|c| c.shares).unwrap_or_default();
    for (path, access) in config.shares.iter().filter(|s| !old_shares.contains(s)) {
        let access = if *access == Access::ReadOnly { "read-only" } else { "read-write" };
        out.push(format!("note: shares host folder {} with the container ({access})", path.display()));
    }
    let old_ports = old.and_then(|s| Config::from_source(s, workspace).ok()).map(|c| c.ports).unwrap_or_default();
    for port in config.ports.iter().filter(|p| !old_ports.contains(p)) {
        out.push(format!("note: forwards Windows {} to the container", super::port_text(*port)));
    }
    for (what, path) in config.build_inputs() {
        if let Some(target) = paths::network_target(&path, paths::chosen_folder(config.path(), config.workspace())) {
            out.push(format!("note: the image build reads {what} {target}, on a network share or device; its files aren't shown here, and \
                 changes to them aren't noticed"));
            continue;
        }
        let path = paths::host_path(&path).map(PathBuf::from).unwrap_or(path);
        if !paths::is_within(config.workspace(), &path) {
            out.push(format!("note: the image build reads {what} {}, outside the workspace", path.display()));
        }
    }
    out
}

/// Lines for what differs between JSON values `old` and `new` at `path` (`None`: absent).
fn diff(path: &str, old: Option<&Value>, new: Option<&Value>, out: &mut Vec<String>) {
    if old == new {
        return;
    }
    let show = |v: &Value| serde_json::to_string(v).expect("JSON values serialize");
    if path == "customizations" {
        out.push("~ customizations (editor settings, which agent-dev-container doesn't use)".into());
        return;
    }
    if path == "mounts" {
        let empty = Vec::new();
        if let (Some(old), Some(new)) =
            (old.map_or(Some(&empty), Value::as_array), new.map_or(Some(&empty), Value::as_array))
        {
            out.extend(old.iter().filter(|m| !new.contains(m)).map(|m| format!("- mounts: {}", show(m))));
            out.extend(new.iter().filter(|m| !old.contains(m)).map(|m| format!("+ mounts: {}", show(m))));
            return;
        }
    }
    let empty = Map::new();
    // Objects are compared key by key; an object added or removed whole is listed by key too,
    // unless it's empty.
    let nonempty = |v: Option<&Value>| v.is_none_or(|v| v.as_object().is_some_and(|o| !o.is_empty()));
    if let (Some(o), Some(n)) = (old.map_or(Some(&empty), Value::as_object), new.map_or(Some(&empty), Value::as_object))
    {
        if (old.is_some() || nonempty(new)) && (new.is_some() || nonempty(old)) {
            let keys: BTreeSet<&String> = o.keys().chain(n.keys()).collect();
            for key in keys {
                diff(&child(path, key), o.get(key), n.get(key), out);
            }
            return;
        }
    }
    out.push(match (old, new) {
        (None, Some(new)) => format!("+ {path}: {}", show(new)),
        (Some(old), None) => format!("- {path}: {}", show(old)),
        (Some(old), Some(new)) => format!("~ {path}: {} -> {}", show(old), show(new)),
        (None, None) => unreachable!("equal values return early"),
    });
}

/// `path.key`, quoting `key` unless it's a plain name.
fn child(path: &str, key: &str) -> String {
    let plain = !key.is_empty() && key.chars().all(|c| c.is_ascii_alphanumeric() || "_-$".contains(c));
    let key = if plain { key.to_string() } else { Value::String(key.to_string()).to_string() };
    if path.is_empty() {
        key
    } else {
        format!("{path}.{key}")
    }
}

/// The Windows environment variables a definition reads, with `${localEnv:NAME}` or
/// `${env:NAME}` (with or without a default), outside `customizations`.
fn env_names(definition: &Value) -> BTreeSet<String> {
    fn walk(value: &Value, names: &mut BTreeSet<String>) {
        match value {
            Value::String(s) => {
                for start in s.match_indices("${").map(|(i, _)| i + 2) {
                    let rest = &s[start..];
                    if let Some(rest) = rest.strip_prefix("localEnv:").or_else(|| rest.strip_prefix("env:")) {
                        let name = &rest[..rest.find([':', '}']).unwrap_or(rest.len())];
                        if !name.is_empty() {
                            names.insert(name.to_string());
                        }
                    }
                }
            }
            Value::Array(items) => items.iter().for_each(|v| walk(v, names)),
            Value::Object(map) => map.values().for_each(|v| walk(v, names)),
            _ => {}
        }
    }
    let mut names = BTreeSet::new();
    match definition {
        Value::Object(map) => map.iter().filter(|(k, _)| *k != "customizations").for_each(|(_, v)| walk(v, &mut names)),
        other => walk(other, &mut names),
    }
    names
}

/// The lines removed from `old` (`- `) and added in `new` (`+ `), in order.
pub(super) fn line_diff(old: &str, new: &str) -> Vec<String> {
    let (a, b): (Vec<&str>, Vec<&str>) = (old.lines().collect(), new.lines().collect());
    let prefix = a.iter().zip(&b).take_while(|(x, y)| x == y).count();
    let suffix = a[prefix..].iter().rev().zip(b[prefix..].iter().rev()).take_while(|(x, y)| x == y).count();
    let (a, b) = (&a[prefix..a.len() - suffix], &b[prefix..b.len() - suffix]);
    let removed = |l: &&str| format!("- {l}");
    let added = |l: &&str| format!("+ {l}");
    // A longest common subsequence, unless the files are too big for it.
    if a.len().saturating_mul(b.len()) > 4_000_000 {
        return a.iter().map(removed).chain(b.iter().map(added)).collect();
    }
    let mut lcs = vec![vec![0u32; b.len() + 1]; a.len() + 1];
    for i in (0..a.len()).rev() {
        for j in (0..b.len()).rev() {
            lcs[i][j] = if a[i] == b[j] { lcs[i + 1][j + 1] + 1 } else { lcs[i + 1][j].max(lcs[i][j + 1]) };
        }
    }
    let (mut i, mut j, mut out) = (0, 0, Vec::new());
    while i < a.len() || j < b.len() {
        if i < a.len() && j < b.len() && a[i] == b[j] {
            i += 1;
            j += 1;
        } else if j == b.len() || (i < a.len() && lcs[i + 1][j] >= lcs[i][j + 1]) {
            out.push(removed(&a[i]));
            i += 1;
        } else {
            out.push(added(&b[j]));
            j += 1;
        }
    }
    out
}
