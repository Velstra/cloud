//! Whose a place is.
//!
//! A pool names what it keeps after the volume, each in its own way: a file, a
//! logical volume, an RBD image. So a place says which volume it is, and a node
//! can tell without being told about volumes. It opens a volume at the volume's
//! own place and at no other, for a disk that is attached and for the one a
//! guest boots from.
//!
//! What a place does not say is whether the pool is the right one: the same name
//! in another pool passes. That is a copy of the same volume and never another
//! volume, because the whole of the name is compared.

use velstra_cloud_model::{
    meta::ResourceName,
    resources::{Attachment, AttachmentSpec},
};

use crate::{ceph_access, ceph_pool, hostfs, lvm_pool};

/// The volume a place is of, if it is one a pool makes.
pub fn volume_at(place: &str) -> Option<String> {
    let volume = if let Some(rbd) = ceph_access::split(place) {
        ceph_pool::from_rbd_name(rbd.image)
    } else if let Some(device) = place.strip_prefix("/dev/") {
        let (_group, lv) = device.split_once('/')?;
        lvm_pool::volume_of(lv)?
    } else {
        let (_, file) = place.strip_prefix('/')?.rsplit_once('/')?;
        hostfs::unslug(file.strip_suffix(".qcow2")?)
    };
    let name = ResourceName::parse(&volume).ok()?;
    (name.collection() == "volumes").then_some(volume)
}

/// Whether a guest may have `volume` open at `place`, or why not. Not with the
/// place: a tenant has no use for it.
pub fn may_open(instance: &str, volume: &str, place: &str) -> Result<(), String> {
    let are_beside = match (ResourceName::parse(instance), ResourceName::parse(volume)) {
        (Ok(instance), Ok(volume)) => instance.is_beside(&volume),
        _ => false,
    };
    if !are_beside {
        return Err(format!(
            "{volume} is not a volume of the guest's own project, so it is not opened"
        ));
    }
    if volume_at(place).as_deref() != Some(volume) {
        return Err(format!(
            "the place given for {volume} is not the one its pool keeps it at, so nothing is \
             opened"
        ));
    }
    Ok(())
}

/// The same for what an attachment says, which is of that project as well.
pub fn may_attach(attachment: &Attachment) -> Result<(), String> {
    let AttachmentSpec {
        volume,
        instance,
        at,
        ..
    } = &attachment.spec;
    let is_beside = ResourceName::parse(instance)
        .is_ok_and(|instance| attachment.meta.name.is_beside(&instance));
    if !is_beside {
        return Err(format!(
            "{instance} is not a guest of this attachment's project, so nothing is opened"
        ));
    }
    may_open(instance, volume, at).inspect_err(|_| {
        tracing::warn!(%instance, %volume, place = %at, "this is not opened for the guest");
    })
}

#[cfg(test)]
mod tests {
    use velstra_cloud_model::{
        meta::{Meta, Placement},
        resources::AttachmentStatus,
    };

    use super::*;

    const GUEST: &str = "projects/p1/instances/i1";

    /// Where each kind of pool keeps `volume`, by the pools' own functions.
    fn places(volume: &str) -> [String; 3] {
        [
            format!("/srv/pool/{}.qcow2", hostfs::slug(volume)),
            format!("/dev/vg0/{}", lvm_pool::lv_name(volume)),
            format!("rbd:tenant-volumes/{}", ceph_pool::rbd_name(volume)),
        ]
    }

    #[test]
    fn a_place_says_which_volume_it_is() {
        for volume in [
            "projects/p1/volumes/a",
            "projects/p1/volumes/a-b",
            "projects/a-volumes-b/volumes/c.qcow2",
            "projects/p.1/volumes/x-volumes-y",
        ] {
            for place in places(volume) {
                assert_eq!(volume_at(&place).as_deref(), Some(volume), "{place}");
            }
        }
    }

    /// Names that hold one another, in both directions, and in every pool.
    #[test]
    fn a_volume_is_opened_at_its_own_place_only() {
        let volumes = [
            "projects/p1/volumes/a",
            "projects/p1/volumes/a-b",
            "projects/p1/volumes/b",
            "projects/p1/volumes/a.b",
            "projects/p1-volumes-a/volumes/b",
            "projects/p1/volumes/volumes",
            "projects/p1/volumes/a.qcow2",
            "projects/p11/volumes/a",
            "projects/p2/volumes/a",
        ];
        for wanted in volumes.iter().filter(|v| v.starts_with("projects/p1/")) {
            for given in volumes {
                for place in places(given) {
                    let may = may_open(GUEST, wanted, &place);
                    assert_eq!(
                        may.is_ok(),
                        *wanted == given,
                        "{wanted} at {place}: {may:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn what_no_pool_makes_is_no_place() {
        let slug = "projects~p1~volumes~a";
        let lv = "velstra+projects+p1+volumes+a";
        for place in [
            String::new(),
            "/".into(),
            "/etc/shadow".into(),
            "/dev/sda".into(),
            format!("/dev/{lv}"),
            format!("/dev/mapper/vg0-{lv}"),
            format!("/dev/vg0/{lv}/x"),
            format!("/dev/vg0/{slug}.qcow2"),
            format!("/srv/pool/{lv}"),
            format!("/srv/pool/{slug}"),
            format!("/srv/pool/{slug}.qcow2.partial"),
            format!("/srv/pool/{slug}.qcow2/x"),
            format!("srv/pool/{slug}.qcow2"),
            format!("/srv/pool/snapshots/{slug}~snapshots~s1.qcow2"),
            "/dev/vg0/velstrasnap+projects+p1+volumes+a+snapshots+s1".into(),
            "/dev/vg0/velstragrow+projects+p1+volumes+a".into(),
            format!("rbd:{slug}"),
            format!("rbd:/{slug}"),
            format!("rbd:volumes/{slug}@s1"),
            format!("rbd:volumes/other/{slug}"),
            "rbd:volumes/projects~p1~instances~a".into(),
        ] {
            assert_eq!(volume_at(&place), None, "{place}");
            may_open(GUEST, "projects/p1/volumes/a", &place).unwrap_err();
        }
    }

    #[test]
    fn an_attachment_and_what_it_joins_are_of_one_project() {
        let attachment = |of: &str, guest: &str, volume: &str| {
            let of = ResourceName::parse(&format!("projects/{of}/attachments/a")).unwrap();
            let volume = format!("projects/{volume}/volumes/v");
            let spec = AttachmentSpec {
                at: places(&volume)[0].clone(),
                instance: format!("projects/{guest}/instances/i"),
                volume,
                ..Default::default()
            };
            Attachment::new(
                Meta::new(of, Placement::new("eu", "c")),
                spec,
                AttachmentStatus::default(),
            )
        };
        may_attach(&attachment("p1", "p1", "p1")).unwrap();
        for (of, guest, volume) in [("p1", "p1", "p2"), ("p1", "p2", "p1"), ("p1", "p2", "p2")] {
            may_attach(&attachment(of, guest, volume)).unwrap_err();
        }
    }
}
