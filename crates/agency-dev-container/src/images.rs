//! Keeping images from piling up. Images are tagged by content (`agency-dev-container:<id>`), so
//! every change to a definition makes a new one, in three places: the tar in
//! `%LOCALAPPDATA%\agency-dev-container\images\`, the `wslc` build store, and MXC's store.
//!
//! The index (`images\index.json`) records the current image of each definition file. Only
//! the current images of definitions that still exist and were used in the last
//! [`KEEP_DAYS`] days are kept ([`Retained`]); the rest are removed from all three places.
//! MXC's store can only be reached through a live session, so it's pruned by each run
//! ([`prune_store`] with the run's session). Removing images frees space in the store's
//! disk for reuse but doesn't shrink it, so the store is deleted when its disk passes
//! [`STORE_CAP`] ([`prepare_store`]); the next run imports its image again.
//!
//! Everything here is best effort: a failure never stops a run.

use crate::devcontainer::{data_dir, Messages};
use crate::{Error, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Images are named `agency-dev-container:<id>`; base images built from a Dockerfile
/// `agency-dev-container-base:<id>`.
pub(crate) const IMAGE_NAME: &str = "agency-dev-container";
/// Definitions not used for this long are forgotten, and their images removed.
const KEEP_DAYS: u64 = 30;
/// Images (and tars) younger than this are never removed: a concurrent run may have built
/// one and not recorded it yet.
const GRACE: Duration = Duration::from_secs(3600);
/// MXC's store is deleted before a run once its disk is larger than this.
const STORE_CAP: u64 = 20 << 30;

/// MXC's image store: `%LOCALAPPDATA%\agency-dev-container\store`, used by agency-dev-container only.
pub(crate) fn store_dir() -> PathBuf {
    data_dir().join("store")
}

/// The store's disk, which the WSLC SDK creates in [`store_dir`].
pub(crate) fn store_disk() -> PathBuf {
    store_dir().join("storage.vhdx")
}

/// The store MXC uses when it isn't given one, shared with other MXC users. agency-dev-container
/// used it before it had its own, and removes it once.
fn old_store_dir() -> PathBuf {
    std::env::temp_dir().join("mxc-wslc-sessions")
}

fn images_dir() -> PathBuf {
    data_dir().join("images")
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Index {
    /// By definition file (lowercase).
    #[serde(default)]
    definitions: BTreeMap<String, Entry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Entry {
    config: PathBuf,
    /// Its current image.
    tag: String,
    /// The base image built from its Dockerfile, if it has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    base: Option<String>,
    /// Seconds since the Unix epoch.
    last_used: u64,
}

/// The images to keep: `repository:tag` references.
#[derive(Debug, Default, Clone)]
pub(crate) struct Retained(HashSet<String>);

impl Retained {
    fn keeps(&self, image: &str) -> bool {
        self.0.contains(image)
    }
}

impl Index {
    /// Drops the definitions that are gone or unused for [`KEEP_DAYS`], and returns the
    /// images of the rest.
    fn retain(&mut self, now: u64, exists: impl Fn(&Path) -> bool) -> Retained {
        let oldest = now.saturating_sub(KEEP_DAYS * 86_400);
        self.definitions.retain(|_, e| e.last_used >= oldest && exists(&e.config));
        Retained(self.definitions.values().flat_map(|e| std::iter::once(e.tag.clone()).chain(e.base.clone())).collect())
    }
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

fn index_key(config: &Path) -> String {
    config.to_string_lossy().to_lowercase()
}

fn read_index(path: &Path) -> Index {
    std::fs::read_to_string(path).ok().and_then(|text| serde_json::from_str(&text).ok()).unwrap_or_default()
}

/// Records `tag` (built on `base`) as the current image of definition `config`, used now,
/// and returns the images to keep.
pub(crate) fn record(config: &Path, tag: &str, base: Option<&str>) -> Result<Retained> {
    let dir = images_dir();
    std::fs::create_dir_all(&dir).map_err(|e| Error::io(format!("creating {}", dir.display()), e))?;
    let lock_path = dir.join("index.lock");
    let lock = std::fs::File::create(&lock_path).map_err(|e| Error::io(format!("creating {}", lock_path.display()), e))?;
    lock.lock().map_err(|e| Error::io(format!("locking {}", lock_path.display()), e))?;

    let path = dir.join("index.json");
    let mut index = read_index(&path);
    let base = base.filter(|b| b.starts_with(&format!("{IMAGE_NAME}-base:"))).map(String::from);
    index.definitions.insert(
        index_key(config),
        Entry { config: config.to_path_buf(), tag: tag.to_string(), base, last_used: now() },
    );
    let retained = index.retain(now(), Path::is_file);
    // Written whole and renamed, so a reader never sees a partial index.
    let partial = dir.join(format!("index.{}.partial", std::process::id()));
    let text = serde_json::to_string_pretty(&index).expect("the index serializes") + "\n";
    std::fs::write(&partial, text).map_err(|e| Error::io(format!("writing {}", partial.display()), e))?;
    std::fs::rename(&partial, &path).map_err(|e| {
        let _ = std::fs::remove_file(&partial);
        Error::io(format!("writing {}", path.display()), e)
    })?;
    Ok(retained)
}

/// The images to keep, as the index says now.
pub(crate) fn retained() -> Retained {
    read_index(&images_dir().join("index.json")).retain(now(), Path::is_file)
}

/// Removes the image tars not in `retained` (and leftovers of interrupted exports), and
/// reports what that freed to `messages`.
pub(crate) fn prune_tars(retained: &Retained, messages: &Messages) {
    let Ok(entries) = std::fs::read_dir(images_dir()) else { return };
    let mut freed = 0;
    let mut removed = 0;
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = entry.metadata() else { continue };
        let age = meta.modified().ok().and_then(|t| t.elapsed().ok()).unwrap_or_default();
        let name = entry.file_name().to_string_lossy().into_owned();
        let stale = match name.rsplit_once('.') {
            Some((_, "partial")) => age > Duration::from_secs(86_400),
            Some(("index", "json" | "lock")) => false,
            Some((id, "tar" | "json")) => age > GRACE && !retained.keeps(&format!("{IMAGE_NAME}:{id}")),
            _ => false,
        };
        if stale && std::fs::remove_file(&path).is_ok() {
            freed += meta.len();
            removed += name.ends_with(".tar") as usize;
        }
    }
    if removed > 0 {
        messages.info(&format!(
            "Removed {removed} old image tar(s) ({}) from {}",
            crate::progress::size(freed),
            images_dir().display()
        ));
    }
}

/// Removes agency-dev-container's images not in `retained` from a WSLC store: the `wslc`
/// build store (`session` from `WSLC_SESSION`, or the default), or MXC's (a run's session).
pub(crate) fn prune_store(session: Option<&str>, retained: &Retained) {
    let wslc = || {
        let mut cmd = Command::new("wslc");
        if let Some(session) = session {
            cmd.args(["--session", session]);
        }
        cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null());
        cmd
    };
    let Ok(output) = wslc().args(["image", "list", "--format", "json"]).output() else { return };
    if !output.status.success() {
        return;
    }
    let stale = stale_images(&String::from_utf8_lossy(&output.stdout), retained, now());
    if !stale.is_empty() {
        let _ = wslc().args(["image", "rm"]).args(&stale).output();
    }
}

/// The images in `wslc image list --format json` output (an object per line) that are
/// agency-dev-container's, not in `retained`, and older than [`GRACE`].
fn stale_images(list: &str, retained: &Retained, now: u64) -> Vec<String> {
    #[derive(Deserialize)]
    #[serde(rename_all = "PascalCase")]
    struct Listed {
        repository: String,
        tag: String,
        created_at: String,
    }
    let base = format!("{IMAGE_NAME}-base");
    list.lines()
        .filter_map(|line| serde_json::from_str::<Listed>(line).ok())
        .filter(|i| i.repository == IMAGE_NAME || i.repository == base)
        .filter(|i| unix_time(&i.created_at).is_some_and(|t| now.saturating_sub(t) > GRACE.as_secs()))
        .map(|i| format!("{}:{}", i.repository, i.tag))
        .filter(|image| !retained.keeps(image))
        .collect()
}

/// Seconds since the Unix epoch of a `wslc` time, `2026-11-24 13:31:34 -0500 EST`.
fn unix_time(text: &str) -> Option<u64> {
    let mut parts = text.split_whitespace();
    let (date, time, offset) = (parts.next()?, parts.next()?, parts.next()?);
    let num = |s: &str| s.parse::<i64>().ok();
    let mut d = date.splitn(3, '-').map(num);
    let (y, m, day) = (d.next()??, d.next()??, d.next()??);
    let mut t = time.splitn(3, ':').map(num);
    let (h, min, s) = (t.next()??, t.next()??, t.next()??);
    let sign = match offset.as_bytes().first()? {
        b'+' => 1,
        b'-' => -1,
        _ => return None,
    };
    let off = num(offset.get(1..3)?)? * 3600 + num(offset.get(3..5)?)? * 60;
    // Days from the civil date (Howard Hinnant's algorithm).
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    u64::try_from(days * 86_400 + h * 3600 + min * 60 + s - sign * off).ok()
}

/// Gets MXC's store ready for a run: removes the shared store agency-dev-container used before
/// (once), and deletes its own when the disk passed [`STORE_CAP`].
pub(crate) fn prepare_store(messages: Option<&Messages>) {
    let marker = data_dir().join("old-mxc-store-removed");
    if !marker.exists() {
        let old = old_store_dir();
        let removed = match std::fs::remove_file(old.join("storage.vhdx")) {
            Ok(()) => true,
            Err(e) => e.kind() == std::io::ErrorKind::NotFound,
        };
        if removed {
            let _ = std::fs::remove_dir_all(&old);
            let _ = std::fs::create_dir_all(data_dir());
            let _ = std::fs::write(&marker, "");
        }
    }
    let disk = store_disk();
    let size = crate::progress::file_size(&disk);
    if size > STORE_CAP && std::fs::remove_file(&disk).is_ok() {
        let _ = std::fs::remove_dir_all(store_dir());
        if let Some(messages) = messages {
            messages.info(&format!(
                "Reset MXC's image store ({}, over {}); this run imports its image again",
                crate::progress::size(size),
                crate::progress::size(STORE_CAP)
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(config: &str, tag: &str, base: Option<&str>, last_used: u64) -> Entry {
        Entry { config: config.into(), tag: tag.into(), base: base.map(Into::into), last_used }
    }

    #[test]
    fn keeps_only_current_images_of_live_recent_definitions() {
        let now = 100 * 86_400;
        let mut index = Index::default();
        for e in [
            entry(r"C:\a\devcontainer.json", "agency-dev-container:aaa", Some("agency-dev-container-base:ab"), now),
            entry(r"C:\gone\devcontainer.json", "agency-dev-container:ggg", None, now),
            entry(r"C:\old\devcontainer.json", "agency-dev-container:ooo", None, now - 31 * 86_400),
        ] {
            index.definitions.insert(index_key(&e.config), e);
        }
        let retained = index.retain(now, |p| !p.starts_with(r"C:\gone"));
        assert!(retained.keeps("agency-dev-container:aaa"));
        assert!(retained.keeps("agency-dev-container-base:ab"));
        assert!(!retained.keeps("agency-dev-container:ggg"));
        assert!(!retained.keeps("agency-dev-container:ooo"));
        assert_eq!(index.definitions.len(), 1);
    }

    #[test]
    fn stale_images_skips_others_retained_and_recent() {
        let now = unix_time("2026-11-24 18:00:00 -0500 EST").unwrap();
        let line = |repo: &str, tag: &str, created: &str| {
            format!(r#"{{"Repository":"{repo}","Tag":"{tag}","CreatedAt":"{created}","ID":"x"}}"#)
        };
        let list = [
            line("agency-dev-container", "old", "2026-11-20 13:57:31 -0500 EST"),
            line("agency-dev-container-base", "oldbase", "2026-11-20 13:57:31 -0500 EST"),
            line("agency-dev-container", "kept", "2026-11-20 13:57:31 -0500 EST"),
            line("agency-dev-container", "fresh", "2026-11-24 17:30:00 -0500 EST"),
            line("mcr.microsoft.com/devcontainers/base", "ubuntu", "2026-11-20 10:49:35 -0500 EST"),
        ]
        .join("\n");
        let retained = Retained(["agency-dev-container:kept".to_string()].into());
        assert_eq!(
            stale_images(&list, &retained, now),
            ["agency-dev-container:old", "agency-dev-container-base:oldbase"]
        );
    }

    #[test]
    fn parses_wslc_times() {
        assert_eq!(unix_time("1970-01-01 00:00:00 +0000 UTC"), Some(0));
        assert_eq!(unix_time("2026-11-24 13:31:34 -0500 EST"), Some(1_795_545_094));
        assert_eq!(unix_time("garbage"), None);
    }
}
