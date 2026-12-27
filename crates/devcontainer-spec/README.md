# devcontainer-spec

The engine-independent parts of the [Dev Container spec](https://containers.dev) for Rust:
parse `devcontainer.json` and Features, merge them with an image's `devcontainer.metadata`,
and generate the build that installs the Features. It doesn't run anything; building images
and running containers is up to you (Docker, Podman, WSLC, …). There was no Rust library for
this: existing crates are CLIs or placeholders.

```rust
use devcontainer_spec::*;

let workspace = find_workspace(&std::env::current_dir()?);
let path = find_config(&workspace).expect("no devcontainer.json");
let vars = Variables::new(&workspace, Variables::default_container_workspace_folder(&workspace), &path);
let config = DevContainerConfig::load(&path, &vars)?;

let mut features = Vec::new();
for request in config.feature_requests()? {
    let dir = match &request.source {
        FeatureSource::Local(dir) => dir.clone(),
        FeatureSource::Oci(oci) => {
            let dir = cache_dir(oci);
            oci::fetch_feature(&ureq::agent(), oci, &dir)?;
            dir
        }
        _ => continue,
    };
    features.push(Feature::load(&request, &dir)?);
}
let features = install_order(features, &config.override_feature_install_order);

let image_meta = ImageMetadata::parse_label(label_of_base_image)?;
let merged = merge(&image_meta, &features, &config);
let users = merged.users(image_user);
let dockerfile = write_features_build(&context_dir, base_image, &features, &users)?;
// build `dockerfile` in `context_dir`, then run it with merged.environment(&image_env),
// as users.remote, running merged.commands(stage) for each LifecycleStage
```

## Supported

* **Definition:** JSONC; `image`, `build`/`dockerFile`; `features` and
  `overrideFeatureInstallOrder`; `containerEnv`, `remoteEnv`; `containerUser`, `remoteUser`;
  `workspaceFolder`; `mounts` (string or object); all lifecycle commands (string, array or
  parallel object); `customizations`. Unknown properties are kept in `other`.
* **Variables:** `${localWorkspaceFolder}`, `${containerWorkspaceFolder}`, their
  `Basename`s, `${localEnv:X[:default]}`, `${containerEnv:X}` (when merging),
  `${devcontainerId}`.
* **Features:** OCI references (`ghcr.io/owner/features/x:1`, `@sha256:`), local folders;
  options to env names, and which options a Feature doesn't have (`unknown_options`);
  `installsAfter`, `dependsOn` and `overrideFeatureInstallOrder` ordering; lifecycle
  commands and container settings.
* **Merging:** image metadata, then Features, then the definition, per the spec.

Not supported: Docker Compose definitions, tarball and legacy short Feature ids.
`devcontainerId` is a hash of the workspace and config paths, not the reference CLI's
label-based id.

## Cargo features

* `oci` (default): `oci::fetch_feature` downloads Features from OCI registries with
  [`ureq`](https://crates.io/crates/ureq), using anonymous bearer tokens. Turn it off to
  fetch Features yourself.
