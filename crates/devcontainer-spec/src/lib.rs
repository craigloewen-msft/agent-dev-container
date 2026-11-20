//! The engine-independent parts of the [Dev Container spec](https://containers.dev):
//! parse `devcontainer.json` and Features, merge them with an image's
//! `devcontainer.metadata`, and prepare the image build that installs the Features.
//!
//! It doesn't run anything: building images and running containers is up to the caller
//! (Docker, Podman, WSLC, ...). A typical `up`:
//!
//! 1. [`find_workspace`] / [`find_config`], then [`DevContainerConfig::load`] with the
//!    [`Variables`] of the workspace.
//! 2. Get each of [`DevContainerConfig::feature_requests`] — [`FeatureSource::Local`] folders, or
//!    [`oci::download_feature`] for registry ones — and [`Feature::load`] them, then put
//!    them in [`install_order`].
//! 3. Build or pull the base image, read its `devcontainer.metadata` label
//!    ([`ImageMetadata::parse_label`]) and [`merge`] it with the Features and the definition.
//! 4. [`write_features_build`] for the image with the Features installed, and build it.
//! 5. Run the container with [`Merged::environment`], as [`Merged::users`], running
//!    [`Merged::commands`] for each [`LifecycleStage`].

mod config;
mod dockerfile;
mod error;
mod features;
mod jsonc;
mod lifecycle;
mod merge;
#[cfg(feature = "oci")]
pub mod oci;
mod variables;

pub use config::{
    create_config, default_config_path, find_config, find_workspace, is_spec_property, BuildOptions,
    DevContainerConfig, Mount, CONFIG_LOCATIONS,
};
pub use dockerfile::{write_features_build, FEATURES_DIR};
pub use error::{Error, Result};
pub use features::{
    feature_id, install_order, missing_dependencies, option_env_name, Feature, FeatureMetadata, FeatureOption,
    FeatureRequest, FeatureSource, OciReference,
};
pub use jsonc::{from_jsonc, strip_jsonc};
pub use lifecycle::{shell_quote, LifecycleCommand, LifecycleStage};
pub use merge::{merge, Environment, ImageMetadata, Merged, Users};
pub use variables::{substitute, Variables};
