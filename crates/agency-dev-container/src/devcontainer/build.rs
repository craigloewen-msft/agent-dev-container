//! Building a dev container's image with `wslc build`, and caching it as a tar for MXC.
//!
//! The base is the definition's `image` (pulled when missing) or its Dockerfile (built and
//! tagged by the Dockerfile's content). The features are then installed on top of it with
//! the build [`devcontainer_spec::write_features_build`] generates, ending with
//! `USER <remoteUser>`. The result is tagged by the content of that build (base image id,
//! generated Dockerfile and feature files), saved to `%LOCALAPPDATA%\agency-dev-container\images\<id>.tar`
//! for MXC to import, and reused until any of that changes. A tag is never reused for
//! different content, because MXC never re-imports a tag it already has.

use super::config::Config;
use super::Messages;
use crate::progress::{file_size, Bar};
use crate::{Error, Result};
use devcontainer_spec::{Feature, FeatureSource, ImageMetadata, Merged, OciReference};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// A built image.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Image {
    pub tag: String,
    #[serde(skip)]
    pub tar: PathBuf,
    /// The image's `ENV`.
    pub env: Vec<(String, String)>,
    /// The user it runs as (`remoteUser`).
    pub user: String,
    /// The definition merged with the base image's metadata and the features.
    #[serde(skip)]
    pub merged: Merged,
}

/// The definition's features to install, in install order, fetched (or, with `refresh`,
/// fetched again) as needed.
pub(crate) fn features(config: &Config, refresh: bool, messages: &Messages) -> Result<Vec<Feature>> {
    let mut features = Vec::new();
    for request in config.spec.feature_requests()? {
        let dir = match &request.source {
            FeatureSource::Local(dir) => config.dir().join(dir),
            FeatureSource::Oci(reference) => fetch(reference, &request.reference, refresh, messages)?,
            FeatureSource::Tarball(_) => {
                messages.warn(&format!("Skipping feature {}: tarball URLs are not supported", request.reference));
                continue;
            }
            FeatureSource::Legacy(_) => {
                messages.warn(&format!("Skipping feature {}: short feature ids are not supported", request.reference));
                continue;
            }
        };
        let feature = Feature::load(&request, &dir)?;
        let ignored = feature.metadata.container_settings();
        if !ignored.is_empty() {
            messages.warn(&format!(
                "Feature {} asks for {}, which MXC doesn't offer, so parts of it may not work",
                request.reference,
                ignored.join(", ")
            ));
        }
        features.push(feature);
    }
    for (feature, dependency) in devcontainer_spec::missing_dependencies(&features, &[]) {
        messages.warn(&format!("Feature {feature} depends on {dependency}, which isn't in the definition; add it to features"));
    }
    Ok(devcontainer_spec::install_order(features, &config.spec.override_feature_install_order))
}

/// The folder feature `reference` is cached in (`%LOCALAPPDATA%\agency-dev-container\features`),
/// fetching it first if it isn't cached yet or `refresh` is set.
fn fetch(reference: &OciReference, written: &str, refresh: bool, messages: &Messages) -> Result<PathBuf> {
    let safe: String =
        written.chars().map(|c| if c.is_ascii_alphanumeric() || "-_.".contains(c) { c } else { '_' }).collect();
    let dir = super::data_dir().join("features").join(safe);
    if dir.join("devcontainer-feature.json").is_file() && !refresh {
        messages.info(&format!("Using cached feature {written}"));
        return Ok(dir);
    }
    messages.info(&format!("Downloading feature {written} from {}", reference.registry));
    let agent = http_agent(Duration::from_secs(300));
    devcontainer_spec::oci::fetch_feature(&agent, reference, &dir)?;
    Ok(dir)
}

/// An HTTP client using the Windows certificate store, so it works behind TLS-inspecting
/// proxies, and `HTTPS_PROXY`/`ALL_PROXY`.
fn http_agent(timeout: Duration) -> ureq::Agent {
    let tls = ureq::tls::TlsConfig::builder()
        .provider(ureq::tls::TlsProvider::NativeTls)
        .root_certs(ureq::tls::RootCerts::PlatformVerifier)
        .build();
    let config = ureq::Agent::config_builder()
        .tls_config(tls)
        .timeout_connect(Some(Duration::from_secs(15)))
        .timeout_global(Some(timeout))
        .build();
    ureq::Agent::new_with_config(config)
}

/// Builds (or reuses) the image of `config` with `features` installed, tagged
/// `<image_name>:<id>`. With `rebuild`, the base image is pulled or built again first.
pub(crate) fn image(
    config: &Config,
    features: &[Feature],
    image_name: &str,
    rebuild: bool,
    messages: &Messages,
) -> Result<Image> {
    let base = base_image(config, image_name, rebuild, messages)?;
    let base_info = inspect(&base)?;
    let merged = devcontainer_spec::merge(&base_info.metadata, features, &config.spec);
    let users = merged.users(base_info.user.as_deref().unwrap_or_default());

    let context = super::data_dir().join("builds").join(format!("{}-{}", std::process::id(), unique()));
    let _cleanup = RemoveOnDrop(context.clone());
    let dockerfile = devcontainer_spec::write_features_build(&context, &base, features, &users)?;

    let mut hash = Sha256::new();
    hash.update(base_info.id.as_bytes());
    hash_dir(&mut hash, &context, &context)?;
    let id: String = hash.finalize().iter().take(6).map(|b| format!("{b:02x}")).collect();
    let tag = format!("{image_name}:{id}");
    let images = super::data_dir().join("images");
    let tar = images.join(format!("{id}.tar"));
    let sidecar = images.join(format!("{id}.json"));
    if tar.is_file() {
        if let Some(mut image) = std::fs::read_to_string(&sidecar)
            .ok()
            .and_then(|text| serde_json::from_str::<Image>(&text).ok())
            .filter(|image| image.tag == tag)
        {
            messages.info(&format!("Image {tag} is up to date"));
            image.tar = tar;
            image.merged = merged;
            return Ok(image);
        }
    }

    let with = if features.is_empty() { String::new() } else { format!(" with {} feature(s)", features.len()) };
    messages.info(&format!("Building image {tag} from {base}{with}"));
    let started = Instant::now();
    let mut build = wslc();
    build.args(["build", "-t", &tag, "-f"]).arg(&dockerfile).arg(&context);
    run(&mut build, "building the dev container image")?;
    let built = inspect(&tag)?;
    messages.success(&format!("Built image {tag} in {}", super::elapsed(started)));

    std::fs::create_dir_all(&images).map_err(|e| Error::io(format!("creating {}", images.display()), e))?;
    // Export under a unique name and rename, so a concurrent run never sees a partial tar.
    messages.info(&format!("Exporting image {tag} to {} for MXC", tar.display()));
    let started = Instant::now();
    let partial = images.join(format!("{id}.{}.partial", std::process::id()));
    let mut save = wslc();
    save.args(["save", "-o"]).arg(&partial).arg(&tag);
    let bar = {
        let partial = partial.clone();
        Bar::start(built.size, 0, move || file_size(&partial))
    };
    let saved = run(&mut save, "exporting the dev container image");
    drop(bar);
    if let Err(e) = saved {
        let _ = std::fs::remove_file(&partial);
        return Err(e);
    }
    if let Err(e) = std::fs::rename(&partial, &tar) {
        let _ = std::fs::remove_file(&partial);
        if !tar.is_file() {
            return Err(Error::io(format!("saving {}", tar.display()), e));
        }
    }
    let image = Image { tag, tar, env: built.env, user: users.remote, merged };
    let text = serde_json::to_string_pretty(&image).expect("images serialize");
    std::fs::write(&sidecar, text).map_err(|e| Error::io(format!("writing {}", sidecar.display()), e))?;
    let bytes = file_size(&image.tar);
    messages.success(&format!(
        "Exported image {} ({}) in {}",
        image.tag,
        crate::agents::size(bytes),
        super::elapsed(started)
    ));
    Ok(image)
}

/// The base image reference: the definition's `image` (pulled when it's missing or on
/// `rebuild`), or its Dockerfile built as `<image_name>-base:<content id>`.
fn base_image(config: &Config, image_name: &str, rebuild: bool, messages: &Messages) -> Result<String> {
    let Some((dockerfile, build)) = config.spec.dockerfile() else {
        let image = config.spec.image.clone().expect("a definition has an image or a Dockerfile");
        check_registry_policy(&[image.as_str()], config.path(), messages)?;
        if rebuild || inspect(&image).is_err() {
            messages.info(&format!("Pulling base image {image}"));
            let started = Instant::now();
            let mut pull = wslc();
            pull.args(["pull", &image]);
            run(&mut pull, &format!("pulling {image}"))?;
            messages.success(&format!("Pulled base image {image} in {}", super::elapsed(started)));
        } else {
            messages.info(&format!("Using base image {image}"));
        }
        return Ok(image);
    };
    let dockerfile = config.dir().join(dockerfile);
    let context = config.dir().join(build.context.as_deref().unwrap_or("."));
    let text = std::fs::read_to_string(&dockerfile)
        .map_err(|e| Error::io(format!("reading Dockerfile {}", dockerfile.display()), e))?;
    check_registry_policy(&from_images(&text), &dockerfile, messages)?;
    let mut hash = Sha256::new();
    hash.update(&text);
    hash.update(format!("\0{:?}\0{:?}\0{}", build.args, build.target, context.display()).to_lowercase());
    let id: String = hash.finalize().iter().take(6).map(|b| format!("{b:02x}")).collect();
    let tag = format!("{image_name}-base:{id}");
    if !rebuild && inspect(&tag).is_ok() {
        messages.info(&format!("Base image {tag} is up to date with {}", dockerfile.display()));
        return Ok(tag);
    }
    messages.info(&format!("Building base image {tag} from {}", dockerfile.display()));
    let started = Instant::now();
    let mut cmd = wslc();
    cmd.args(["build", "-t", &tag, "-f"]).arg(&dockerfile);
    for (key, value) in &build.args {
        cmd.arg("--build-arg").arg(format!("{key}={value}"));
    }
    if let Some(target) = &build.target {
        cmd.args(["--target", target]);
    }
    cmd.arg(&context);
    run(&mut cmd, &format!("building {}", dockerfile.display()))?;
    messages.success(&format!("Built base image {tag} in {}", super::elapsed(started)));
    Ok(tag)
}

/// Checks `images` (named in `source`) against the administrator's MXC registry allowlist
/// (`HKLM\SOFTWARE\Policies\Mxc\WslcAllowedImageRegistries`). MXC enforces it only for the
/// images it pulls, and agency-dev-container gives MXC a built tar, so it's applied here to
/// the base images, whether or not they're cached.
fn check_registry_policy(images: &[&str], source: &Path, messages: &Messages) -> Result<()> {
    use mxc_sdk::wslc_common::registry_policy::{get_policy, RegistryPolicy};
    let policy = get_policy();
    let allowed = match &policy {
        RegistryPolicy::Unmanaged => return Ok(()),
        RegistryPolicy::Allowed(hosts) => hosts.clone(),
        RegistryPolicy::Unreadable => Vec::new(),
    };
    let Some(image) = images.iter().find(|image| !policy.permits(image)) else {
        for image in images {
            messages.info(&format!(
                "Image {image} is from {}, which your organization's MXC policy allows",
                registry_host(image)
            ));
        }
        return Ok(());
    };
    let host = registry_host(image);
    let mut message = format!(
        "your organization's MXC policy doesn't allow images from {host}, so this dev container can't start\n  \
         image:    {image} (in {})\n  ",
        source.display()
    );
    if allowed.is_empty() {
        message += "allowed:  none (HKLM\\SOFTWARE\\Policies\\Mxc\\WslcAllowedImageRegistries allows no registry or can't be read)\n  \
                    to fix:   ask your administrator to allow the registries your dev containers use";
    } else {
        message += &format!(
            "allowed:  {} (HKLM\\SOFTWARE\\Policies\\Mxc\\WslcAllowedImageRegistries)\n  \
             to fix:   use an image from an allowed registry",
            allowed.join(", ")
        );
        if allowed.iter().any(|h| h.eq_ignore_ascii_case("mcr.microsoft.com")) {
            message += ", e.g. mcr.microsoft.com/devcontainers/base:ubuntu plus features,";
        }
        message += &format!("\n            or ask your administrator to allow {host}");
    }
    Err(Error::DevContainer(message))
}

/// The registry `image` is pulled from: its first path segment when that names a host (has
/// a `.` or `:`, or is `localhost`), else Docker Hub. The same rule MXC's policy uses.
fn registry_host(image: &str) -> &str {
    match image.split_once('/') {
        Some((head, _)) if head.contains(['.', ':']) || head == "localhost" => head,
        _ => "docker.io",
    }
}

/// The images a Dockerfile's `FROM` lines start from, leaving out `scratch`, earlier
/// stages and references using build arguments (which aren't known here).
fn from_images(dockerfile: &str) -> Vec<&str> {
    let mut stages: Vec<&str> = Vec::new();
    let mut images = Vec::new();
    for line in dockerfile.lines() {
        let mut words = line.split_whitespace();
        if !words.next().is_some_and(|w| w.eq_ignore_ascii_case("FROM")) {
            continue;
        }
        let mut words = words.skip_while(|w| w.starts_with("--"));
        let Some(image) = words.next() else { continue };
        if !image.eq_ignore_ascii_case("scratch")
            && !image.contains('$')
            && !stages.iter().any(|s| s.eq_ignore_ascii_case(image))
        {
            images.push(image);
        }
        if words.next().is_some_and(|w| w.eq_ignore_ascii_case("AS")) {
            stages.extend(words.next());
        }
    }
    images
}

#[derive(Debug, Default)]
struct Inspected {
    id: String,
    user: Option<String>,
    env: Vec<(String, String)>,
    metadata: Vec<ImageMetadata>,
    /// About the size of its `wslc save` tar.
    size: u64,
}

/// `wslc image inspect`: the image's id, user, environment and dev container metadata
/// (an invalid metadata label is ignored).
fn inspect(image: &str) -> Result<Inspected> {
    let output = wslc()
        .args(["image", "inspect", image])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .map_err(wslc_missing)?;
    let failed = || Error::DevContainer(format!("image {image} not found: {}", String::from_utf8_lossy(&output.stderr).trim()));
    if !output.status.success() {
        return Err(failed());
    }
    let info: serde_json::Value = serde_json::from_slice(&output.stdout).map_err(|_| failed())?;
    let info = &info[0];
    let env = info["Config"]["Env"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|e| e.as_str()?.split_once('=').map(|(k, v)| (k.to_string(), v.to_string())))
        .collect();
    let metadata = info["Config"]["Labels"][ImageMetadata::LABEL]
        .as_str()
        .and_then(|label| ImageMetadata::parse_label(label).ok())
        .unwrap_or_default();
    Ok(Inspected {
        id: info["Id"].as_str().ok_or_else(failed)?.to_string(),
        user: info["Config"]["User"].as_str().map(str::to_string),
        env,
        metadata,
        size: info["Size"].as_u64().unwrap_or_default(),
    })
}

fn wslc() -> Command {
    let mut cmd = Command::new("wslc");
    if let Some(session) = std::env::var("WSLC_SESSION").ok().filter(|s| !s.is_empty()) {
        cmd.args(["--session", &session]);
    }
    // Keep stdout for the agent's own output (e.g. `claude -p`); progress goes to stderr.
    cmd.stdout(std::io::stderr());
    cmd
}

fn wslc_missing(e: std::io::Error) -> Error {
    Error::io("running wslc.exe (install WSL 3.0.5 or later: wsl --update)", e)
}

fn run(cmd: &mut Command, what: &str) -> Result<()> {
    let status = cmd.status().map_err(wslc_missing)?;
    if status.success() {
        Ok(())
    } else {
        Err(Error::DevContainer(format!("{what} failed ({status}); see the wslc output above")))
    }
}

/// Hashes the files under `dir` (paths relative to `root`, and contents), in name order.
fn hash_dir(hash: &mut Sha256, root: &Path, dir: &Path) -> Result<()> {
    let mut entries: Vec<_> = std::fs::read_dir(dir)
        .map_err(|e| Error::io(format!("reading {}", dir.display()), e))?
        .flatten()
        .collect();
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let path = entry.path();
        if entry.file_type().is_ok_and(|t| t.is_dir()) {
            hash_dir(hash, root, &path)?;
        } else {
            let rel = path.strip_prefix(root).unwrap_or(&path).to_string_lossy().replace('\\', "/");
            let bytes = std::fs::read(&path).map_err(|e| Error::io(format!("reading {}", path.display()), e))?;
            hash.update(format!("{rel}\0{}\0", bytes.len()));
            hash.update(&bytes);
        }
    }
    Ok(())
}

fn unique() -> u128 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos())
}

struct RemoveOnDrop(PathBuf);

impl Drop for RemoveOnDrop {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registry_host_follows_mxc() {
        assert_eq!(registry_host("mcr.microsoft.com/devcontainers/base:ubuntu"), "mcr.microsoft.com");
        assert_eq!(registry_host("localhost:5000/app"), "localhost:5000");
        assert_eq!(registry_host("rust:1-bookworm"), "docker.io");
        assert_eq!(registry_host("library/rust"), "docker.io");
    }

    #[test]
    fn from_images_skips_stages_scratch_and_args() {
        let dockerfile = "ARG BASE=x\nFROM --platform=linux/amd64 rust:1 AS build\nRUN cargo build\n\
                          from build as test\nFROM ${BASE}\nFROM scratch\nFROM mcr.microsoft.com/devcontainers/base:ubuntu\n";
        assert_eq!(from_images(dockerfile), ["rust:1", "mcr.microsoft.com/devcontainers/base:ubuntu"]);
    }
}
