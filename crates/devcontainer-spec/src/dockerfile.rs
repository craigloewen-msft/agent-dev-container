use crate::features::Feature;
use crate::lifecycle::shell_quote;
use crate::merge::Users;
use crate::{Error, Result};
use std::path::{Path, PathBuf};

/// Where Features are copied to in the image while they're installed (then removed).
pub const FEATURES_DIR: &str = "/tmp/dev-container-features";

/// Writes a build context installing `features` on image `base` into folder `context`, and
/// returns its Dockerfile's path. Build it with `<engine> build -f <Dockerfile> <context>`.
///
/// As in the reference implementation:
/// - each Feature is a layer running its `install.sh` as root, with its options and the
///   `_CONTAINER_USER`/`_REMOTE_USER` (and `_HOME`) variables in the environment;
/// - each Feature's `containerEnv` is set as `ENV` after it.
///
/// The image ends with `USER <remote user>`, so engines without a per-process user (such
/// as WSLC) still run as the right one. The context's contents only depend on the inputs,
/// so it can be hashed to tag the image.
pub fn write_features_build(context: &Path, base: &str, features: &[Feature], users: &Users) -> Result<PathBuf> {
    let write = |path: PathBuf, text: &str| {
        std::fs::write(&path, text).map_err(|e| Error::io(format!("writing {}", path.display()), e))
    };
    let features_dir = context.join("features");
    std::fs::create_dir_all(&features_dir).map_err(|e| Error::io(format!("creating {}", features_dir.display()), e))?;
    let builtin = format!(
        "_CONTAINER_USER={}\n_REMOTE_USER={}\n\
         _CONTAINER_USER_HOME=\"$(awk -F: -v u=\"$_CONTAINER_USER\" '$1==u{{print $6}}' /etc/passwd)\"\n\
         _REMOTE_USER_HOME=\"$(awk -F: -v u=\"$_REMOTE_USER\" '$1==u{{print $6}}' /etc/passwd)\"\n\
         [ -n \"$_CONTAINER_USER_HOME\" ] || {{ [ \"$_CONTAINER_USER\" = root ] && _CONTAINER_USER_HOME=/root || _CONTAINER_USER_HOME=\"/home/$_CONTAINER_USER\"; }}\n\
         [ -n \"$_REMOTE_USER_HOME\" ] || {{ [ \"$_REMOTE_USER\" = root ] && _REMOTE_USER_HOME=/root || _REMOTE_USER_HOME=\"/home/$_REMOTE_USER\"; }}\n",
        shell_quote(&users.container),
        shell_quote(&users.remote)
    );
    write(features_dir.join("builtin.env"), &builtin)?;
    let mut dockerfile = format!("FROM {base}\nUSER root\nCOPY features/builtin.env {FEATURES_DIR}/builtin.env\n");
    for (i, feature) in features.iter().enumerate() {
        let dir = features_dir.join(i.to_string());
        copy_dir(&feature.dir, &dir)?;
        let options: String = feature.options.iter().map(|(k, v)| format!("{k}={}\n", shell_quote(v))).collect();
        write(dir.join("devcontainer-features.env"), &options)?;
        dockerfile += &format!(
            "\n# {reference}\nCOPY features/{i} {FEATURES_DIR}/{i}\n\
             RUN cd {FEATURES_DIR}/{i} && set -a && . ../builtin.env && . ./devcontainer-features.env && set +a \
             && chmod +x install.sh && ./install.sh\n",
            reference = feature.reference.replace(['\r', '\n'], " ")
        );
        for (key, value) in &feature.metadata.container_env {
            dockerfile += &format!("ENV {key}=\"{}\"\n", value.replace('\\', "\\\\").replace('"', "\\\""));
        }
    }
    dockerfile += &format!("\nRUN rm -rf {FEATURES_DIR}\nUSER {}\n", users.remote);
    let path = context.join("Dockerfile");
    write(path.clone(), &dockerfile)?;
    Ok(path)
}

fn copy_dir(from: &Path, to: &Path) -> Result<()> {
    std::fs::create_dir_all(to).map_err(|e| Error::io(format!("creating {}", to.display()), e))?;
    let entries = std::fs::read_dir(from).map_err(|e| Error::io(format!("reading {}", from.display()), e))?;
    for entry in entries {
        let entry = entry.map_err(|e| Error::io(format!("reading {}", from.display()), e))?;
        let (src, dst) = (entry.path(), to.join(entry.file_name()));
        if entry.file_type().is_ok_and(|t| t.is_dir()) {
            copy_dir(&src, &dst)?;
        } else {
            std::fs::copy(&src, &dst).map_err(|e| Error::io(format!("copying {}", src.display()), e))?;
        }
    }
    Ok(())
}
