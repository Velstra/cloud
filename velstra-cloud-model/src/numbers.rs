//! Whose a network number is.
//!
//! The fabric knows a network by its number and by nothing else: two networks
//! with one number would be one segment there, and taking one of them away would
//! take the other's. The API gives each number out once. This is asked all the
//! same by whoever tells the fabric about a network or a port, of what is stored.
//!
//! The number stays with the network that was there first, so that a second one
//! changes nothing for it. There is one answer to it, in the control plane and on
//! every node.

use std::collections::BTreeMap;

use crate::{
    meta::Timestamp,
    resources::Network,
    unread::{Told, Unread},
};

/// Older is smaller. The API sets both when it makes the object and never again,
/// and nobody else writes them. The uid decides between two made in the same
/// millisecond, and the name where even that is the same.
type Since = (Timestamp, String, String);

fn since(network: &Network) -> Since {
    let meta = &network.meta;
    (meta.created_at, meta.uid.clone(), meta.name.to_string())
}

/// The numbers that are taken, and by which network.
#[derive(Clone, Debug, Default)]
pub struct Numbers {
    first: BTreeMap<u32, Since>,
    /// Networks that cannot be read, with the number they say.
    unreadable: Vec<(u64, String)>,
}

impl Numbers {
    pub fn of<'a>(
        networks: impl IntoIterator<Item = &'a Network>,
        unreadable: impl IntoIterator<Item = &'a Unread>,
    ) -> Self {
        let mut first: BTreeMap<u32, Since> = BTreeMap::new();
        for network in networks {
            let since = since(network);
            first
                .entry(network.spec.vni)
                .and_modify(|first| *first = since.clone().min(first.clone()))
                .or_insert(since);
        }
        let unreadable = unreadable
            .into_iter()
            .filter_map(|network| match network.number("spec/vni") {
                Told::Is(number) => Some((number, network.name.clone())),
                _ => None,
            })
            .collect();
        Self { first, unreadable }
    }

    /// The network this one's number belongs to, if it is not its own. One that
    /// cannot be read keeps the number it says: nothing new is made while it may
    /// be the older one.
    pub fn belongs_to(&self, network: &Network) -> Option<&str> {
        self.is_an_older_ones(network)
            .or_else(|| self.may_be_of(network))
    }

    /// The same of those that can be read. This is what takes away something that
    /// is there.
    pub fn is_an_older_ones(&self, network: &Network) -> Option<&str> {
        let first = self.first.get(&network.spec.vni);
        let first = first.filter(|first| **first < since(network));
        first.map(|(_, _, first)| first.as_str())
    }

    fn may_be_of(&self, network: &Network) -> Option<&str> {
        let (number, name) = (u64::from(network.spec.vni), network.meta.name.to_string());
        let mut unreadable = self.unreadable.iter();
        let it = unreadable.find(|(its, of)| *its == number && *of != name);
        it.map(|(_, of)| of.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        meta::{Meta, Placement, ResourceName},
        resources::{NetworkSpec, NetworkStatus},
    };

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
        let numbers = Numbers::of([&second, &other, &first], []);
        assert_eq!(numbers.belongs_to(&first), None);
        assert_eq!(numbers.belongs_to(&other), None);
        assert_eq!(numbers.belongs_to(&second), Some("projects/p1/networks/z"));
        assert_eq!(
            numbers.is_an_older_ones(&second),
            Some("projects/p1/networks/z")
        );
    }

    /// Whoever asks, and in whatever order they were read, one of them has it.
    #[test]
    fn of_two_made_at_the_same_moment_the_same_one_has_it_for_everybody() {
        let (mut one, mut two) = (network("a", 5001, 7), network("b", 5001, 7));
        one.meta.uid = "9".into();
        two.meta.uid = "1".into();
        for order in [[&one, &two], [&two, &one]] {
            let numbers = Numbers::of(order, []);
            assert_eq!(numbers.belongs_to(&two), None);
            assert_eq!(numbers.belongs_to(&one), Some("projects/p1/networks/b"));
        }
        two.meta.uid = "9".into();
        let numbers = Numbers::of([&two, &one], []);
        assert_eq!(numbers.belongs_to(&one), None);
        assert_eq!(numbers.belongs_to(&two), Some("projects/p1/networks/a"));
    }

    #[test]
    fn one_that_cannot_be_read_keeps_the_number_it_says() {
        let unread = |vni: u32| {
            let seen = serde_json::json!({ "spec": { "vni": vni } });
            Unread::document("projects/p2/networks/odd", seen)
        };
        let ours = network("a", 5001, 1);
        let whose = |unread: Unread| {
            let numbers = Numbers::of([&ours], [&unread]);
            assert_eq!(numbers.is_an_older_ones(&ours), None);
            numbers.belongs_to(&ours).map(str::to_string)
        };
        assert_eq!(whose(unread(5002)), None);
        assert_eq!(whose(Unread::named("projects/p2/networks/odd")), None);
        assert_eq!(
            whose(unread(5001)).as_deref(),
            Some("projects/p2/networks/odd")
        );
        // Also to a node that hears of it from the API.
        let told = unread(5001).told();
        assert_eq!(
            whose(Unread::document("projects/p2/networks/odd", told)).as_deref(),
            Some("projects/p2/networks/odd")
        );
    }
}
