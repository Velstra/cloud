//! Whose a network number is, asked of the store. The rule is
//! [`velstra_cloud_model::numbers`].

use velstra_cloud_model::{
    numbers::Numbers,
    resources::{NetworkSpec, NetworkStatus},
};
use velstra_cloud_store::TypedStore;

use crate::Result;

/// What a tenant is told of it. Whose the number is, is in the log.
pub(crate) const NOT_ITS_OWN: &str =
    "its number belongs to another network, so the fabric is not told about this one";

pub(crate) async fn read(networks: &TypedStore<NetworkSpec, NetworkStatus>) -> Result<Numbers> {
    let read = networks.list_accounted().await?;
    Ok(Numbers::of(&read.objects, &read.unreadable))
}
