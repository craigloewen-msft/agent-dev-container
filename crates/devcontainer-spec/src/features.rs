use crate::config::{DevContainerConfig, Mount};
use crate::lifecycle::{LifecycleCommand, LifecycleStage};
use crate::{Error, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// `devcontainer-feature.json`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct FeatureMetadata {
    pub id: String,
    pub version: Option<String>,
    pub name: Option<String>,
    pub options: BTreeMap<String, FeatureOption>,
    /// Set as `ENV` in the image, after the Feature is installed.
    pub container_env: BTreeMap<String, String>,
    pub installs_after: Vec<String>,
    pub depends_on: BTreeMap<String, Value>,
    pub mounts: Vec<Mount>,
    pub privileged: Option<bool>,
    pub cap_add: Vec<String>,
    pub security_opt: Vec<String>,
    pub init: Option<bool>,
    pub entrypoint: Option<String>,
    pub on_create_command: Option<LifecycleCommand>,
    pub update_content_command: Option<LifecycleCommand>,
    pub post_create_command: Option<LifecycleCommand>,
    pub post_start_command: Option<LifecycleCommand>,
    pub post_attach_command: Option<LifecycleCommand>,
    pub customizations: BTreeMap<String, Value>,
    #[serde(flatten)]
    pub other: BTreeMap<String, Value>,
}

impl FeatureMetadata {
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

    /// The options `request` gives that the Feature doesn't have, so [`Feature::load`] ignores
    /// them. Names are case-sensitive.
    pub fn unknown_options(&self, request: &FeatureRequest) -> Vec<String> {
        request.options.keys().filter(|name| !self.options.contains_key(*name)).cloned().collect()
    }

    /// The container settings it asks for that a container engine may not offer:
    /// `mounts`, `privileged`, `capAdd`, `securityOpt`, `init`, `entrypoint`.
    pub fn container_settings(&self) -> Vec<&'static str> {
        let mut out = Vec::new();
        if !self.mounts.is_empty() {
            out.push("mounts");
        }
        if self.privileged == Some(true) {
            out.push("privileged");
        }
        if !self.cap_add.is_empty() {
            out.push("capAdd");
        }
        if !self.security_opt.is_empty() {
            out.push("securityOpt");
        }
        if self.init == Some(true) {
            out.push("init");
        }
        if self.entrypoint.is_some() {
            out.push("entrypoint");
        }
        out
    }
}

/// An entry of a Feature's `options`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct FeatureOption {
    #[serde(rename = "type")]
    pub kind: Option<String>,
    pub default: Option<Value>,
    pub description: Option<String>,
    #[serde(flatten)]
    pub other: BTreeMap<String, Value>,
}

/// Where a Feature comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FeatureSource {
    /// An OCI registry, e.g. `ghcr.io/devcontainers/features/node:1`.
    Oci(OciReference),
    /// A folder relative to the definition's folder, e.g. `./my-feature`.
    Local(PathBuf),
    /// A `.tgz` URL.
    Tarball(String),
    /// A deprecated short id, e.g. `node`.
    Legacy(String),
}

impl FeatureSource {
    /// What kind of reference `reference` is.
    pub fn parse(reference: &str) -> Result<Self> {
        if reference.starts_with("./") || reference.starts_with(".\\") || reference.starts_with("../") {
            Ok(Self::Local(PathBuf::from(reference)))
        } else if reference.starts_with("http://") || reference.starts_with("https://") {
            Ok(Self::Tarball(reference.to_string()))
        } else if !reference.contains('/') {
            Ok(Self::Legacy(reference.to_string()))
        } else {
            OciReference::parse(reference).map(Self::Oci)
        }
    }
}

/// `registry/repository[:tag]` or `registry/repository@sha256:...`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OciReference {
    pub registry: String,
    pub repository: String,
    /// A tag (`latest` if not given) or a digest.
    pub version: String,
}

impl OciReference {
    pub fn parse(reference: &str) -> Result<Self> {
        let invalid = || Error::Invalid(format!("invalid feature reference {reference}"));
        let (registry, rest) = reference.split_once('/').ok_or_else(invalid)?;
        let (repository, version) = match rest.split_once('@') {
            Some((repo, digest)) => (repo, digest),
            None => {
                let name_start = rest.rfind('/').map_or(0, |i| i + 1);
                match rest[name_start..].find(':') {
                    Some(i) => (&rest[..name_start + i], &rest[name_start + i + 1..]),
                    None => (rest, "latest"),
                }
            }
        };
        if registry.is_empty() || repository.is_empty() || version.is_empty() {
            return Err(invalid());
        }
        Ok(Self {
            registry: registry.to_ascii_lowercase(),
            repository: repository.to_ascii_lowercase(),
            version: version.to_string(),
        })
    }
}

impl std::fmt::Display for OciReference {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let separator = if self.version.contains(':') { '@' } else { ':' };
        write!(f, "{}/{}{separator}{}", self.registry, self.repository, self.version)
    }
}

/// A Feature the definition asks for.
#[derive(Debug, Clone, PartialEq)]
pub struct FeatureRequest {
    /// As written in the definition.
    pub reference: String,
    pub source: FeatureSource,
    /// The options given (a version string is the `version` option).
    pub options: BTreeMap<String, String>,
}

impl DevContainerConfig {
    /// The Features to install, in definition order; disabled ones (`false`) are left out.
    pub fn feature_requests(&self) -> Result<Vec<FeatureRequest>> {
        let mut out = Vec::new();
        for (reference, value) in &self.features {
            let options = match value {
                Value::Bool(false) => continue,
                Value::Object(map) => map.iter().map(|(k, v)| (k.clone(), option_string(v))).collect(),
                Value::String(version) => BTreeMap::from([("version".to_string(), version.clone())]),
                _ => BTreeMap::new(),
            };
            out.push(FeatureRequest {
                reference: reference.clone(),
                source: FeatureSource::parse(reference)?,
                options,
            });
        }
        Ok(out)
    }
}

/// A Feature ready to install: its files and its options as environment variables.
#[derive(Debug, Clone, PartialEq)]
pub struct Feature {
    /// As written in the definition.
    pub reference: String,
    /// Its folder (`install.sh`, `devcontainer-feature.json`, ...).
    pub dir: PathBuf,
    pub metadata: FeatureMetadata,
    /// The options for `install.sh`: what the definition gives, else the defaults.
    pub options: Vec<(String, String)>,
}

impl Feature {
    /// Reads the Feature in `dir` (fetched or local) for `request`.
    pub fn load(request: &FeatureRequest, dir: &Path) -> Result<Feature> {
        let path = dir.join("devcontainer-feature.json");
        let text = std::fs::read_to_string(&path).map_err(|e| Error::io(format!("reading {}", path.display()), e))?;
        let metadata: FeatureMetadata = crate::from_jsonc(&text).map_err(|e| {
            Error::Invalid(format!("feature {}: invalid devcontainer-feature.json: {e}", request.reference))
        })?;
        let options = metadata
            .options
            .iter()
            .filter_map(|(name, option)| {
                let value =
                    request.options.get(name).cloned().or_else(|| option.default.as_ref().map(option_string))?;
                Some((option_env_name(name), value))
            })
            .collect();
        Ok(Feature { reference: request.reference.clone(), dir: dir.to_path_buf(), metadata, options })
    }

    /// Its id ([`feature_id`] of its reference).
    pub fn id(&self) -> String {
        feature_id(&self.reference)
    }
}

/// A Feature reference without its version, lowercased: what `installsAfter`, `dependsOn`
/// and `overrideFeatureInstallOrder` match on.
pub fn feature_id(reference: &str) -> String {
    let reference = reference.split('@').next().unwrap_or(reference);
    let name_start = reference.rfind('/').map_or(0, |i| i + 1);
    let without_tag = match reference[name_start..].find(':') {
        Some(i) => &reference[..name_start + i],
        None => reference,
    };
    without_tag.trim_end_matches('/').to_ascii_lowercase()
}

/// The environment variable for option `name`, as the spec defines it.
pub fn option_env_name(name: &str) -> String {
    let word: String = name.chars().map(|c| if c.is_ascii_alphanumeric() || c == '_' { c } else { '_' }).collect();
    let trimmed = word.trim_start_matches(|c: char| c.is_ascii_digit() || c == '_');
    let word = if trimmed.len() == word.len() { word.clone() } else { format!("_{trimmed}") };
    word.to_ascii_uppercase()
}

fn option_string(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// `features` in install order: those in `overrides` (`overrideFeatureInstallOrder`)
/// first, then each after the ones it `installsAfter` or `dependsOn`, otherwise by
/// reference.
pub fn install_order(mut features: Vec<Feature>, overrides: &[String]) -> Vec<Feature> {
    let mut out = Vec::new();
    for id in overrides.iter().map(|o| feature_id(o)) {
        if let Some(i) = features.iter().position(|f| f.id() == id) {
            out.push(features.remove(i));
        }
    }
    features.sort_by(|a, b| a.reference.cmp(&b.reference));
    while !features.is_empty() {
        let pending: Vec<String> = features.iter().map(Feature::id).collect();
        let ready = features
            .iter()
            .position(|f| {
                let after = f.metadata.installs_after.iter().chain(f.metadata.depends_on.keys());
                after.map(|a| feature_id(a)).all(|a| !pending.contains(&a))
            })
            // A cycle: install the rest by reference.
            .unwrap_or(0);
        out.push(features.remove(ready));
    }
    out
}

/// The `dependsOn` entries of `features` that aren't among them or in `present` (ids of
/// Features provided some other way), as (Feature reference, dependency).
///
/// Installing dependencies automatically isn't implemented: add them to the definition.
pub fn missing_dependencies(features: &[Feature], present: &[String]) -> Vec<(String, String)> {
    let mut have: Vec<String> = features.iter().map(Feature::id).collect();
    have.extend(present.iter().map(|p| feature_id(p)));
    let mut out = Vec::new();
    for feature in features {
        for dependency in feature.metadata.depends_on.keys() {
            if !have.contains(&feature_id(dependency)) {
                out.push((feature.reference.clone(), dependency.clone()));
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The unknown options when a Feature with `options` is requested with `value`.
    fn unknown(options: &str, value: &str) -> Vec<String> {
        let metadata: FeatureMetadata =
            crate::from_jsonc(&format!(r#"{{"id": "tool", "options": {options}}}"#)).unwrap();
        let config: DevContainerConfig =
            crate::from_jsonc(&format!(r#"{{"features": {{"./tool": {value}}}}}"#)).unwrap();
        metadata.unknown_options(&config.feature_requests().unwrap()[0])
    }

    #[test]
    fn options_the_feature_lacks_are_unknown() {
        let options = r#"{"version": {"default": "latest"}, "nodeps": {"type": "boolean"}}"#;
        assert_eq!(unknown(options, r#"{"verison": "1", "Version": "1", "nodeps": true}"#), ["Version", "verison"]);
        assert!(unknown(options, r#"{"version": "1", "nodeps": true}"#).is_empty());
        assert!(unknown(options, "{}").is_empty());
    }

    #[test]
    fn a_version_string_is_unknown_without_a_version_option() {
        assert!(unknown(r#"{"version": {}}"#, r#""1""#).is_empty());
        assert_eq!(unknown("{}", r#""1""#), ["version"]);
    }
}
