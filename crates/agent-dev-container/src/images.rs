//! Keeping images from piling up. Images are tagged by content (`agent-dev-container:<id>`), so
//! every change to a definition makes a new one, in three places: the tar in
//! `%LOCALAPPDATA%\agent-dev-container\images\`, the `wslc` build store, and MXC's store.
//!
//! The index (`images\index.json`) records the current image of each definition file, and its
//! last `--rebuild` ([`Rebuilt`]). Only the current images of definitions that may still
//! exist and were used in the last [`KEEP_DAYS`] days are kept ([`Retained`]); the rest are
//! removed from all three places.
//! MXC's store can only be reached through a live session, so it's pruned by each run
//! ([`prune_store`] with the run's session). Removing images frees space in the store's
//! disk for reuse but doesn't shrink it, so the store is deleted when its disk passes
//! [`STORE_CAP`]; the next run imports its image again.
//!
//! A store can only be used by one live session, so concurrent runs each lease their own
//! ([`Store::lease`]): `store\slot-<n>`, the first one no other run holds, preferring one
//! with the run's named volumes (`store\slot-<n>\volumes\<name>.vhdx`), which live in a store.
//! Images are built straight into a run's store when it exists, without a tar, so each store
//! lists the images it has in `store\slot-<n>\images.txt` ([`Store::has_image`]): a tag listed
//! there needs no tar. Pruning keeps that list in step with the store.
//!
//! Everything here is best effort: a failure never stops a run.

use crate::devcontainer::{data_dir, Messages};
use crate::{Error, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::fs::{File, OpenOptions, TryLockError};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Images are named `agent-dev-container:<id>`; base images built from a Dockerfile
/// `agent-dev-container-base:<id>`.
pub(crate) const IMAGE_NAME: &str = "agent-dev-container";
/// Definitions not used for this long are forgotten, and their images removed.
const KEEP_DAYS: u64 = 30;
/// Images (and tars) younger than this are never removed: a concurrent run may have built
/// one and not recorded it yet.
const GRACE: Duration = Duration::from_secs(3600);
/// A store is deleted before a run once its disk is larger than this.
const STORE_CAP: u64 = 20 << 30;
/// How many runs can run at once, each in its own store.
const STORE_SLOTS: usize = 16;
/// `ERROR_SHARING_VIOLATION`: a live session has the store's disk.
const SHARING_VIOLATION: i32 = 32;
/// The file in a store's folder listing the images it has.
const STORE_LIST: &str = "images.txt";

/// agent-dev-container's MXC image stores: `%LOCALAPPDATA%\agent-dev-container\store`.
fn stores_dir() -> PathBuf {
    data_dir().join("store")
}

/// The store MXC uses when it isn't given one, shared with other MXC users. agent-dev-container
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
    /// Its last `--rebuild`, if it had one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    rebuilt: Option<Rebuilt>,
    /// Seconds since the Unix epoch.
    last_used: u64,
}

/// A `--rebuild` of a definition. Its stamp is part of the definition's builds from then on, so
/// they install everything again instead of using layers cached before it, and later runs find
/// the rebuilt image.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Rebuilt {
    /// Unique to this rebuild.
    pub stamp: String,
    /// The Dockerfile it built ([`dockerfile_id`](crate::devcontainer::dockerfile_id)), if the
    /// definition has one. Another Dockerfile is built without the stamp.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dockerfile: Option<String>,
}

impl Rebuilt {
    pub fn now(dockerfile: Option<String>) -> Self {
        let stamp = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos());
        Self { stamp: stamp.to_string(), dockerfile }
    }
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
    /// Makes `tag` (built on `base`) the current image of definition `config`, used at `now`.
    /// Its last rebuild is `rebuilt`, else the one it had.
    fn record(&mut self, config: &Path, tag: &str, base: Option<&str>, rebuilt: Option<Rebuilt>, now: u64) {
        let key = index_key(config);
        let rebuilt = rebuilt.or_else(|| self.definitions.get(&key)?.rebuilt.clone());
        let base = base.filter(|b| b.starts_with(&format!("{IMAGE_NAME}-base:"))).map(String::from);
        let entry = Entry { config: config.to_path_buf(), tag: tag.to_string(), base, rebuilt, last_used: now };
        self.definitions.insert(key, entry);
    }

    /// Drops the definitions that are gone or unused for [`KEEP_DAYS`], and returns the
    /// images of the rest.
    fn retain(&mut self, now: u64, exists: impl Fn(&Path) -> bool) -> Retained {
        let oldest = now.saturating_sub(KEEP_DAYS * 86_400);
        self.definitions.retain(|_, e| e.last_used >= oldest && exists(&e.config));
        Retained(self.definitions.values().flat_map(|e| std::iter::once(e.tag.clone()).chain(e.base.clone())).collect())
    }
}

/// Whether definition `config` may still exist: it's there, or its drive isn't. `\\` paths
/// aren't checked, since checking one in `\\wsl.localhost` can be slow or start the distro.
fn may_exist(config: &Path) -> bool {
    config.as_os_str().as_encoded_bytes().starts_with(br"\\")
        || config.try_exists().unwrap_or(true)
        || !config.ancestors().last().is_some_and(Path::exists)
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

/// The last `--rebuild` of definition `config`, if it had one.
pub(crate) fn rebuilt(config: &Path) -> Option<Rebuilt> {
    read_index(&images_dir().join("index.json")).definitions.remove(&index_key(config))?.rebuilt
}

/// Records `tag` (built on `base`) as the current image of definition `config`, used now, and
/// `rebuilt` as its last rebuild if this was one, and returns the images to keep.
pub(crate) fn record(config: &Path, tag: &str, base: Option<&str>, rebuilt: Option<Rebuilt>) -> Result<Retained> {
    let dir = images_dir();
    std::fs::create_dir_all(&dir).map_err(|e| Error::io(format!("creating {}", dir.display()), e))?;
    let lock_path = dir.join("index.lock");
    let lock =
        std::fs::File::create(&lock_path).map_err(|e| Error::io(format!("creating {}", lock_path.display()), e))?;
    lock.lock().map_err(|e| Error::io(format!("locking {}", lock_path.display()), e))?;

    let path = dir.join("index.json");
    let mut index = read_index(&path);
    index.record(config, tag, base, rebuilt, now());
    let retained = index.retain(now(), may_exist);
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
    read_index(&images_dir().join("index.json")).retain(now(), may_exist)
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

/// Removes agent-dev-container's images not in `retained` from a WSLC store: the `wslc`
/// build store (`session` from `WSLC_SESSION`, or the default), or MXC's (a run's session, and
/// its `store` folder, whose image list is updated to what's left).
pub(crate) fn prune_store(session: Option<&str>, store: Option<&Path>, retained: &Retained) {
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
    let list = String::from_utf8_lossy(&output.stdout);
    let stale = stale_images(&list, retained, now());
    if !stale.is_empty() {
        let _ = wslc().args(["image", "rm"]).args(&stale).output();
    }
    if let Some(store) = store {
        let listed = store_images(&list);
        // Read again when writing, so an image recorded meanwhile stays listed.
        let gone: HashSet<String> =
            read_store_list(store).into_iter().filter(|t| !listed.contains(t)).chain(stale).collect();
        update_store_list(store, |tags| {
            tags.extend(listed);
            tags.retain(|t| !gone.contains(t));
        });
    }
}

/// The agent-dev-container images (not base images) in `wslc image list --format json`
/// output.
fn store_images(list: &str) -> HashSet<String> {
    #[derive(Deserialize)]
    #[serde(rename_all = "PascalCase")]
    struct Listed {
        repository: String,
        tag: String,
    }
    list.lines()
        .filter_map(|line| serde_json::from_str::<Listed>(line).ok())
        .filter(|i| i.repository == IMAGE_NAME)
        .map(|i| format!("{}:{}", i.repository, i.tag))
        .collect()
}

/// The images store folder `dir` lists as having ([`Store::has_image`]).
fn read_store_list(dir: &Path) -> HashSet<String> {
    std::fs::read_to_string(dir.join(STORE_LIST))
        .map(|text| text.lines().map(str::trim).filter(|l| !l.is_empty()).map(String::from).collect())
        .unwrap_or_default()
}

/// Changes the images store folder `dir` lists, writing the list whole and renaming it, so a
/// reader never sees a partial one.
fn update_store_list(dir: &Path, change: impl FnOnce(&mut HashSet<String>)) {
    let mut tags = read_store_list(dir);
    change(&mut tags);
    let mut tags: Vec<String> = tags.into_iter().collect();
    tags.sort();
    let partial = dir.join(format!("{STORE_LIST}.{}.partial", std::process::id()));
    let text: String = tags.iter().map(|t| format!("{t}\n")).collect();
    if std::fs::write(&partial, text).is_err() || std::fs::rename(&partial, dir.join(STORE_LIST)).is_err() {
        let _ = std::fs::remove_file(&partial);
    }
}

/// The images in `wslc image list --format json` output (an object per line) that are
/// agent-dev-container's, not in `retained`, and older than [`GRACE`].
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

/// A run's MXC image store, leased until it's dropped.
#[derive(Debug)]
pub(crate) struct Store {
    dir: PathBuf,
    _lock: File,
}

impl Store {
    /// Leases a store no other run holds: the first one with the most of `volumes` (the run's
    /// named volumes, which live in a store), after removing the shared store
    /// agent-dev-container used before (once). It's deleted first when its disk passed
    /// [`STORE_CAP`] (volumes included), and so are other unused stores not used for
    /// [`KEEP_DAYS`]; both are reported to `messages`.
    pub(crate) fn lease(messages: Option<&Messages>, volumes: &[&str]) -> Result<Store> {
        remove_old_store();
        let root = stores_dir();
        std::fs::create_dir_all(&root).map_err(|e| Error::io(format!("creating {}", root.display()), e))?;
        let info = |text: String| {
            if let Some(messages) = messages {
                messages.info(&text);
            }
        };
        let slot_dir = |slot: usize| root.join(format!("slot-{slot}"));
        let held = |slot: usize| volumes.iter().filter(|v| has_volume(&slot_dir(slot), v)).count();
        // Stable, so stores with as many of the volumes stay in slot order.
        let mut order: Vec<usize> = (0..STORE_SLOTS).collect();
        order.sort_by_key(|&slot| std::cmp::Reverse(held(slot)));
        for &slot in &order {
            let Some(store) = Store::try_slot(&root, slot)? else { continue };
            if slot != order[0] {
                info(format!(
                    "Another run is using the image store {}, so this one uses {}",
                    slot_dir(order[0]).display(),
                    store.dir.display()
                ));
            }
            if !store.disk().exists() {
                // A volume's disk is useless without the store that knows it, and in the way
                // of a new one; so is its image list.
                let _ = std::fs::remove_dir_all(store.dir.join("volumes"));
                let _ = std::fs::remove_file(store.dir.join(STORE_LIST));
            }
            let size = crate::progress::file_size(&store.disk());
            if size > STORE_CAP && store.clear() {
                info(format!(
                    "Reset the image store {} ({}, over {}); this run imports its image again",
                    store.dir.display(),
                    crate::progress::size(size),
                    crate::progress::size(STORE_CAP)
                ));
            }
            remove_unused_stores(&root, slot);
            return Ok(store);
        }
        Err(Error::Config(format!("all {STORE_SLOTS} image stores in {} are in use by other runs", root.display())))
    }

    /// Store `slot` if no other run holds it.
    fn try_slot(root: &Path, slot: usize) -> Result<Option<Store>> {
        let lock_path = root.join(format!("slot-{slot}.lock"));
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&lock_path)
            .map_err(|e| Error::io(format!("opening {}", lock_path.display()), e))?;
        match lock.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => return Ok(None),
            Err(TryLockError::Error(e)) => return Err(Error::io(format!("locking {}", lock_path.display()), e)),
        }
        let store = Store { dir: root.join(format!("slot-{slot}")), _lock: lock };
        // A session can outlive the run that held the lock (WSLC reaps a crashed run's after
        // up to a minute), and keeps the disk open meanwhile.
        if disk_in_use(&store.disk()) {
            return Ok(None);
        }
        if slot == 0 {
            adopt_unslotted_disk(root, &store);
        }
        Ok(Some(store))
    }

    /// The folder MXC is given as `storage_path`.
    pub(crate) fn dir(&self) -> &Path {
        &self.dir
    }

    /// The store's disk, which the WSLC SDK creates in [`dir`](Self::dir).
    pub(crate) fn disk(&self) -> PathBuf {
        self.dir.join("storage.vhdx")
    }

    /// Whether the store has named volume `name`.
    pub(crate) fn has_volume(&self, name: &str) -> bool {
        has_volume(&self.dir, name)
    }

    /// Whether the store lists image `tag` (`repository:tag`) as one it has, so MXC needs
    /// no tar to start it.
    pub(crate) fn has_image(&self, tag: &str) -> bool {
        self.disk().exists() && read_store_list(&self.dir).contains(tag)
    }

    /// Lists image `tag`, just built into the store, as one it has.
    pub(crate) fn add_image(&self, tag: &str) {
        update_store_list(&self.dir, |tags| {
            tags.insert(tag.to_string());
        });
    }

    /// Waits up to `timeout` for no session to have the store's disk (one can outlive the
    /// run or build that used it by a moment), and says whether none has it.
    pub(crate) fn wait_until_free(&self, timeout: Duration) -> bool {
        let since = std::time::Instant::now();
        while disk_in_use(&self.disk()) {
            if since.elapsed() > timeout {
                return false;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        true
    }

    /// Deletes the store (it's held, so nothing uses it), and says whether it did.
    fn clear(&self) -> bool {
        std::fs::remove_file(self.disk()).is_ok() && {
            let _ = std::fs::remove_dir_all(&self.dir);
            true
        }
    }
}

/// Whether store folder `dir` has named volume `name`: WSLC keeps each in
/// `volumes\<name>.vhdx`.
fn has_volume(dir: &Path, name: &str) -> bool {
    dir.join("volumes").join(format!("{name}.vhdx")).is_file()
}

fn disk_in_use(disk: &Path) -> bool {
    use std::os::windows::fs::OpenOptionsExt;
    OpenOptions::new().read(true).share_mode(0).open(disk).is_err_and(|e| e.raw_os_error() == Some(SHARING_VIOLATION))
}

/// Moves the disk of the single store agent-dev-container used before slots into
/// `slot`, keeping its images, or deletes it when the slot has its own.
fn adopt_unslotted_disk(root: &Path, slot: &Store) {
    let old = root.join("storage.vhdx");
    if !old.exists() || disk_in_use(&old) {
        return;
    }
    if slot.disk().exists()
        || std::fs::create_dir_all(&slot.dir).is_err()
        || std::fs::rename(&old, slot.disk()).is_err()
    {
        let _ = std::fs::remove_file(&old);
    }
}

/// Deletes the stores other than `leased` that no run holds and none used for
/// [`KEEP_DAYS`]. Store 0 is kept: it's the one every run uses first.
fn remove_unused_stores(root: &Path, leased: usize) {
    let unused = Duration::from_secs(KEEP_DAYS * 86_400);
    for slot in (1..STORE_SLOTS).filter(|&slot| slot != leased) {
        let dir = root.join(format!("slot-{slot}"));
        let disk = dir.join("storage.vhdx");
        let Ok(modified) = std::fs::metadata(&disk).and_then(|m| m.modified()) else { continue };
        if modified.elapsed().is_ok_and(|age| age > unused) {
            if let Ok(Some(store)) = Store::try_slot(root, slot) {
                store.clear();
            }
        }
    }
}

/// Deletes the store MXC uses when it isn't given one, which agent-dev-container used
/// before it had its own, once. While a session holds it, that's retried next run.
fn remove_old_store() {
    let marker = data_dir().join("old-mxc-store-removed");
    if marker.exists() {
        return;
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_definition_on_a_network_path_is_not_checked_but_expires() {
        // Missing, as a check would find, but given as a `\\` path.
        let missing = std::env::temp_dir().join("agent-dev-container-no-such-file.json");
        let config = PathBuf::from(format!(r"\\?\{}", missing.display()));
        assert!(!may_exist(&missing));
        assert!(may_exist(&config));

        let mut index = Index::default();
        index.record(&config, "agent-dev-container:1", None, None, 0);
        assert!(index.retain(KEEP_DAYS * 86_400, may_exist).keeps("agent-dev-container:1"));
        assert!(!index.retain(KEEP_DAYS * 86_400 + 1, may_exist).keeps("agent-dev-container:1"));
    }

    /// Only a definition known to be deleted is dropped, not one that can't be reached now.
    #[cfg(windows)]
    #[test]
    fn cleanup_keeps_definitions_it_cannot_reach() {
        const DATA: &str = "AGENT_DEV_CONTAINER_TEST_DATA";
        // Runs in a child process with its own `LOCALAPPDATA`, away from the user's index.
        let Some(data) = std::env::var_os(DATA).map(PathBuf::from) else {
            let data = std::env::temp_dir().join(format!("agent-dev-container-test-{}", Rebuilt::now(None).stamp));
            std::fs::create_dir_all(&data).unwrap();
            let output = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "images::tests::cleanup_keeps_definitions_it_cannot_reach", "--nocapture"])
                .env(DATA, &data)
                .env("LOCALAPPDATA", &data)
                .output();
            let _ = std::fs::remove_dir_all(&data);
            let output = output.unwrap();
            assert!(
                output.status.success(),
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        };
        assert!(images_dir().starts_with(&data));

        let present = data.join("devcontainer.json");
        std::fs::write(&present, "{}").unwrap();
        // `ERROR_PATH_NOT_FOUND`: no drive has the letter.
        let missing_drive = ('D'..='Z')
            .rev()
            .map(|letter| PathBuf::from(format!(r"{letter}:\")))
            .find(|root| std::fs::metadata(root).is_err_and(|e| e.raw_os_error() == Some(3)))
            .expect("an unused drive letter");
        let definitions = [
            ("present", present.clone(), true),
            ("deleted", data.join("deleted.json"), false),
            ("missing-drive", missing_drive.join(r"app\devcontainer.json"), true),
            ("missing-distro", r"\\wsl.localhost\agent-dev-container-no-such-distro\devcontainer.json".into(), true),
            ("missing-server", r"\\agent-dev-container-no-such-host.invalid\share\devcontainer.json".into(), true),
        ];
        let mut index = Index::default();
        for (name, config, _) in &definitions {
            index.record(config, &format!("{IMAGE_NAME}:{name}"), None, None, now());
        }
        std::fs::create_dir_all(images_dir()).unwrap();
        std::fs::write(images_dir().join("index.json"), serde_json::to_string(&index).unwrap()).unwrap();

        let kept = |retained: &Retained| {
            let kept = definitions.iter().filter(|(name, ..)| retained.keeps(&format!("{IMAGE_NAME}:{name}")));
            kept.map(|(name, ..)| *name).collect::<Vec<_>>()
        };
        let expected: Vec<_> = definitions.iter().filter(|(.., keep)| *keep).map(|(name, ..)| *name).collect();
        let in_background = kept(&retained());
        let at_start = kept(&record(&present, &format!("{IMAGE_NAME}:present"), None, None).unwrap());
        assert_eq!((in_background, at_start), (expected.clone(), expected));
    }
}
