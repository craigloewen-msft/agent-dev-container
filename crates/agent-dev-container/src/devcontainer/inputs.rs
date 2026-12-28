//! The files an image build reads besides the Dockerfile: local features, and what the
//! Dockerfile uses from its build context.
//!
//! The agent can edit them, so they're approved with the definition ([`super::approval`]): an
//! [`Input`] lists a folder's files with their hashes, and a build gets copies that are checked
//! against them ([`Input::for_build`]), not the folder itself (unless it's on a network share).

use super::approval::line_diff;
use super::context::{sources, Glob, Ignore};
use crate::progress::size;
use crate::{paths, Error, Result};
use devcontainer_spec::{DevContainerConfig, FeatureSource};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::io::Read;
use std::path::{Path, PathBuf};

/// Up to this many bytes of a definition's input files are kept when it's approved.
const KEPT: u64 = 100 * 1024 * 1024;
/// Bigger files are only named in a review.
const SHOWN_FILE: u64 = 1024 * 1024;
/// Longer lines are cut in a review.
const SHOWN_LINE: usize = 500;
/// How many changed lines of build context files a review shows, and how many more files it
/// names. (All of a feature's are shown, since it's a script that runs as root.)
const SHOWN_LINES: usize = 400;
const SHOWN_NAMES: usize = 100;

/// A folder the image build reads, and the files in it that it uses.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Input {
    /// The local feature it is, as written in the definition; `None` for the build context.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub feature: Option<String>,
    pub dir: PathBuf,
    /// Whether `dir` is on a network share. That isn't opened before it's approved, so its files
    /// aren't listed, and approving it covers what's there when it's built.
    #[serde(default)]
    pub network: bool,
    /// See [`paths::chosen_folder`].
    chosen: PathBuf,
    /// By path.
    pub files: Vec<File>,
    /// The links in it that the build doesn't get.
    #[serde(skip)]
    links: Vec<String>,
    /// For an approved version: the folder its files were kept in, by hash.
    #[serde(skip)]
    pub kept_in: Option<PathBuf>,
}

/// A file, or an empty folder (whose path ends with `/`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct File {
    /// In the input's folder, with `/`.
    pub path: String,
    pub size: u64,
    pub sha256: String,
}

/// An [`Input`] to list.
pub(crate) struct Wanted {
    /// See [`Input::feature`].
    pub feature: Option<String>,
    dir: PathBuf,
    /// The files that are used.
    used: Vec<Glob>,
}

/// The inputs of a definition in folder `dir` with this `spec` and Dockerfile text: each local
/// feature, then the build context if the Dockerfile uses it.
pub(crate) fn wanted(spec: &DevContainerConfig, dir: &Path, dockerfile: Option<&str>) -> Result<Vec<Wanted>> {
    let mut wanted = Vec::new();
    for request in spec.feature_requests()? {
        if let FeatureSource::Local(path) = request.source {
            wanted.push(Wanted {
                feature: Some(request.reference),
                dir: dir.join(path),
                used: vec![Glob::everything()],
            });
        }
    }
    if let (Some(text), Some((_, build))) = (dockerfile, spec.dockerfile()) {
        let used = sources(text, &build.args);
        if !used.is_empty() {
            let context = build.context.as_deref().unwrap_or(".");
            wanted.push(Wanted { feature: None, dir: dir.join(context), used });
        }
    }
    Ok(wanted)
}

/// The `inputs` whose files are kept when they're approved: the first ones that fit in [`KEPT`].
pub(crate) fn kept(inputs: &[Input]) -> impl Iterator<Item = &Input> {
    let mut left = KEPT;
    inputs.iter().filter(move |input| match left.checked_sub(input.size()) {
        Some(rest) => {
            left = rest;
            true
        }
        None => false,
    })
}

impl Input {
    /// Lists the files `wanted` that are there now, leaving out what a build context's
    /// `.dockerignore` ignores. A folder that doesn't exist has none. `chosen` is the definition's
    /// [`paths::chosen_folder`].
    pub fn list(wanted: Wanted, chosen: &Path) -> Result<Input> {
        let Wanted { feature, dir, used } = wanted;
        let share = paths::network_target(&dir, chosen);
        let network = share.is_some();
        let dir = PathBuf::from(share.map_or_else(|| paths::host_path(&dir), Ok)?);
        let chosen = chosen.to_path_buf();
        let mut input = Input { feature, dir, network, chosen, files: Vec::new(), links: Vec::new(), kept_in: None };
        if network {
            return Ok(input);
        }
        let ignore = match input.file_at(&input.dir.join(IGNORE_FILE)) {
            Some(path) if input.feature.is_none() => {
                let text = std::fs::read(&path).map_err(|e| Error::io(format!("reading {}", path.display()), e))?;
                Ignore::parse(&String::from_utf8_lossy(&text))
            }
            _ => Ignore::default(),
        };
        if input.dir.try_exists().map_err(|e| Error::io(format!("reading {}", input.dir.display()), e))? {
            input.walk("", &used, &ignore)?;
        }
        input.files.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(input)
    }

    /// Adds the files in subfolder `folder` (empty, or ending with `/`).
    fn walk(&mut self, folder: &str, used: &[Glob], ignore: &Ignore) -> Result<()> {
        let dir = self.dir.join(folder);
        let reading = |e| Error::io(format!("reading {}", dir.display()), e);
        for entry in std::fs::read_dir(&dir).map_err(reading)? {
            let entry = entry.map_err(reading)?;
            let kind = entry.file_type().map_err(reading)?;
            let name = entry.file_name();
            let name = name.to_str().ok_or_else(|| {
                Error::DevContainer(format!("{} has a name that isn't valid Unicode", entry.path().display()))
            })?;
            let path = format!("{folder}{name}");
            // The build applies the .dockerignore itself too, so it needs it.
            let ignore_file = self.feature.is_none() && path == IGNORE_FILE;
            let wanted = ignore_file || used.iter().any(|g| g.matches(&path)) && !ignore.ignores(&path);
            if kind.is_dir() {
                let before = self.files.len();
                if used.iter().any(|g| g.may_match_in(&path)) && !ignore.ignores_all_in(&path) {
                    self.walk(&format!("{path}/"), used, ignore)?;
                }
                if wanted && self.files.len() == before {
                    self.files.push(File { path: format!("{path}/"), size: 0, sha256: String::new() });
                }
            } else if wanted {
                // Only links need following: the folders walked aren't links.
                let file = if kind.is_file() { Some(entry.path()) } else { self.file_at(&entry.path()) };
                match file {
                    Some(file) => {
                        let (size, sha256) = hash(&file)?;
                        self.files.push(File { path, size, sha256 });
                    }
                    None => self.links.push(path),
                }
            } else if kind.is_symlink() && used.iter().any(|g| g.may_match_in(&path)) {
                self.links.push(path);
            }
        }
        Ok(())
    }

    /// Whether a build gets the same from `other`.
    pub fn same(&self, other: &Input) -> bool {
        (&self.feature, &self.dir, self.network, &self.files)
            == (&other.feature, &other.dir, other.network, &other.files)
    }

    fn size(&self) -> u64 {
        self.files.iter().map(|f| f.size).sum()
    }

    /// The folder a build gets for it: a copy of its files, put in `to`, or itself if it's on a
    /// network share.
    pub fn for_build(&self, to: PathBuf) -> Result<PathBuf> {
        if self.network {
            return Ok(self.dir.clone());
        }
        self.copy_to(&to)?;
        Ok(to)
    }

    /// The file at `path`: itself, or what it links to, unless that's a folder or on a network
    /// share (which isn't opened).
    fn file_at(&self, path: &Path) -> Option<PathBuf> {
        if paths::network_target(path, &self.chosen).is_some() {
            return None;
        }
        let file = PathBuf::from(paths::host_path(path).ok()?);
        file.is_file().then_some(file)
    }

    /// Copies its files to folder `to`, exactly as listed: from where they were kept, else from
    /// its folder, if they're still the same there.
    pub fn copy_to(&self, to: &Path) -> Result<()> {
        create_dir(to)?;
        for file in &self.files {
            let target = to.join(&file.path);
            if file.path.ends_with('/') {
                create_dir(&target)?;
                continue;
            }
            create_dir(target.parent().unwrap_or(to))?;
            if target.exists() {
                return Err(Error::DevContainer(format!(
                    "{} has several files named {}, ignoring case, which can't be built on Windows",
                    self.dir.display(),
                    file.path
                )));
            }
            self.copy(file, &target)?;
        }
        Ok(())
    }

    /// Copies `file` to `target`, checking the copy.
    pub fn copy(&self, file: &File, target: &Path) -> Result<()> {
        let source = self.dir.join(&file.path);
        let kept = self.kept_in.as_ref().map(|dir| dir.join(&file.sha256)).filter(|kept| kept.is_file());
        if let Some(from) = kept.or_else(|| self.file_at(&source)) {
            std::fs::copy(&from, target).map_err(|e| Error::io(format!("copying {}", from.display()), e))?;
            if hash(target)?.1 == file.sha256 {
                return Ok(());
            }
        }
        let _ = std::fs::remove_file(target);
        Err(Error::DevContainer(if self.kept_in.is_some() {
            format!(
                "{} changed since it was approved, and its approved version wasn't kept (only {} of files are, per \
                 definition); change it back, or run agent-dev-container in a terminal to approve the change",
                source.display(),
                size(KEPT)
            )
        } else {
            format!("{} changed after it was checked; run agent-dev-container again", source.display())
        }))
    }

    /// Writes its files that changed or are missing back to its folder, where they were kept.
    /// Nothing is deleted, or written through a link.
    pub fn restore(&self) -> Result<()> {
        let Some(kept_in) = &self.kept_in else { return Ok(()) };
        for file in self.files.iter().filter(|f| !f.path.ends_with('/')) {
            let path = self.dir.join(&file.path);
            // The links that were in the way when it was approved aren't in `dir`, or are the user's.
            let is_link = |p: &Path| !paths::is_within(p, &self.chosen) && p.is_symlink();
            let linked = paths::network_target(&path, &self.chosen).is_some() || path.ancestors().any(is_link);
            if linked || hash(&path).is_ok_and(|(_, sha256)| sha256 == file.sha256) {
                continue;
            }
            let Ok(bytes) = std::fs::read(kept_in.join(&file.sha256)) else { continue };
            create_dir(path.parent().unwrap_or(&self.dir))?;
            std::fs::write(&path, bytes).map_err(|e| Error::io(format!("writing {}", path.display()), e))?;
        }
        Ok(())
    }

    /// The text of `file`, unless it's binary, too big to show or changed since it was listed.
    fn text(&self, file: &File) -> Option<String> {
        if file.size > SHOWN_FILE {
            return None;
        }
        let kept = self.kept_in.as_ref().map(|dir| dir.join(&file.sha256));
        let bytes = kept
            .into_iter()
            .chain(self.file_at(&self.dir.join(&file.path)))
            .filter_map(|path| std::fs::read(path).ok())
            .find(|bytes| hex(&Sha256::digest(bytes)) == file.sha256)?;
        String::from_utf8(bytes).ok().filter(|text| !text.contains('\0'))
    }

    /// What `file` was changed to from `old` (a file of `before`): a line naming it, and its
    /// changed lines.
    fn review_file(&self, file: &File, old: Option<(&Input, &File)>) -> (String, Vec<String>) {
        let name = format!("{} {}", if old.is_some() { "~" } else { "+" }, file.path);
        if file.path.ends_with('/') {
            return (format!("{name} (empty folder)"), Vec::new());
        }
        let path = self.dir.join(&file.path);
        let name = match self.file_at(&path).filter(|real| *real != path) {
            Some(real) => format!("{name} (what it links to: {})", real.display()),
            None => name,
        };
        let Some(text) = self.text(file) else {
            return (format!("{name} ({}; not shown, as it's binary or big)", size(file.size)), Vec::new());
        };
        let old_text = old.map(|(input, file)| input.text(file));
        let lines = line_diff(old_text.as_ref().and_then(|t| t.as_deref()).unwrap_or_default(), &text);
        let note = match old_text {
            Some(None) => " (shown whole, as its approved version can't be)",
            _ if text.is_empty() => " (empty)",
            Some(Some(_)) if lines.is_empty() => " (only line endings changed)",
            _ => "",
        };
        (name + note, lines.iter().map(|line| cut(line)).collect())
    }
}

/// What changed from inputs `old` (approved) to `new`, one line each, with notes on what isn't
/// shown, kept or built. As in [`super::approval`], the text is as it is in the files.
pub(crate) fn review(old: &[Input], new: &[Input]) -> Vec<String> {
    let mut out = Vec::new();
    for input in new {
        let before = old.iter().find(|o| o.feature == input.feature && o.dir == input.dir);
        // A network share is in the notes on what's outside the workspace.
        if input.network || before.is_some_and(|b| b.same(input)) {
            continue;
        }
        let what = match &input.feature {
            Some(feature) => format!("Local feature {}", feature),
            None => "Files the Dockerfile uses".into(),
        };
        out.push(format!("{what}, in {}:", input.dir.display()));
        let old_file = |path: &str| before.and_then(|b| Some((b, b.files.iter().find(|f| f.path == path)?)));
        let (mut lines_left, mut names_left, mut more) = match input.feature {
            Some(_) => (usize::MAX, usize::MAX, 0),
            None => (SHOWN_LINES, SHOWN_NAMES, 0),
        };
        for file in &input.files {
            let old = old_file(&file.path);
            if old.is_some_and(|(_, old)| old == file) {
                continue;
            }
            if names_left == 0 {
                more += 1;
                continue;
            }
            let (name, lines) = input.review_file(file, old);
            if !lines.is_empty() && lines.len() <= lines_left {
                lines_left -= lines.len();
                out.push(format!("  {name}"));
                out.extend(lines.iter().map(|line| format!("    {line}")));
            } else {
                names_left -= 1;
                let hidden = if lines.is_empty() { "".into() } else { format!(" ({} lines, not shown)", lines.len()) };
                out.push(format!("  {name}{hidden}"));
            }
        }
        for file in before.iter().flat_map(|b| &b.files) {
            if input.files.iter().any(|f| f.path == file.path) {
                continue;
            }
            if names_left == 0 {
                more += 1;
                continue;
            }
            names_left -= 1;
            out.push(format!("  - {} (deleted)", file.path));
        }
        if more > 0 {
            out.push(format!("  and {more} more changed files, not shown"));
        }
        for link in input.links.iter().take(SHOWN_NAMES) {
            out.push(format!("  note: link {} is left out: only links to files that Windows can open, and not on a network share, are \
                 followed", link));
        }
        if let Some(more @ 1..) = input.links.len().checked_sub(SHOWN_NAMES) {
            out.push(format!("  note: and so are {more} more links"));
        }
        if !kept(new).any(|k| k.feature == input.feature) {
            out.push(format!(
                "  note: these files are {}, too big to keep a copy of (the limit is {}): changes to them are still \
                 noticed, but the version you approve can't be built again once they change",
                size(input.size()),
                size(KEPT)
            ));
        }
    }
    out
}

const IGNORE_FILE: &str = ".dockerignore";

/// The size and SHA-256 of file `path`.
fn hash(path: &Path) -> Result<(u64, String)> {
    let reading = |e| Error::io(format!("reading {}", path.display()), e);
    let mut file = std::fs::File::open(path).map_err(reading)?;
    let (mut hash, mut size, mut buffer) = (Sha256::new(), 0, vec![0; 256 * 1024]);
    loop {
        let read = file.read(&mut buffer).map_err(reading)?;
        if read == 0 {
            return Ok((size, hex(&hash.finalize())));
        }
        hash.update(&buffer[..read]);
        size += read as u64;
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn create_dir(path: &Path) -> Result<()> {
    std::fs::create_dir_all(path).map_err(|e| Error::io(format!("creating {}", path.display()), e))
}

/// `line`, cut if it's very long.
fn cut(line: &str) -> String {
    match line.char_indices().nth(SHOWN_LINE) {
        Some((end, _)) => format!("{}... ({} more characters)", &line[..end], line[end..].chars().count()),
        None => line.to_string(),
    }
}
