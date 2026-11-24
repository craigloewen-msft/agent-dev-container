use crate::jsonc::strip_jsonc;
use crate::lifecycle::{LifecycleCommand, LifecycleStage};
use crate::variables::{substitute_value, Variables};
use crate::{Error, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Where a folder's definition can be, relative to it; the first that exists wins.
pub const CONFIG_LOCATIONS: [&str; 2] = [".devcontainer/devcontainer.json", ".devcontainer.json"];

/// Every top-level property the spec defines.
const SPEC_PROPERTIES: &[&str] = &[
    "$schema",
    "name",
    "image",
    "build",
    "dockerFile",
    "context",
    "dockerComposeFile",
    "service",
    "runServices",
    "workspaceFolder",
    "workspaceMount",
    "features",
    "overrideFeatureInstallOrder",
    "forwardPorts",
    "portsAttributes",
    "otherPortsAttributes",
    "appPort",
    "containerEnv",
    "remoteEnv",
    "containerUser",
    "remoteUser",
    "updateRemoteUserUID",
    "userEnvProbe",
    "overrideCommand",
    "shutdownAction",
    "init",
    "privileged",
    "capAdd",
    "securityOpt",
    "mounts",
    "runArgs",
    "customizations",
    "hostRequirements",
    "initializeCommand",
    "onCreateCommand",
    "updateContentCommand",
    "postCreateCommand",
    "postStartCommand",
    "postAttachCommand",
    "waitFor",
    "secrets",
];

/// Whether `name` is a top-level property of the spec (as opposed to a typo or an
/// extension).
pub fn is_spec_property(name: &str) -> bool {
    SPEC_PROPERTIES.contains(&name)
}

/// The definition in `folder`, if it has one (see [`CONFIG_LOCATIONS`]).
pub fn find_config(folder: &Path) -> Option<PathBuf> {
    CONFIG_LOCATIONS.iter().map(|rel| location(folder, rel)).find(|p| p.is_file())
}

/// Where a new definition for `folder` goes: `.devcontainer/devcontainer.json`.
pub fn default_config_path(folder: &Path) -> PathBuf {
    location(folder, CONFIG_LOCATIONS[0])
}

/// `folder` joined with `/`-separated `rel`, with the platform's separators.
fn location(folder: &Path, rel: &str) -> PathBuf {
    rel.split('/').fold(folder.to_path_buf(), |path, part| path.join(part))
}

/// The workspace folder for `start`: the nearest folder (`start` or above) with a
/// definition, else the root of the git repository `start` is in, else `start`.
pub fn find_workspace(start: &Path) -> PathBuf {
    let found = start.ancestors().find(|dir| find_config(dir).is_some());
    let found = found.or_else(|| start.ancestors().find(|dir| dir.join(".git").exists()));
    found.unwrap_or(start).to_path_buf()
}

/// Writes `contents` as `folder`'s definition at [`default_config_path`], unless it already
/// has one; returns the definition's path.
pub fn create_config(folder: &Path, contents: &str) -> Result<PathBuf> {
    if let Some(existing) = find_config(folder) {
        return Ok(existing);
    }
    let path = default_config_path(folder);
    let dir = path.parent().expect("the definition is in a folder");
    std::fs::create_dir_all(dir).map_err(|e| Error::io(format!("creating {}", dir.display()), e))?;
    std::fs::write(&path, contents).map_err(|e| Error::io(format!("writing {}", path.display()), e))?;
    Ok(path)
}

/// A `devcontainer.json` with its variables substituted.
///
/// The properties that need typed access are fields; the rest of the spec (Compose,
/// `runArgs`, ...) is kept in [`other`](Self::other), along with unknown properties.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct DevContainerConfig {
    pub name: Option<String>,
    pub image: Option<String>,
    pub build: Option<BuildOptions>,
    /// The older form of `build.dockerfile`.
    pub docker_file: Option<String>,
    /// The older form of `build.context`.
    pub context: Option<String>,
    /// Feature reference → options (an object, a version string, or `false` to disable).
    pub features: BTreeMap<String, Value>,
    pub override_feature_install_order: Vec<String>,
    pub container_env: BTreeMap<String, String>,
    /// `null` unsets a variable.
    pub remote_env: BTreeMap<String, Option<String>>,
    pub container_user: Option<String>,
    pub remote_user: Option<String>,
    pub workspace_folder: Option<String>,
    pub mounts: Vec<Mount>,
    /// Ports to forward: container ports (`3000`) or `"host:port"` strings.
    pub forward_ports: Vec<Value>,
    /// Ports to publish: a port, a `"host:container"` string, or a list of them.
    pub app_port: Option<Value>,
    pub initialize_command: Option<LifecycleCommand>,
    pub on_create_command: Option<LifecycleCommand>,
    pub update_content_command: Option<LifecycleCommand>,
    pub post_create_command: Option<LifecycleCommand>,
    pub post_start_command: Option<LifecycleCommand>,
    pub post_attach_command: Option<LifecycleCommand>,
    pub customizations: BTreeMap<String, Value>,
    #[serde(flatten)]
    pub other: BTreeMap<String, Value>,
}

/// `build`: an image built from a Dockerfile.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct BuildOptions {
    pub dockerfile: Option<String>,
    pub context: Option<String>,
    pub args: BTreeMap<String, String>,
    pub target: Option<String>,
    #[serde(flatten)]
    pub other: BTreeMap<String, Value>,
}

impl DevContainerConfig {
    /// Parses definition `text` (JSONC), substituting `variables`.
    pub fn parse(text: &str, variables: &Variables) -> Result<Self> {
        let mut value: Value = serde_json::from_str(&strip_jsonc(text)).map_err(|e| Error::Invalid(e.to_string()))?;
        substitute_value(&mut value, &|name| variables.get(name));
        serde_json::from_value(value).map_err(|e| Error::Invalid(e.to_string()))
    }

    /// Reads the definition at `path`, substituting `variables`.
    pub fn load(path: &Path, variables: &Variables) -> Result<Self> {
        let text = std::fs::read_to_string(path).map_err(|e| Error::io(format!("reading {}", path.display()), e))?;
        Self::parse(&text, variables).map_err(|e| Error::Invalid(format!("{}: {e}", path.display())))
    }

    /// The Dockerfile (relative to the definition's folder) and its build options, if the
    /// image is built from one.
    pub fn dockerfile(&self) -> Option<(&str, BuildOptions)> {
        match &self.build {
            Some(build @ BuildOptions { dockerfile: Some(file), .. }) => Some((file, build.clone())),
            _ => self.docker_file.as_deref().map(|file| {
                let build = BuildOptions { context: self.context.clone(), ..self.build.clone().unwrap_or_default() };
                (file, build)
            }),
        }
    }

    /// The command for lifecycle `stage`.
    pub fn lifecycle_command(&self, stage: LifecycleStage) -> Option<&LifecycleCommand> {
        match stage {
            LifecycleStage::OnCreate => self.on_create_command.as_ref(),
            LifecycleStage::UpdateContent => self.update_content_command.as_ref(),
            LifecycleStage::PostCreate => self.post_create_command.as_ref(),
            LifecycleStage::PostStart => self.post_start_command.as_ref(),
            LifecycleStage::PostAttach => self.post_attach_command.as_ref(),
        }
    }
}

/// A `mounts` entry, from `"type=bind,source=..,target=..[,readonly]"` or
/// `{ "type", "source", "target" }`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "Value", into = "Value")]
pub struct Mount {
    /// `bind`, `volume`, `tmpfs`, ... (`volume` when not set, as in Docker).
    pub kind: String,
    pub source: Option<String>,
    pub target: Option<String>,
    pub read_only: bool,
    /// The other options, e.g. `consistency`.
    pub options: BTreeMap<String, String>,
}

impl TryFrom<Value> for Mount {
    type Error = String;

    fn try_from(value: Value) -> std::result::Result<Self, String> {
        let mut fields = BTreeMap::new();
        match &value {
            Value::String(s) => {
                for part in s.split(',').map(str::trim).filter(|p| !p.is_empty()) {
                    let (key, value) = part.split_once('=').unwrap_or((part, "true"));
                    fields.insert(key.trim().to_ascii_lowercase(), value.trim().to_string());
                }
            }
            Value::Object(map) => {
                for (key, value) in map {
                    let value = match value {
                        Value::String(s) => s.clone(),
                        other => other.to_string(),
                    };
                    fields.insert(key.to_ascii_lowercase(), value);
                }
            }
            other => return Err(format!("invalid mount {other}")),
        }
        let mut take = |keys: &[&str]| keys.iter().filter_map(|k| fields.remove(*k)).next();
        let kind = take(&["type"]).unwrap_or_else(|| "volume".to_string());
        let source = take(&["source", "src"]);
        let target = take(&["target", "destination", "dst"]);
        let read_only = take(&["readonly", "ro"]).is_some_and(|v| v != "false" && v != "0");
        if target.is_none() {
            return Err(format!("mount {value} has no target"));
        }
        Ok(Mount { kind, source, target, read_only, options: fields })
    }
}

impl From<Mount> for Value {
    fn from(mount: Mount) -> Value {
        let mut parts = vec![format!("type={}", mount.kind)];
        parts.extend(mount.source.map(|s| format!("source={s}")));
        parts.extend(mount.target.map(|t| format!("target={t}")));
        if mount.read_only {
            parts.push("readonly".into());
        }
        parts.extend(mount.options.into_iter().map(|(k, v)| format!("{k}={v}")));
        Value::String(parts.join(","))
    }
}
