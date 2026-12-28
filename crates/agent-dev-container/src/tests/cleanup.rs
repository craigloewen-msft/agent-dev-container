//! Host files: cleanup deletes only what agent-dev-container made and nothing uses anymore.

use super::{scratch, write};
use crate::devcontainer::{data_dir, remove_interrupted_builds, Messages};
use crate::{images, shim};
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Held by each test here: cleanup goes through the whole data folder, so they'd delete each
/// other's files.
static DATA_DIR: Mutex<()> = Mutex::new(());

fn days_ago(days: u64) -> SystemTime {
    SystemTime::now() - Duration::from_secs(days * 86_400)
}

/// Creates file `path`, or a folder if it ends in `\`, last modified `days` ago.
fn create(path: &Path, days: u64) {
    const FILE_WRITE_ATTRIBUTES: u32 = 0x100;
    /// Opens folders too.
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    if path.to_string_lossy().ends_with('\\') {
        std::fs::create_dir_all(path).unwrap();
    } else {
        write(path, "");
    }
    let mut options = std::fs::OpenOptions::new();
    options.access_mode(FILE_WRITE_ATTRIBUTES).custom_flags(FILE_FLAG_BACKUP_SEMANTICS);
    options.open(path).unwrap().set_modified(days_ago(days)).unwrap();
}

/// A definition's image is kept unless the definition is known to be deleted or wasn't used for
/// a month: one that can't be reached now may be back later.
#[test]
fn images_of_definitions_that_may_be_used_again_are_kept() {
    let root = scratch("images");
    let _lock = DATA_DIR.lock();
    let present = root.join("devcontainer.json");
    write(&present, "{}");
    // No drive has the letter, so nothing on it is found (`ERROR_PATH_NOT_FOUND`).
    let missing_drive = ('D'..='Z')
        .rev()
        .map(|letter| PathBuf::from(format!(r"{letter}:\")))
        .find(|drive| std::fs::metadata(drive).is_err_and(|e| e.raw_os_error() == Some(3)))
        .expect("an unused drive letter");
    let missing_distro = PathBuf::from(r"\\wsl.localhost\agent-dev-container-no-such-distro\devcontainer.json");
    let rows = [
        ("present", present.clone(), 0, true),
        ("deleted", root.join("deleted.json"), 0, false),
        ("missing-drive", missing_drive.join(r"app\devcontainer.json"), 29, true),
        ("missing-distro", missing_distro.clone(), 29, true),
        ("unused", missing_distro.with_file_name("unused.json"), 31, false),
    ];
    let folder = data_dir().join("images");
    let tar = |name: &str| folder.join(format!("{name}.tar"));
    let mut definitions = serde_json::Map::new();
    for (name, config, days, _) in &rows {
        create(&tar(name), 2);
        let used = days_ago(*days).duration_since(UNIX_EPOCH).unwrap().as_secs();
        definitions.insert(
            config.to_string_lossy().to_lowercase(),
            serde_json::json!({ "config": config, "tag": format!("agent-dev-container:{name}"), "lastUsed": used }),
        );
    }
    write(folder.join("index.json"), &serde_json::json!({ "definitions": definitions }).to_string());

    // As when a run starts, and in the background while it runs.
    let at_start = images::record(&present, "agent-dev-container:present", None, None).unwrap();
    for retained in [at_start, images::retained()] {
        images::prune_tars(&retained, &Messages::new(|_| {}));
        for (name, _, _, kept) in &rows {
            assert_eq!(tar(name).exists(), *kept, "{name}");
        }
    }
}

#[test]
fn only_our_own_leftovers_are_deleted() {
    scratch("leftovers");
    let _lock = DATA_DIR.lock();
    #[rustfmt::skip]
    let rows = [
        ("an interrupted build",            r"builds\old\",                                2,   false),
        ("one that may still be running",   r"builds\new\",                                0,   true),
        ("an old version's shim",           r"pty-shim\agent-dev-container-pty-shim-old",  31,  false),
        ("one used lately",                 r"pty-shim\agent-dev-container-pty-shim-used", 29,  true),
        ("a file that isn't a shim",        r"pty-shim\notes.txt",                         365, true),
        ("an interrupted image export",     r"images\old.partial",                         2,   false),
        ("an image that isn't recorded yet", r"images\new.tar",                            0,   true),
        ("a file that isn't an image",      r"images\notes.txt",                           365, true),
        ("an image store nobody uses",      r"store\slot-9\storage.vhdx",                  31,  false),
        ("one used lately",                 r"store\slot-8\storage.vhdx",                  29,  true),
    ];
    for (_, path, days, _) in rows {
        create(&data_dir().join(path), days);
    }
    remove_interrupted_builds();
    shim::remove_old();
    images::prune_tars(&images::retained(), &Messages::new(|_| {}));
    drop(images::Store::lease(None, &[]).unwrap());
    for (what, path, _, kept) in rows {
        assert_eq!(data_dir().join(path).exists(), kept, "{what}: {path}");
    }
}
