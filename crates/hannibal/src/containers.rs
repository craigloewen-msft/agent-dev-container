//! Persistent containers kept by [`Sandbox::name`](crate::Sandbox::name).

use crate::Result;

/// A persistent container: its name, the image and settings it was created with, and when
/// it was created and last used.
pub use mxc_sdk::v1::wslc::NamedContainer as Container;
/// A host folder shared with a [`Container`].
pub use mxc_sdk::v1::wslc::NamedContainerMount as ContainerMount;

/// Lists the persistent containers on this machine, sorted by name. This includes
/// containers other MXC users created, so filter by a name prefix of your own.
pub fn list_containers() -> Result<Vec<Container>> {
    Ok(mxc_sdk::v1::wslc::list_named_containers()?)
}

/// Deletes the persistent container `name` and everything stored in it. The folders it
/// shared are not touched.
pub fn remove_container(name: &str) -> Result<()> {
    Ok(mxc_sdk::v1::wslc::remove_named_container(name)?)
}
