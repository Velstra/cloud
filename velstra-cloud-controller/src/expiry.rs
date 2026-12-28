//! Letting go of what the platform made and nobody needs any more.
//!
//! A copy that has expired and the port of a guest that is gone go the way they go
//! when a person deletes them: the object is marked, whoever has the bytes or the wire
//! gives them back, and only then is it taken away. Nor does a copy go while a volume
//! is made from it, which is what the API answers a person as well.

use velstra_cloud_model::{
    meta::{ResourceName, Timestamp},
    resources::{Resource, VolumeSpec, VolumeStatus},
    unread::{Told, Unread},
};
use velstra_cloud_store::TypedStore;

use crate::Result;

/// The same object on its way out, held until `finalizer` is given back.
pub(crate) fn leaving<S: Clone, T: Clone>(
    object: &Resource<S, T>,
    finalizer: &str,
) -> Resource<S, T> {
    let mut next = object.clone();
    next.meta.deleted_at = Some(Timestamp::now());
    next.meta.add_finalizer(finalizer);
    next
}

/// Which kind of copy is asked about.
#[derive(Clone, Copy)]
pub(crate) enum Copies {
    Snapshots,
    Backups,
}

impl Copies {
    fn named_by(self, volume: &VolumeSpec) -> Option<&String> {
        match self {
            Self::Snapshots => volume.source_snapshot.as_ref(),
            Self::Backups => volume.source_backup.as_ref(),
        }
    }

    fn field(self) -> &'static str {
        match self {
            Self::Snapshots => "spec/source_snapshot",
            Self::Backups => "spec/source_backup",
        }
    }
}

/// The copies that volumes are made from.
pub(crate) struct Sources {
    copies: Copies,
    named: Vec<String>,
    unread: Vec<Unread>,
}

impl Sources {
    pub(crate) async fn read(
        volumes: &TypedStore<VolumeSpec, VolumeStatus>,
        copies: Copies,
    ) -> Result<Self> {
        let all = volumes.list_accounted().await?;
        let named = all.objects.iter();
        Ok(Self {
            copies,
            named: named
                .filter_map(|volume| copies.named_by(&volume.spec).cloned())
                .collect(),
            unread: all.unreadable,
        })
    }

    /// Whether a volume is made from this copy, or may be: one that cannot be read may
    /// name any copy of its project.
    pub(crate) fn may_have(&self, copy: &ResourceName) -> bool {
        let name = copy.to_string();
        self.named.contains(&name)
            || self
                .unread
                .iter()
                .any(|volume| match volume.text(self.copies.field()) {
                    Told::Is(source) => source == name,
                    Told::Nothing => false,
                    Told::Unknown => volume.is_beside(&name),
                })
    }
}

/// What a schedule says of itself, with the expired copies that stay.
pub(crate) fn active(kept: usize) -> String {
    match kept {
        0 => "Schedule active.".to_string(),
        1 => "Schedule active. 1 expired copy stays while a volume is made from it.".to_string(),
        n => format!("Schedule active. {n} expired copies stay while a volume is made from them."),
    }
}
