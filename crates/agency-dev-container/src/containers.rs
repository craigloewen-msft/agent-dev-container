//! The named MXC containers behind [`agents`](crate::agents).

use crate::Result;

pub(crate) use mxc_sdk::v1::wslc::NamedContainer as Container;

/// The named containers on this machine, including ones other MXC users created.
pub(crate) fn list_containers() -> Result<Vec<Container>> {
    Ok(mxc_sdk::v1::wslc::list_named_containers()?)
}

/// Deletes named container `name` and everything stored in it, not the folders it shared.
pub(crate) fn remove_container(name: &str) -> Result<()> {
    Ok(mxc_sdk::v1::wslc::remove_named_container(name)?)
}
