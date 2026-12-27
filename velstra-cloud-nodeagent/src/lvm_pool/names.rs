//! Which logical volume is which resource.
//!
//! LVM takes `[a-zA-Z0-9+_.-]` in a name, so neither the `/` of a resource name
//! nor the `~` that [`crate::hostfs::slug`] uses. Here it is `+`, which no
//! resource name can hold: every name has one spelling, and it reads back.
//! Not `_`, because LVM keeps `_tdata`, `_mlog` and others for itself.

use std::collections::BTreeMap;

use velstra_cloud_model::meta::ResourceName;

use super::UNFINISHED;
use crate::{
    host::{HostError, Result},
    pool::SnapshotInPool,
};

const VOLUME: &str = "velstra+";
const SNAPSHOT: &str = "velstrasnap+";
const GROWTH: &str = "velstragrow+";

/// What `lvs` is asked for, and [`Listing::parse`] reads.
pub(super) const COLUMNS: &str = "lv_name,lv_size,origin,pool_lv,lv_tags";
/// In no name and no tag that LVM takes.
pub(super) const SEPARATOR: &str = "|";

/// A volume as a logical volume's name.
pub fn lv_name(volume: &str) -> String {
    format!("{VOLUME}{}", volume.replace('/', "+"))
}

/// The same for a snapshot, under a prefix of its own.
pub fn snap_lv_name(snapshot: &str) -> String {
    format!("{SNAPSHOT}{}", snapshot.replace('/', "+"))
}

/// The space that is about to be added to a volume.
pub(super) fn growth_lv_name(volume: &str) -> String {
    format!("{GROWTH}{}", volume.replace('/', "+"))
}

/// What 0.1.0 called it. Such a volume is not taken over, and it is in the way of
/// a new one: that would be empty, and look like the volume it was asked for.
fn earlier_lv_name(volume: &str) -> String {
    format!("velstra-{}", volume.replace('/', "-"))
}

/// The volume a logical volume is, if it is one.
pub fn volume_of(lv: &str) -> Option<String> {
    Some(lv.strip_prefix(VOLUME)?.replace('+', "/"))
}

/// The same for a snapshot.
fn snapshot_of(lv: &str) -> Option<String> {
    Some(lv.strip_prefix(SNAPSHOT)?.replace('+', "/"))
}

/// One logical volume in the group.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Lv {
    pub name: String,
    pub bytes: u64,
    /// What it is a snapshot of, by its name in the group.
    pub origin: Option<String>,
    /// The thin pool it is in, if it is thin.
    pub thin_pool: Option<String>,
    pub is_unfinished: bool,
}

impl Lv {
    /// Rounded up: a volume asked for as 10 GiB may sit in extents that are
    /// slightly more, and 9 would read as a pool that shrank it.
    pub fn gib(&self) -> u64 {
        self.bytes.div_ceil(1 << 30)
    }

    fn is_ours(&self) -> bool {
        [VOLUME, SNAPSHOT, GROWTH]
            .iter()
            .any(|prefix| self.name.starts_with(prefix))
    }
}

/// Everything in the group.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Listing(Vec<Lv>);

impl Listing {
    pub fn parse(text: &str) -> Result<Self> {
        text.lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(|line| {
                let columns: Vec<&str> = line.split(SEPARATOR).collect();
                let [name, size, origin, pool, tags] = columns[..] else {
                    return Err(unreadable(line));
                };
                Ok(Lv {
                    name: name.to_string(),
                    bytes: size.parse().map_err(|_| unreadable(line))?,
                    origin: said(origin),
                    thin_pool: said(pool),
                    is_unfinished: tags.split(',').any(|tag| tag == UNFINISHED),
                })
            })
            .collect::<Result<_>>()
            .map(Self)
    }

    pub fn named(&self, lv: &str) -> Option<&Lv> {
        self.0.iter().find(|one| one.name == lv)
    }

    /// The logical volume of `volume`, finished or not.
    pub fn volume(&self, volume: &str) -> Option<&Lv> {
        self.named(&lv_name(volume))
    }

    /// What 0.1.0 made for a volume of this name, whichever that was: a `-` in a
    /// name reads like a `/` there.
    pub fn earlier(&self, volume: &str) -> Option<&Lv> {
        self.named(&earlier_lv_name(volume))
    }

    pub fn snapshot(&self, snapshot: &str) -> Option<&Lv> {
        self.named(&snap_lv_name(snapshot))
    }

    /// Whether anything is read through this logical volume.
    pub fn has_snapshots(&self, lv: &str) -> bool {
        self.0.iter().any(|one| one.origin.as_deref() == Some(lv))
    }

    /// Every volume that is all there, with its size in GiB.
    pub fn volumes(&self) -> BTreeMap<String, u64> {
        self.0
            .iter()
            .filter(|lv| !lv.is_unfinished)
            .filter_map(|lv| Some((volume_of(&lv.name)?, lv.gib())))
            .collect()
    }

    /// Every snapshot, and the volume it is one of.
    ///
    /// Also one that was made by hand: it is read through its volume all the
    /// same, and goes under its name in the group.
    pub fn snapshots(&self) -> BTreeMap<String, SnapshotInPool> {
        self.0
            .iter()
            .filter(|lv| volume_of(&lv.name).is_none())
            .filter_map(|lv| {
                let named = snapshot_of(&lv.name);
                let volume = match &named {
                    Some(snapshot) => source_of(snapshot)?,
                    None => volume_of(lv.origin.as_deref()?)?,
                };
                let gib = lv.gib();
                let name = named.unwrap_or_else(|| lv.name.clone());
                Some((name, SnapshotInPool { volume, gib }))
            })
            .collect()
    }

    /// The space this pool takes in the group, whatever for.
    pub fn bytes_taken(&self) -> u64 {
        let ours = self.0.iter().filter(|lv| lv.is_ours());
        ours.map(|lv| lv.gib() << 30).sum()
    }
}

/// The source is in a snapshot's identity rather than in a field, as in the
/// object model.
fn source_of(snapshot: &str) -> Option<String> {
    ResourceName::parse(snapshot)
        .ok()?
        .parent()
        .filter(|parent| parent.collection() == "volumes")
        .map(|parent| parent.to_string())
}

fn said(column: &str) -> Option<String> {
    (!column.is_empty()).then(|| column.to_string())
}

fn unreadable(line: &str) -> HostError {
    HostError::failed(format!("lvs said nothing readable: {line:?}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    const DATA: &str = "projects/p1/volumes/data";

    fn listing(lines: &[&str]) -> Listing {
        Listing::parse(&lines.join("\n")).unwrap()
    }

    #[test]
    fn a_name_is_one_lvm_takes_and_reads_back() {
        for volume in [
            DATA,
            "projects/a/volumes/b-volumes-c",
            "projects/a-volumes-b/volumes/c",
            "projects/p.1/volumes/tdata",
        ] {
            let lv = lv_name(volume);
            assert!(
                lv.chars()
                    .all(|c| c.is_ascii_alphanumeric() || "+_.-".contains(c)),
                "{lv} holds something lvm will refuse"
            );
            assert!(!lv.contains("_tdata"), "{lv} is reserved");
            assert_eq!(volume_of(&lv).as_deref(), Some(volume));
            let snapshot = format!("{volume}/snapshots/before-1");
            let lv = snap_lv_name(&snapshot);
            assert_eq!(snapshot_of(&lv), Some(snapshot));
            assert_eq!(volume_of(&lv), None);
            assert_eq!(volume_of(&growth_lv_name(volume)), None);
        }
    }

    #[test]
    fn a_volume_that_is_not_full_yet_is_told_apart() {
        let seen = listing(&[
            "  velstra+projects+p1+volumes+a|10737418240|||",
            "  velstra+projects+p1+volumes+b|10737418241|||velstra.unfinished",
            "  velstra+projects+p1+volumes+c|1073741824|||other,velstra.unfinished",
            "  velstra+projects+p1+volumes+d|1073741825|||velstra.unfinished-not",
            "  velstragrow+projects+p1+volumes+d|1073741824|||velstra.unfinished",
            "  root|1073741824|||",
        ]);
        let volumes = seen.volumes();
        assert_eq!(
            volumes.into_iter().collect::<Vec<_>>(),
            [
                ("projects/p1/volumes/a".to_string(), 10),
                ("projects/p1/volumes/d".to_string(), 2)
            ]
        );
        assert!(seen.volume("projects/p1/volumes/b").unwrap().is_unfinished);
        assert_eq!(seen.bytes_taken(), (10 + 11 + 1 + 2 + 1) << 30);
    }

    #[test]
    fn what_0_1_0_made_is_found_by_the_volume_it_may_be() {
        let seen = listing(&["velstra-projects-p1-volumes-my-data|1073741824|||"]);
        for volume in ["projects/p1/volumes/my-data", "projects/p1/volumes/my/data"] {
            assert!(seen.earlier(volume).is_some(), "{volume}");
        }
        assert_eq!(seen.earlier(DATA), None);
        assert!(seen.volumes().is_empty());
    }

    #[test]
    fn only_a_name_of_this_pool_is_a_volume() {
        let seen = listing(&[
            "velstra+projects+p1+volumes+data|2147483648|||",
            "velstra-projects-p1-volumes-other|1073741824|||",
            "root|1073741824|||",
        ]);
        assert_eq!(seen.volume(DATA).unwrap().gib(), 2);
        assert_eq!(seen.volumes().into_keys().collect::<Vec<_>>(), [DATA]);
        assert_eq!(seen.volume("projects/p1/volumes/other"), None);
        assert_eq!(seen.bytes_taken(), 2 << 30);
    }

    #[test]
    fn every_copy_that_is_read_through_a_volume_is_counted() {
        let seen = listing(&[
            "velstra+projects+p1+volumes+data|1073741824|||",
            "velstrasnap+projects+p1+volumes+data+snapshots+s-1|1073741824|velstra+projects+p1+volumes+data||",
            "by-hand|1073741824|velstra+projects+p1+volumes+data||",
            "other|1073741824|root||",
            // A thin one, whose volume is gone.
            "velstrasnap+projects+p1+volumes+gone+snapshots+s1|1073741824|||",
        ]);
        let copies = seen.snapshots();
        let of_data = copies.values().filter(|copy| copy.volume == DATA).count();
        assert_eq!((copies.len(), of_data), (3, 2), "{copies:?}");
        assert!(copies.contains_key("projects/p1/volumes/data/snapshots/s-1"));
        assert!(copies.contains_key("projects/p1/volumes/gone/snapshots/s1"));
        assert!(seen.has_snapshots(&lv_name(DATA)));
        assert!(!seen.has_snapshots("other"));
    }

    #[test]
    fn a_listing_that_cannot_be_read_is_not_an_empty_one() {
        for line in ["velstra+a", "velstra+a|1.00g|||", "a b c"] {
            Listing::parse(line).unwrap_err();
        }
    }
}
