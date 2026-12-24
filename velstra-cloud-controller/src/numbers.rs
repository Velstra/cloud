//! Whose a network number is.
//!
//! The fabric knows a network by its number and by nothing else: two networks
//! with one number would be one segment there, and taking one of them away would
//! take the other's. The API gives each number out once. This is asked all the
//! same by whatever tells the fabric about a network, of what is stored.
//!
//! The number stays with the network that was there first, so that a second one
//! changes nothing for it.

use velstra_cloud_model::{
    resources::{Network, NetworkSpec, NetworkStatus},
    unread::{Told, Unread},
};
use velstra_cloud_store::TypedStore;

use crate::Result;

/// What a tenant is told of it. Whose the number is, is in the log.
pub(crate) const NOT_ITS_OWN: &str =
    "its number belongs to another network, so the fabric is not told about this one";

pub(crate) struct Numbers {
    networks: Vec<Network>,
    unreadable: Vec<Unread>,
}

impl Numbers {
    pub(crate) async fn read(networks: &TypedStore<NetworkSpec, NetworkStatus>) -> Result<Self> {
        let read = networks.list_accounted().await?;
        Ok(Self {
            networks: read.objects,
            unreadable: read.unreadable,
        })
    }

    /// The network this one's number belongs to, if it is not its own. One that
    /// cannot be read keeps the number it says.
    pub(crate) fn belongs_to(&self, network: &Network) -> Option<String> {
        let number = network.spec.vni;
        let name = network.meta.name.to_string();
        let since = |n: &Network| (n.meta.created_at, n.meta.name.to_string());
        let first = self
            .networks
            .iter()
            .filter(|other| other.spec.vni == number)
            .map(since)
            .min()
            .filter(|first| *first < since(network))
            .map(|(_, first)| first);
        let unread = || {
            self.unreadable
                .iter()
                .find(|n| n.name != name && n.number("spec/vni") == Told::Is(number.into()))
                .map(|n| n.name.clone())
        };
        first.or_else(unread)
    }
}

#[cfg(test)]
mod tests {
    use velstra_cloud_model::meta::{Meta, Placement, ResourceName, Timestamp};

    use super::*;

    fn network(id: &str, vni: u32, since: u64) -> Network {
        let name = ResourceName::parse(&format!("projects/p1/networks/{id}")).unwrap();
        let spec = NetworkSpec {
            vni,
            ..Default::default()
        };
        let mut network = Network::new(
            Meta::new(name, Placement::new("eu-central", "cell-1")),
            spec,
            NetworkStatus::default(),
        );
        network.meta.created_at = Timestamp(since);
        network
    }

    #[test]
    fn a_number_stays_with_the_network_that_was_there_first() {
        let (first, second) = (network("z", 5001, 1), network("a", 5001, 2));
        let other = network("b", 5002, 0);
        let numbers = Numbers {
            networks: vec![second.clone(), other.clone(), first.clone()],
            unreadable: Vec::new(),
        };
        assert_eq!(numbers.belongs_to(&first), None);
        assert_eq!(numbers.belongs_to(&other), None);
        let whose = numbers.belongs_to(&second);
        assert_eq!(whose.as_deref(), Some("projects/p1/networks/z"));
    }

    #[test]
    fn one_that_cannot_be_read_keeps_the_number_it_says() {
        let unread = |vni: u32| {
            let seen = serde_json::json!({ "spec": { "vni": vni } });
            Unread::document("projects/p2/networks/odd", seen)
        };
        let ours = network("a", 5001, 1);
        let numbers = |unread| Numbers {
            networks: vec![ours.clone()],
            unreadable: vec![unread],
        };
        assert_eq!(numbers(unread(5002)).belongs_to(&ours), None);
        let whose = numbers(unread(5001)).belongs_to(&ours);
        assert_eq!(whose.as_deref(), Some("projects/p2/networks/odd"));
    }
}
