use crate::config::DevContainerConfig;
use crate::features::Feature;
use crate::lifecycle::{LifecycleCommand, LifecycleStage};
use crate::variables::substitute;
use crate::{Error, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

/// An entry of an image's `devcontainer.metadata` label: the settings dev container images
/// (e.g. `mcr.microsoft.com/devcontainers/*`) bring along, such as `remoteUser`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ImageMetadata {
    pub id: Option<String>,
    pub container_user: Option<String>,
    pub remote_user: Option<String>,
    pub container_env: BTreeMap<String, String>,
    pub remote_env: BTreeMap<String, Option<String>>,
    pub on_create_command: Option<LifecycleCommand>,
    pub update_content_command: Option<LifecycleCommand>,
    pub post_create_command: Option<LifecycleCommand>,
    pub post_start_command: Option<LifecycleCommand>,
    pub post_attach_command: Option<LifecycleCommand>,
    #[serde(flatten)]
    pub other: BTreeMap<String, Value>,
}

impl ImageMetadata {
    /// The image label holding the metadata.
    pub const LABEL: &'static str = "devcontainer.metadata";

    /// Parses the label's value: a JSON array of entries (or a single entry).
    pub fn parse_label(label: &str) -> Result<Vec<ImageMetadata>> {
        let invalid = |e: serde_json::Error| Error::Invalid(format!("invalid {} label: {e}", Self::LABEL));
        match serde_json::from_str(label).map_err(invalid)? {
            Value::Array(entries) => entries.into_iter().map(|e| serde_json::from_value(e).map_err(invalid)).collect(),
            entry => Ok(vec![serde_json::from_value(entry).map_err(invalid)?]),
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

/// The users a dev container runs as.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Users {
    /// Runs the container (and installs the Features' `_CONTAINER_USER`).
    pub container: String,
    /// Runs the lifecycle commands and the tools people use in it.
    pub remote: String,
}

/// A definition merged with its image's metadata and its Features, as the spec merges them.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Merged {
    pub container_user: Option<String>,
    pub remote_user: Option<String>,
    pub container_env: Vec<(String, String)>,
    /// `None` unsets a variable.
    pub remote_env: Vec<(String, Option<String>)>,
    commands: [Vec<LifecycleCommand>; 5],
}

/// The environment of a dev container's processes.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Environment {
    /// The image's `ENV`, without what `remoteEnv` unsets.
    pub image: Vec<(String, String)>,
    /// `containerEnv` and `remoteEnv`, on top of [`image`](Self::image).
    pub env: Vec<(String, String)>,
}

/// Merges, in order (later wins): the image's metadata entries, the Features being
/// installed, and the definition. Users and variables are overridden; lifecycle commands
/// accumulate.
pub fn merge(image: &[ImageMetadata], features: &[Feature], config: &DevContainerConfig) -> Merged {
    let mut merged = Merged::default();
    for entry in image {
        set_opt(&mut merged.container_user, &entry.container_user);
        set_opt(&mut merged.remote_user, &entry.remote_user);
        entry.container_env.iter().for_each(|(k, v)| set(&mut merged.container_env, k, v.clone()));
        entry.remote_env.iter().for_each(|(k, v)| set(&mut merged.remote_env, k, v.clone()));
        merged.add_commands(|stage| entry.lifecycle_command(stage));
    }
    for feature in features {
        merged.add_commands(|stage| feature.metadata.lifecycle_command(stage));
    }
    set_opt(&mut merged.container_user, &config.container_user);
    set_opt(&mut merged.remote_user, &config.remote_user);
    config.container_env.iter().for_each(|(k, v)| set(&mut merged.container_env, k, v.clone()));
    config.remote_env.iter().for_each(|(k, v)| set(&mut merged.remote_env, k, v.clone()));
    merged.add_commands(|stage| config.lifecycle_command(stage));
    merged
}

impl Merged {
    fn add_commands<'a>(&mut self, get: impl Fn(LifecycleStage) -> Option<&'a LifecycleCommand>) {
        for stage in LifecycleStage::ALL {
            self.commands[stage as usize].extend(get(stage).cloned());
        }
    }

    /// The users, given the user the image runs as (`root` if empty).
    pub fn users(&self, image_user: &str) -> Users {
        let image_user = if image_user.is_empty() { "root" } else { image_user };
        let container = self.container_user.clone().unwrap_or_else(|| image_user.to_string());
        let remote = self.remote_user.clone().unwrap_or_else(|| container.clone());
        Users { container, remote }
    }

    /// The commands of lifecycle `stage`, in the order they run.
    pub fn commands(&self, stage: LifecycleStage) -> &[LifecycleCommand] {
        &self.commands[stage as usize]
    }

    /// The environment for an image with environment `image_env`, with
    /// `${containerEnv:NAME[:default]}` resolved against the image's environment and
    /// `containerEnv`.
    pub fn environment(&self, image_env: &[(String, String)]) -> Environment {
        let mut known = image_env.to_vec();
        let resolve = |value: &str, known: &[(String, String)]| {
            substitute(value, &|name| {
                let rest = name.strip_prefix("containerEnv:")?;
                let (var, default) = rest.split_once(':').unwrap_or((rest, ""));
                Some(known.iter().find(|(k, _)| k == var).map_or(default.to_string(), |(_, v)| v.clone()))
            })
        };
        let mut out = Environment { image: image_env.to_vec(), env: Vec::new() };
        for (key, value) in &self.container_env {
            let value = resolve(value, &known);
            set(&mut known, key, value.clone());
            set(&mut out.env, key, value);
        }
        for (key, value) in &self.remote_env {
            match value {
                Some(value) => {
                    let value = resolve(value, &known);
                    set(&mut out.env, key, value);
                }
                None => {
                    out.env.retain(|(k, _)| k != key);
                    out.image.retain(|(k, _)| k != key);
                }
            }
        }
        out
    }
}

fn set<V>(list: &mut Vec<(String, V)>, key: &str, value: V) {
    list.retain(|(k, _)| k != key);
    list.push((key.to_string(), value));
}

fn set_opt(target: &mut Option<String>, value: &Option<String>) {
    if value.is_some() {
        target.clone_from(value);
    }
}
