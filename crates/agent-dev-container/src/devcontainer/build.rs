//! Building a dev container's image with `wslc build`, into the MXC store the run uses.
//!
//! The base is the definition's `image` (pulled when missing) or its Dockerfile (built and
//! tagged by the content of the Dockerfile and the files it uses). Builds get copies of the
//! approved files ([`super::inputs`]), never the user's folders. The features are then
//! installed on top of it with the build [`devcontainer_spec::write_features_build`] generates,
//! ending with `USER <remoteUser>`, plus a layer making sudo keep the proxy variables (see
//! [`keep_proxy_for_sudo`]). The result is tagged by the content of that build (base image id,
//! generated Dockerfile and feature files) and reused until any of that changes. A tag is
//! never reused for different content, because MXC never re-imports a tag it already has.
//!
//! What a feature or a Dockerfile installs can change without any of that changing (e.g. the
//! latest version of an agent), so each `--rebuild` has a stamp ([`Rebuilt`]) that's part of the
//! build: it makes a new tag, and no store has layers cached for it ([`add_stamp`],
//! [`BaseBuild::no_cache`]). Later runs build with the same stamp, so they use that image.
//!
//! The image is built straight into the run's MXC store, through a `wslc` session opened on
//! it ([`StoreSession`]), which lists it as having it ([`Store::has_image`]). A store that
//! doesn't exist yet can't be opened that way, so then it's built in `wslc`'s own store and
//! saved to `%LOCALAPPDATA%\agent-dev-container\images\<id>.tar`, which MXC imports.

use super::config::Config;
use super::inputs::Input;
use super::{BuildOptions, Messages};
use crate::images::{self, Rebuilt, Store};
use crate::progress::{file_size, Bar};
use crate::{Error, Result};
use devcontainer_spec::{Feature, FeatureSource, ImageMetadata, Merged, OciReference};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

/// A built image.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Image {
    pub tag: String,
    /// The image it's built on: the definition's `image`, or the one built from its Dockerfile.
    #[serde(skip)]
    pub base: String,
    /// Its tar for MXC to import, when it was built outside the run's store.
    #[serde(skip)]
    pub tar: Option<PathBuf>,
    /// The image's `ENV`.
    pub env: Vec<(String, String)>,
    /// The user it runs as (`remoteUser`).
    pub user: String,
    /// That user's `(uid, gid)`, looked up by [`owner`] when a definition has volumes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<(u32, u32)>,
    /// The definition merged with the base image's metadata and the features.
    #[serde(skip)]
    pub merged: Merged,
}

/// The definition's features to install, in install order, fetched (or, with `refresh`,
/// fetched again) as needed. The approved files of local ones are copied to folder `copies`.
pub(crate) fn features(config: &Config, refresh: bool, copies: &Path, messages: &Messages) -> Result<Vec<Feature>> {
    let mut features = Vec::new();
    for request in config.spec.feature_requests()? {
        let dir = match &request.source {
            FeatureSource::Local(dir) => {
                let written = &request.reference;
                let input = config
                    .input(Some(written))
                    .ok_or_else(|| Error::DevContainer(format!("the files of feature {written} aren't approved")))?;
                if !input.network && !input.files.iter().any(|f| f.path == "devcontainer-feature.json") {
                    let dir = config.dir().join(dir);
                    return Err(Error::DevContainer(format!(
                        "feature {written}: {} has no devcontainer-feature.json",
                        dir.display()
                    )));
                }
                input.for_build(copies.join(features.len().to_string()))?
            }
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
        let unknown = feature.metadata.unknown_options(&request);
        if !unknown.is_empty() {
            let known: Vec<&str> = feature.metadata.options.keys().map(String::as_str).collect();
            let has = if known.is_empty() {
                "it has no options".into()
            } else {
                format!("its options are {}", known.join(", "))
            };
            messages.warn(&format!(
                "Feature {} ignores unknown option(s) {}; {has}",
                request.reference,
                unknown.join(", ")
            ));
        }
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
        messages.warn(&format!(
            "Feature {feature} depends on {dependency}, which isn't in the definition; add it to features"
        ));
    }
    Ok(devcontainer_spec::install_order(features, &config.spec.override_feature_install_order))
}

/// The folder feature `reference` is cached in (`%LOCALAPPDATA%\agent-dev-container\features`),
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
/// `<image_name>:<id>`. With `rebuild`, the base image is pulled or built again first, and the
/// features are installed again.
///
/// It's built straight into `store` (the run's MXC store) when that exists, so MXC needs no
/// tar; otherwise (a new store, or one whose base image can't match `wslc`'s) it's built in
/// `wslc`'s own store and exported to a tar for MXC to import. Either way the base image is
/// in `wslc`'s store, which its id (part of the image's) is read from.
pub(crate) fn image(config: &Config, features: &[Feature], options: &BuildOptions) -> Result<Image> {
    let BuildOptions { image_name, rebuild, rebuilt, store, messages } = *options;
    let base = Base::of(config, image_name, rebuilt, messages)?;
    base.ensure(rebuild, None, messages)?;
    let base_info = inspect(base.tag(), None)?;
    let merged = devcontainer_spec::merge(&base_info.metadata, features, &config.spec);
    let users = merged.users(base_info.user.as_deref().unwrap_or_default());

    let folder = BuildFolder::new();
    let context = folder.path();
    let dockerfile = devcontainer_spec::write_features_build(context, base.tag(), features, &users)?;
    keep_proxy_for_sudo(&dockerfile, &users.remote)?;
    if let Some(rebuilt) = rebuilt {
        add_stamp(context, rebuilt)?;
    }

    let id = image_id(&base_info.id, context)?;
    let tag = format!("{image_name}:{id}");
    let images = images_dir();
    let tar = images.join(format!("{id}.tar"));
    let cached = std::fs::read_to_string(sidecar_path(&tag))
        .ok()
        .and_then(|text| serde_json::from_str::<Image>(&text).ok())
        .filter(|image| image.tag == tag);
    if let Some(mut image) = cached {
        if tar.is_file() || store.is_some_and(|s| s.has_image(&tag)) {
            messages.info(&format!("Image {tag} is up to date"));
            image.base = base.tag().to_string();
            image.tar = tar.is_file().then_some(tar);
            image.merged = merged;
            return Ok(image);
        }
    }

    let with = if features.is_empty() { String::new() } else { format!(" with {} feature(s)", features.len()) };
    if let Some(store) = store.filter(|s| s.disk().exists()) {
        let recipe = Recipe { tag: &tag, dockerfile: &dockerfile, context, with: &with };
        if let Some(built) = build_in_store(store, &base, &base_info, rebuild, &recipe, messages)? {
            let image = Image {
                tag,
                base: base.tag().to_string(),
                tar: None,
                env: built.env,
                user: users.remote,
                owner: built.owner,
                merged,
            };
            write_sidecar(&image)?;
            store.add_image(&image.tag);
            return Ok(image);
        }
    }

    messages.info(&format!("Building image {tag} from {}{with}", base.tag()));
    let started = Instant::now();
    let mut build = wslc(None);
    build.args(["build", "-t", &tag, "-f"]).arg(&dockerfile).arg(context);
    run(&mut build, "building the dev container image")?;
    let built = inspect(&tag, None)?;
    messages.success(&format!("Built image {tag} in {}", super::elapsed(started)));

    std::fs::create_dir_all(&images).map_err(|e| Error::io(format!("creating {}", images.display()), e))?;
    // Export under a unique name and rename, so a concurrent run never sees a partial tar.
    messages.info(&format!("Exporting image {tag} to {} for MXC", tar.display()));
    let started = Instant::now();
    let partial = images.join(format!("{id}.{}.partial", std::process::id()));
    let mut save = wslc(None);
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
    let bytes = file_size(&tar);
    let image = Image {
        tag,
        base: base.tag().to_string(),
        tar: Some(tar),
        env: built.env,
        user: users.remote,
        owner: None,
        merged,
    };
    write_sidecar(&image)?;
    messages.success(&format!(
        "Exported image {} ({}) in {}",
        image.tag,
        crate::progress::size(bytes),
        super::elapsed(started)
    ));
    Ok(image)
}

/// The features build of an image: its tag, generated Dockerfile and context, and how many
/// features it installs (` with <n> feature(s)`, for messages).
struct Recipe<'a> {
    tag: &'a str,
    dockerfile: &'a Path,
    context: &'a Path,
    with: &'a str,
}

/// What [`build_in_store`] learned about the image it built.
struct BuiltInStore {
    env: Vec<(String, String)>,
    owner: Option<(u32, u32)>,
}

/// Builds `recipe` straight into MXC store `store`, through a `wslc` session on it, after
/// getting `base` into the store as the same image `wslc`'s store has (`base_info`). Also
/// looks up the image's owner there (see [`owner`]), since `wslc`'s store doesn't have the
/// image. Returns `None`, saying why, when the store can't be used or can't have the same
/// base; the image is then built the other way.
fn build_in_store(
    store: &Store,
    base: &Base,
    base_info: &Inspected,
    rebuild: bool,
    recipe: &Recipe,
    messages: &Messages,
) -> Result<Option<BuiltInStore>> {
    let fallback = |why: String| {
        messages.info(&format!("{why}, so the image is built here and exported for MXC to import"));
        None
    };
    // The last run's session may still be letting go of it.
    if !store.wait_until_free(STORE_RELEASE) {
        return Ok(fallback(format!("The image store {} is still in use", store.dir().display())));
    }
    let session = match StoreSession::open(store) {
        Ok(session) => session,
        Err(e) => return Ok(fallback(format!("Could not open the image store {} ({e})", store.dir().display()))),
    };
    if !base.ensure_same(base_info, rebuild, &session, messages)? {
        return Ok(fallback(format!(
            "The image store {} can't get the same {} as wslc has",
            store.dir().display(),
            base.tag()
        )));
    }
    let tag = recipe.tag;
    messages.info(&format!(
        "Building image {tag} from {}{} in the image store {}",
        base.tag(),
        recipe.with,
        store.dir().display()
    ));
    let started = Instant::now();
    let mut build = wslc(Some(session.name()));
    build.args(["build", "-t", tag, "-f"]).arg(recipe.dockerfile).arg(recipe.context);
    run(&mut build, "building the dev container image")?;
    let built = inspect(tag, Some(session.name()))?;
    let owner = lookup_owner(tag, Some(session.name())).ok();
    drop(session);
    messages.success(&format!("Built image {tag} in {}", super::elapsed(started)));
    Ok(Some(BuiltInStore { env: built.env, owner }))
}

/// How long to wait for a store's disk to be released: a session can outlive what used it
/// (WSLC reaps a crashed run's after up to a minute).
const STORE_RELEASE: Duration = Duration::from_secs(60);

/// A `wslc` session on an MXC image store (`wslc system session enter <store>`, kept open by
/// not closing its shell's input), so `wslc --session <name>` commands use that store. A
/// store can only have one live session, so dropping it ends the session and waits for the
/// store's disk to be released, for MXC to use the store next. It only opens on a store that
/// exists.
struct StoreSession<'a> {
    store: &'a Store,
    name: String,
    child: std::process::Child,
    shell: Option<std::process::ChildStdin>,
}

impl<'a> StoreSession<'a> {
    fn open(store: &'a Store) -> Result<Self> {
        use std::io::BufRead;
        let name = format!("agent-dev-container-build-{}-{}", std::process::id(), unique() % 1_000_000);
        let mut enter = Command::new("wslc");
        enter
            .args(["system", "session", "enter", "--name", &name])
            .arg(store.dir())
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        // It puts its console in raw mode while the session lives (no carriage return on a
        // line feed, no Ctrl+C), so it gets a console of its own, not the user's.
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            enter.creation_flags(CREATE_NO_WINDOW);
        }
        let mut child = enter.spawn().map_err(wslc_missing)?;
        // It says it created the session on stderr, which is drained until it ends.
        let stderr = child.stderr.take().expect("stderr is piped");
        let (lines, said) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut stderr = std::io::BufReader::new(stderr);
            let mut line = Vec::new();
            while stderr.read_until(b'\n', &mut line).is_ok_and(|n| n > 0) {
                let _ = lines.send(String::from_utf8_lossy(&line).trim().to_string());
                line.clear();
            }
        });
        let deadline = Instant::now() + Duration::from_secs(60);
        let mut output = Vec::new();
        loop {
            match said.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                Ok(line) if line.starts_with("Created session") => break,
                Ok(line) => output.push(line),
                Err(_) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    let output = output.join(" ");
                    return Err(Error::DevContainer(format!(
                        "wslc system session enter failed: {}",
                        if output.trim().is_empty() { "no session" } else { output.trim() }
                    )));
                }
            }
        }
        let shell = child.stdin.take();
        Ok(Self { store, name, child, shell })
    }

    fn name(&self) -> &str {
        &self.name
    }
}

impl Drop for StoreSession<'_> {
    fn drop(&mut self) {
        use std::io::Write;
        if let Some(mut shell) = self.shell.take() {
            let _ = shell.write_all(b"exit\n");
        }
        let deadline = Instant::now() + Duration::from_secs(30);
        while matches!(self.child.try_wait(), Ok(None)) {
            if Instant::now() > deadline {
                let _ = self.child.kill();
                let _ = self.child.wait();
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        self.store.wait_until_free(STORE_RELEASE);
    }
}

/// The proxy variables MXC's filtering proxy is announced in.
const PROXY_VARIABLES: &str =
    "http_proxy https_proxy ftp_proxy all_proxy no_proxy HTTP_PROXY HTTPS_PROXY FTP_PROXY ALL_PROXY NO_PROXY";

/// Appends a layer to `dockerfile` making sudo keep the proxy variables. Containers only
/// reach the network through MXC's filtering proxy, and sudo's `env_reset` would drop them,
/// so `sudo apt-get update` couldn't connect.
fn keep_proxy_for_sudo(dockerfile: &Path, remote_user: &str) -> Result<()> {
    let file = "/etc/sudoers.d/agent-dev-container-proxy";
    let layer = format!(
        "\n# agent-dev-container: sudo keeps the proxy variables of MXC's filtering proxy\n\
         USER root\n\
         RUN mkdir -p /etc/sudoers.d && echo 'Defaults env_keep += \"{PROXY_VARIABLES}\"' > {file} && chmod 0440 {file}\n\
         USER {remote_user}\n"
    );
    let mut text =
        std::fs::read_to_string(dockerfile).map_err(|e| Error::io(format!("reading {}", dockerfile.display()), e))?;
    text += &layer;
    std::fs::write(dockerfile, text).map_err(|e| Error::io(format!("writing {}", dockerfile.display()), e))
}

/// Adds the stamp of `rebuilt` to the features build in `context`, in the file it copies before
/// the first feature, so no layer that installs a feature is cached from before the rebuild.
fn add_stamp(context: &Path, rebuilt: &Rebuilt) -> Result<()> {
    let path = context.join("features").join("builtin.env");
    let mut text = std::fs::read_to_string(&path).map_err(|e| Error::io(format!("reading {}", path.display()), e))?;
    text += &format!("# rebuilt {}\n", rebuilt.stamp);
    std::fs::write(&path, text).map_err(|e| Error::io(format!("writing {}", path.display()), e))
}

/// The content id of the image the build in `context` makes on the base image with id `base`.
fn image_id(base: &str, context: &Path) -> Result<String> {
    let mut hash = Sha256::new();
    hash.update(base.as_bytes());
    hash_dir(&mut hash, context, context)?;
    Ok(short_id(hash))
}

fn short_id(hash: Sha256) -> String {
    hash.finalize().iter().take(6).map(|b| format!("{b:02x}")).collect()
}

/// The `(uid, gid)` `image` runs as, which its volumes are created owned by so its user can
/// write to them. It's looked up once, by running the image (an image built into a store is
/// looked up while it's built), and kept with the image; when that fails it's warned about,
/// and volumes are created owned by root.
pub(crate) fn owner(image: &mut Image, messages: &Messages) -> Option<(u32, u32)> {
    if image.owner.is_some() {
        return image.owner;
    }
    match lookup_owner(&image.tag, None) {
        Ok(ids) => image.owner = Some(ids),
        Err(why) => {
            messages.warn(&format!(
                "could not find the uid of {} in {}, so new volumes are owned by root: {why}",
                image.user, image.tag
            ));
            return None;
        }
    }
    if let Err(e) = write_sidecar(image) {
        messages.warn(&format!("could not save the uid of {}: {e}", image.user));
    }
    image.owner
}

/// The `(uid, gid)` image `tag` runs as, from running it in the store `session` is on (else
/// `wslc`'s), or why that failed.
fn lookup_owner(tag: &str, session: Option<&str>) -> std::result::Result<(u32, u32), String> {
    let output = wslc(session)
        .args(["run", "--rm", "--entrypoint", "sh", tag, "-c", "id -u; id -g"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| e.to_string())?;
    let text = String::from_utf8_lossy(&output.stdout);
    let mut ids = text.split_whitespace().map(|id| id.parse::<u32>().ok());
    match (output.status.success(), ids.next().flatten(), ids.next().flatten()) {
        (true, Some(uid), Some(gid)) => Ok((uid, gid)),
        _ => Err(String::from_utf8_lossy(&output.stderr).trim().to_string()),
    }
}

/// `%LOCALAPPDATA%\agent-dev-container\images`, where the tars and sidecars are.
fn images_dir() -> PathBuf {
    super::data_dir().join("images")
}

/// The sidecar of image `tag` (`<name>:<id>`): `images\<id>.json`, beside its tar if it has one.
fn sidecar_path(tag: &str) -> PathBuf {
    images_dir().join(format!("{}.json", tag.rsplit(':').next().unwrap_or(tag)))
}

/// Writes `image`'s sidecar ([`sidecar_path`]) under a unique name and renames it, so a
/// concurrent run never reads a partial one.
fn write_sidecar(image: &Image) -> Result<()> {
    let sidecar = sidecar_path(&image.tag);
    let dir = images_dir();
    std::fs::create_dir_all(&dir).map_err(|e| Error::io(format!("creating {}", dir.display()), e))?;
    let partial = sidecar.with_extension(format!("{}.{}.partial", std::process::id(), unique()));
    let text = serde_json::to_string_pretty(image).expect("images serialize");
    std::fs::write(&partial, text).map_err(|e| Error::io(format!("writing {}", partial.display()), e))?;
    std::fs::rename(&partial, &sidecar).map_err(|e| {
        let _ = std::fs::remove_file(&partial);
        Error::io(format!("writing {}", sidecar.display()), e)
    })
}

/// The image a dev container's image is built on.
enum Base {
    /// The definition's `image`, pulled.
    Pulled(String),
    /// Built from the definition's Dockerfile.
    Built(Box<BaseBuild>),
}

/// A base image built from a Dockerfile, tagged `<image_name>-base:<content id>`.
struct BaseBuild {
    tag: String,
    /// The Dockerfile.
    path: PathBuf,
    /// Its approved text, which is what's built.
    text: String,
    /// The files it uses from its build context, if any.
    context: Option<Input>,
    /// `--build-arg` values (`key=value`) and `--target`.
    args: Vec<String>,
    target: Option<String>,
    /// Built without cached layers: its tag is from a `--rebuild`, and a store may have layers
    /// from before it.
    no_cache: bool,
}

/// The content id of `config`'s Dockerfile, if it has one: of its text, build arguments, target,
/// context folder and the files it uses from that.
pub(crate) fn dockerfile_id(config: &Config) -> Result<Option<String>> {
    let (Some(dockerfile), Some((_, build))) = (config.dockerfile()?, config.spec.dockerfile()) else {
        return Ok(None);
    };
    let context = config.dir().join(build.context.as_deref().unwrap_or("."));
    let mut hash = Sha256::new();
    hash.update(&dockerfile.text);
    hash.update(format!("\0{:?}\0{:?}\0{}", build.args, build.target, context.display()).to_lowercase());
    for file in config.input(None).iter().flat_map(|input| &input.files) {
        hash.update(format!("\0{}\0{}", file.path, file.sha256));
    }
    // The files on a network share aren't listed, so at least a link to another one counts.
    if let Some(input) = config.input(None).filter(|input| input.network) {
        hash.update(format!("\0{}", input.dir.display()));
    }
    Ok(Some(short_id(hash)))
}

/// The id of the base image `rebuilt` built from Dockerfile `dockerfile` ([`dockerfile_id`]), or
/// `None` if it built another one (or there was no rebuild).
fn rebuilt_base_id(dockerfile: &str, rebuilt: Option<&Rebuilt>) -> Option<String> {
    let rebuilt = rebuilt.filter(|r| r.dockerfile.as_deref() == Some(dockerfile))?;
    Some(short_id(Sha256::new().chain_update(format!("{dockerfile}\0{}", rebuilt.stamp))))
}

impl Base {
    /// The base image of `config`: its `image`, or its Dockerfile tagged by content (and by
    /// `rebuilt`, if that built this Dockerfile). Checked against the administrator's MXC
    /// registry policy ([`check_registry_policy`]).
    fn of(config: &Config, image_name: &str, rebuilt: Option<&Rebuilt>, messages: &Messages) -> Result<Base> {
        let (Some(dockerfile), Some((_, build)), Some(id)) =
            (config.dockerfile()?, config.spec.dockerfile(), dockerfile_id(config)?)
        else {
            let image = config.spec.image.clone().expect("a definition has an image or a Dockerfile");
            check_registry_policy(&[image.as_str()], config.path(), messages)?;
            return Ok(Base::Pulled(image));
        };
        let (path, text) = (dockerfile.path, dockerfile.text);
        check_registry_policy(&from_images(&text), &path, messages)?;
        let rebuilt_id = rebuilt_base_id(&id, rebuilt);
        let no_cache = rebuilt_id.is_some();
        let id = rebuilt_id.unwrap_or(id);
        Ok(Base::Built(Box::new(BaseBuild {
            tag: format!("{image_name}-base:{id}"),
            path,
            text,
            context: config.input(None).cloned(),
            args: build.args.iter().map(|(key, value)| format!("{key}={value}")).collect(),
            target: build.target.clone(),
            no_cache,
        })))
    }

    /// Its reference: the definition's `image`, or the built image's tag.
    fn tag(&self) -> &str {
        match self {
            Base::Pulled(image) => image,
            Base::Built(build) => &build.tag,
        }
    }

    /// Gets it into the store `session` is on (else `wslc`'s): pulls it, or builds it from
    /// its Dockerfile, when it's missing or on `rebuild`.
    fn ensure(&self, rebuild: bool, session: Option<&StoreSession>, messages: &Messages) -> Result<()> {
        let name = session.map(StoreSession::name);
        let place = session.map_or(String::new(), |s| format!(" in the image store {}", s.store.dir().display()));
        let build = match self {
            Base::Pulled(image) => {
                if rebuild || inspect(image, name).is_err() {
                    pull(image, name, &place, messages)?;
                } else {
                    messages.info(&format!("Using base image {image}"));
                }
                return Ok(());
            }
            Base::Built(build) => build,
        };
        let (tag, path) = (&build.tag, &build.path);
        if !rebuild && inspect(tag, name).is_ok() {
            if session.is_none() {
                messages.info(&format!("Base image {tag} is up to date with {}", path.display()));
            }
            return Ok(());
        }
        // The files may have changed since they were approved; the approved ones are what's built.
        let folder = BuildFolder::new();
        let (file, mut context) = (folder.path().join("Dockerfile"), folder.path().join("context"));
        std::fs::create_dir_all(&context).map_err(|e| Error::io(format!("creating {}", context.display()), e))?;
        std::fs::write(&file, &build.text).map_err(|e| Error::io(format!("writing {}", file.display()), e))?;
        if let Some(input) = &build.context {
            context = input.for_build(context)?;
        }
        if std::fs::read_to_string(path).ok().as_deref() != Some(build.text.as_str()) {
            messages.info(&format!("{} changed since it was approved; building the approved version", path.display()));
        }
        messages.info(&format!("Building base image {tag} from {}{place}", path.display()));
        let started = Instant::now();
        let mut cmd = wslc(name);
        cmd.args(["build", "-t", tag, "-f"]).arg(&file);
        if build.no_cache {
            cmd.arg("--no-cache");
        }
        for arg in &build.args {
            cmd.arg("--build-arg").arg(arg);
        }
        if let Some(target) = &build.target {
            cmd.args(["--target", target]);
        }
        cmd.arg(&context);
        run(&mut cmd, &format!("building {}", path.display()))?;
        messages.success(&format!("Built base image {tag} in {}", super::elapsed(started)));
        Ok(())
    }

    /// Gets it into the store `session` is on as the same image `wslc`'s store has (`info`),
    /// which the image's id is made from: a pulled one by its digest; a built one by building
    /// its Dockerfile there too (which needn't come out byte for byte the same). Says whether
    /// the store has it.
    fn ensure_same(
        &self,
        info: &Inspected,
        rebuild: bool,
        session: &StoreSession,
        messages: &Messages,
    ) -> Result<bool> {
        let Base::Pulled(image) = self else {
            self.ensure(rebuild, Some(session), messages)?;
            return Ok(true);
        };
        let name = Some(session.name());
        let same = || inspect(image, name).is_ok_and(|i| i.id == info.id);
        if same() {
            return Ok(true);
        }
        let place = format!(" in the image store {}", session.store.dir().display());
        let repository = repository(image);
        match info.digests.iter().find(|d| d.split_once('@').is_some_and(|(r, _)| r == repository)) {
            Some(digest) => {
                pull(digest, name, &place, messages)?;
                let mut tag = wslc(name);
                tag.args(["image", "tag", digest, image]);
                run(&mut tag, &format!("tagging {digest} as {image}"))?;
            }
            None => pull(image, name, &place, messages)?,
        }
        Ok(same())
    }
}

/// Pulls `image` into the store `session` is on (else `wslc`'s), `place` saying where.
fn pull(image: &str, session: Option<&str>, place: &str, messages: &Messages) -> Result<()> {
    messages.info(&format!("Pulling base image {image}{place}"));
    let started = Instant::now();
    let mut pull = wslc(session);
    pull.args(["pull", image]);
    run(&mut pull, &format!("pulling {image}"))?;
    messages.success(&format!("Pulled base image {image} in {}", super::elapsed(started)));
    Ok(())
}

/// `image` without its tag or digest: `mcr.microsoft.com/devcontainers/base:debian` →
/// `mcr.microsoft.com/devcontainers/base`.
fn repository(image: &str) -> &str {
    let image = image.split_once('@').map_or(image, |(r, _)| r);
    match image.rsplit_once(':') {
        Some((repository, tag)) if !tag.contains('/') => repository,
        _ => image,
    }
}

/// Checks `images` (named in `source`) against the administrator's MXC registry allowlist
/// (`HKLM\SOFTWARE\Policies\Mxc\WslcAllowedImageRegistries`). MXC enforces it only for the
/// images it pulls, and agent-dev-container gives MXC a built image, so it's applied here to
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
    /// `repository@sha256:…` references it was pulled by.
    digests: Vec<String>,
}

/// `wslc image inspect` in the store `session` is on (else `wslc`'s): the image's id, user,
/// environment and dev container metadata (an invalid metadata label is ignored).
fn inspect(image: &str, session: Option<&str>) -> Result<Inspected> {
    let output = wslc(session)
        .args(["image", "inspect", image])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .map_err(wslc_missing)?;
    let failed =
        || Error::DevContainer(format!("image {image} not found: {}", String::from_utf8_lossy(&output.stderr).trim()));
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
        digests: info["RepoDigests"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|d| d.as_str().map(str::to_string))
            .collect(),
    })
}

/// `wslc` using the store `session` is on, else `wslc`'s own (session `WSLC_SESSION`, or the
/// default).
fn wslc(session: Option<&str>) -> Command {
    let mut cmd = Command::new("wslc");
    let session = session.map(str::to_string).or_else(|| std::env::var("WSLC_SESSION").ok().filter(|s| !s.is_empty()));
    if let Some(session) = session {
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
    let mut entries: Vec<_> =
        std::fs::read_dir(dir).map_err(|e| Error::io(format!("reading {}", dir.display()), e))?.flatten().collect();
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

/// Where builds have their contexts, each in a folder removed when the build ends.
fn builds_dir() -> PathBuf {
    super::data_dir().join("builds")
}

/// Removes the folders of builds that were interrupted: the ones older than a day, as newer
/// ones may be of a build that's running.
pub(crate) fn remove_interrupted_builds() {
    let Ok(entries) = std::fs::read_dir(builds_dir()) else { return };
    for entry in entries.flatten() {
        if entry.metadata().is_ok_and(|m| m.is_dir() && images::age(&m) > Duration::from_secs(86_400)) {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

/// A folder for the files of a build, in [`builds_dir`], removed when it's dropped.
pub(crate) struct BuildFolder(PathBuf);

impl BuildFolder {
    /// A name for one; it's created by what writes to it.
    pub fn new() -> Self {
        static COUNT: AtomicUsize = AtomicUsize::new(0);
        let count = COUNT.fetch_add(1, Ordering::Relaxed);
        Self(builds_dir().join(format!("{}-{}-{count}", std::process::id(), unique())))
    }

    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for BuildFolder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
