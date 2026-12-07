use serde_json::Value;
use sha2::{Digest, Sha256};
use std::path::Path;

/// The variables a definition can use: `${localWorkspaceFolder}`,
/// `${localWorkspaceFolderBasename}`, `${containerWorkspaceFolder}`,
/// `${containerWorkspaceFolderBasename}`, `${devcontainerId}` and `${localEnv:NAME[:default]}`
/// (or `${env:...}`). `${containerEnv:...}` is resolved later, by [`Merged::environment`].
///
/// [`Merged::environment`]: crate::Merged::environment
#[derive(Debug, Clone)]
pub struct Variables {
    local_workspace_folder: String,
    container_workspace_folder: String,
    devcontainer_id: String,
}

impl Variables {
    /// The variables of definition `config_file` for host folder `local_workspace_folder`,
    /// mounted at `container_workspace_folder` (the spec's default is
    /// [`default_container_workspace_folder`](Self::default_container_workspace_folder)).
    ///
    /// `${devcontainerId}` is a hash of the workspace and definition paths: stable for a
    /// workspace, but not the value other implementations derive from container labels.
    pub fn new(
        local_workspace_folder: &Path,
        container_workspace_folder: impl Into<String>,
        config_file: &Path,
    ) -> Self {
        let local = local_workspace_folder.to_string_lossy().into_owned();
        let digest =
            Sha256::digest(format!("{}\0{}", local.to_lowercase(), config_file.to_string_lossy().to_lowercase()));
        Self {
            local_workspace_folder: local,
            container_workspace_folder: container_workspace_folder.into(),
            devcontainer_id: digest.iter().take(16).map(|b| format!("{b:02x}")).collect(),
        }
    }

    /// `/workspaces/<folder name>`.
    pub fn default_container_workspace_folder(local_workspace_folder: &Path) -> String {
        format!("/workspaces/{}", basename(&local_workspace_folder.to_string_lossy()))
    }

    /// The value of variable `name` (what's between `${` and `}`), if it's one of these.
    pub fn get(&self, name: &str) -> Option<String> {
        match name {
            "localWorkspaceFolder" => Some(self.local_workspace_folder.clone()),
            "localWorkspaceFolderBasename" => Some(basename(&self.local_workspace_folder)),
            "containerWorkspaceFolder" => Some(self.container_workspace_folder.clone()),
            "containerWorkspaceFolderBasename" => Some(basename(&self.container_workspace_folder)),
            "devcontainerId" => Some(self.devcontainer_id.clone()),
            _ => {
                let rest = name.strip_prefix("localEnv:").or_else(|| name.strip_prefix("env:"))?;
                let (var, default) = rest.split_once(':').unwrap_or((rest, ""));
                Some(std::env::var(var).unwrap_or_else(|_| default.to_string()))
            }
        }
    }

    /// The container workspace folder.
    pub fn container_workspace_folder(&self) -> &str {
        &self.container_workspace_folder
    }

    /// `${devcontainerId}`.
    pub fn devcontainer_id(&self) -> &str {
        &self.devcontainer_id
    }
}

fn basename(path: &str) -> String {
    path.rsplit(['\\', '/']).find(|s| !s.is_empty()).unwrap_or_default().to_string()
}

/// Replaces each `${name}` in `s` that `lookup` knows; the others are kept as written.
pub fn substitute(s: &str, lookup: &dyn Fn(&str) -> Option<String>) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(start) = rest.find("${") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        let Some(end) = after.find('}') else {
            out.push_str(&rest[start..]);
            return out;
        };
        match lookup(&after[..end]) {
            Some(value) => out.push_str(&value),
            None => out.push_str(&rest[start..start + 2 + end + 1]),
        }
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    out
}

/// [`substitute`] in every string of `value`.
pub(crate) fn substitute_value(value: &mut Value, lookup: &dyn Fn(&str) -> Option<String>) {
    match value {
        Value::String(s) => *s = substitute(s, lookup),
        Value::Array(items) => items.iter_mut().for_each(|v| substitute_value(v, lookup)),
        Value::Object(map) => map.values_mut().for_each(|v| substitute_value(v, lookup)),
        _ => {}
    }
}
