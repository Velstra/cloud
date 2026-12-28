use super::*;
use crate::{
    Resource,
    meta::{Meta, Placement, ResourceName, Timestamp},
    reach::OnlyOn,
    resources::{AttachmentSpec, AttachmentStatus, InstanceSpec, InstanceStatus},
};

const DATA: &str = "projects/p1/volumes/data";
const LOGS: &str = "projects/p1/volumes/logs";
const ROOT: &str = "projects/p1/volumes/root";
const GUEST: &str = "projects/p1/instances/i1";

fn meta(name: &str) -> Meta {
    let mut meta = Meta::new(
        ResourceName::parse(name).unwrap(),
        Placement::new("eu", "cell-1"),
    );
    meta.generation = 3;
    meta
}

fn guest() -> Instance {
    let spec = InstanceSpec {
        boot_volume: ROOT.into(),
        ..Default::default()
    };
    Resource::new(meta(GUEST), spec, InstanceStatus::default())
}

fn options(slot: &str) -> DeviceOptions {
    [("addr", slot), (READ_ONLY, "false")]
        .map(|(name, value)| (name.to_string(), value.to_string()))
        .into()
}

fn at(volume: &str) -> String {
    format!("/srv/pool/{}.qcow2", volume.replace('/', "~"))
}

fn attached(volume: &str, slot: &str) -> Attachment {
    let id = volume.rsplit('/').next().unwrap();
    let spec = AttachmentSpec {
        volume: volume.into(),
        instance: GUEST.into(),
        node: "node-a".into(),
        at: at(volume),
        ..Default::default()
    };
    let status = AttachmentStatus {
        observed_generation: 3,
        attached: true,
        node: Some("node-a".into()),
        device_options: options(slot),
        ..Default::default()
    };
    Resource::new(meta(&format!("projects/p1/attachments/{id}")), spec, status)
}

fn held(all: &[Attachment]) -> BTreeMap<String, Held> {
    let held = all.iter().map(|a| {
        let held = Held {
            at: a.spec.at.clone(),
            device_options: a.status.device_options.clone(),
        };
        (a.spec.volume.clone(), held)
    });
    held.collect()
}

fn received(all: &[Arriving]) -> BTreeMap<String, ReceiverVolume> {
    let there = all.iter().map(|a| {
        let volume = ReceiverVolume {
            attachment: a.attachment.clone(),
            device_options: a.device_options.clone(),
        };
        (a.volume.clone(), volume)
    });
    there.collect()
}

/// What the destination opens is what the source agrees to send to.
#[test]
fn a_guest_is_sent_to_a_receiver_with_its_volumes() {
    let all = [
        attached(LOGS, "07.0"),
        attached(ROOT, "03.0"),
        attached(DATA, "06.0"),
    ];
    let opened = to_open(&guest(), "node-a", "node-b", &all, false).unwrap();
    let volumes: Vec<&str> = opened.iter().map(|a| a.volume.as_str()).collect();
    assert_eq!(volumes, [DATA, LOGS], "not the one it boots from");
    let there = received(&opened);
    may_send(&guest(), &held(&all), &all, Some(&there), "node-b", false).unwrap();
}

#[test]
fn a_volume_whose_attachment_changed_is_not_opened() {
    type Change = fn(&mut Attachment);
    let cases: [(&str, Change); 6] = [
        ("being detached", |a| {
            a.meta.deleted_at = Some(Timestamp::now())
        }),
        ("since its attachment was changed", |a| {
            a.meta.generation += 1
        }),
        ("has not reported", |a| {
            a.status.node = Some("node-c".into())
        }),
        ("has not reported", |a| a.status.node = None),
        ("does not say how", |a| a.status.device_options.clear()),
        ("read-only was changed", |a| a.spec.read_only = true),
    ];
    for (why, change) in cases {
        let mut all = [attached(DATA, "06.0"), attached(LOGS, "07.0")];
        change(&mut all[0]);
        let said = to_open(&guest(), "node-a", "node-b", &all, false).unwrap_err();
        assert!(said.contains(why) && said.contains(DATA), "{said}");
    }
    let twice = [attached(DATA, "06.0"), attached(DATA, "07.0")];
    to_open(&guest(), "node-a", "node-b", &twice, false).unwrap_err();
}

/// One that is open nowhere does not hold the guest back, whatever becomes of it.
#[test]
fn a_volume_that_is_not_plugged_in_is_nobodys_to_wait_for() {
    for is_deleting in [false, true] {
        let mut waits = attached(DATA, "06.0");
        waits.status = AttachmentStatus::default();
        waits.meta.deleted_at = is_deleting.then(Timestamp::now);
        let all = [waits, attached(LOGS, "07.0")];
        let opened = to_open(&guest(), "node-a", "node-b", &all, false).unwrap();
        assert_eq!(opened.len(), 1);
        let there = received(&opened);
        let here = held(&all[1..]);
        may_send(&guest(), &here, &all, Some(&there), "node-b", false).unwrap();
    }
}

#[test]
fn a_guest_is_not_sent_to_a_receiver_that_is_not_the_same() {
    type Change =
        fn(&mut BTreeMap<String, Held>, &mut [Attachment], &mut BTreeMap<String, ReceiverVolume>);
    let cases: [(&str, Change); 8] = [
        ("any more", |here, _, _| {
            here.remove(DATA);
        }),
        ("does not have", |_, _, there| {
            there.remove(DATA);
        }),
        ("addr is 06.0 here and 09.0 there", |_, _, there| {
            let options = &mut there.get_mut(DATA).unwrap().device_options;
            options.insert("addr".into(), "09.0".into());
        }),
        ("addr is 06.0 here and not known there", |_, _, there| {
            there.get_mut(DATA).unwrap().device_options.remove("addr");
        }),
        ("anew", |_, all, _| all[0].meta.uid = "another".into()),
        ("being detached", |_, all, _| {
            all[0].meta.deleted_at = Some(Timestamp::now());
        }),
        ("another place", |here, _, _| {
            here.get_mut(DATA).unwrap().at = "/elsewhere".into();
        }),
        ("does not say how", |here, _, _| {
            here.get_mut(DATA).unwrap().device_options.clear();
        }),
    ];
    for (why, change) in cases {
        let mut all = [attached(DATA, "06.0"), attached(LOGS, "07.0")];
        let mut there = received(&to_open(&guest(), "node-a", "node-b", &all, false).unwrap());
        let mut here = held(&all);
        change(&mut here, &mut all, &mut there);
        let said = may_send(&guest(), &here, &all, Some(&there), "node-b", false).unwrap_err();
        assert!(said.contains(why) && said.contains(DATA), "{said}");
    }
}

/// From then on it is detached where the guest arrives: neither node could take it
/// from the guest in between.
#[test]
fn what_is_detached_once_the_guest_is_sent_goes_along() {
    let mut all = [attached(DATA, "06.0")];
    let there = received(&to_open(&guest(), "node-a", "node-b", &all, false).unwrap());
    all[0].meta.deleted_at = Some(Timestamp::now());
    let may = |has_begun| {
        let here = held(&all);
        may_send(&guest(), &here, &all, Some(&there), "node-b", has_begun)
    };
    may(false).unwrap_err();
    may(true).unwrap();
    // Nor is it missing from a receiver that has to be made again.
    to_open(&guest(), "node-a", "node-b", &all, false).unwrap_err();
    let again = to_open(&guest(), "node-a", "node-b", &all, true).unwrap();
    assert_eq!(received(&again), there);
}

/// A receiver that knows more than this agent does is no reason to stay.
#[test]
fn a_newer_receiver_may_say_more() {
    let all = [attached(DATA, "06.0")];
    let mut there = received(&to_open(&guest(), "node-a", "node-b", &all, false).unwrap());
    let options = &mut there.get_mut(DATA).unwrap().device_options;
    options.insert("invented-later".into(), "yes".into());
    may_send(&guest(), &held(&all), &all, Some(&there), "node-b", false).unwrap();
}

#[test]
fn an_agent_that_says_nothing_gets_only_a_guest_without_volumes() {
    let all = [attached(DATA, "06.0")];
    let said = may_send(&guest(), &held(&all), &all, None, "node-b", false).unwrap_err();
    assert!(said.contains(DATA) && said.contains("Reboot"), "{said}");
    let root = [attached(ROOT, "03.0")];
    may_send(&guest(), &held(&root), &root, None, "node-b", false).unwrap();
}

/// A machine that does not reach the pool may have something else of that name at the
/// same place. That is asked before a receiver is made, and of the boot disk as well.
#[test]
fn a_guest_does_not_follow_to_where_its_volumes_are_not() {
    for tied in [DATA, ROOT] {
        let mut all = [attached(DATA, "05.0"), attached(ROOT, "04.0")];
        let its = all.iter_mut().find(|a| a.spec.volume == tied).unwrap();
        its.spec.only_on = Some(OnlyOn {
            pool: "pools/local".into(),
            node: "node-a".into(),
        });
        let why = to_open(&guest(), "node-a", "node-b", &all, false).unwrap_err();
        for name in [tied, "pools/local", "node-a", "node-b"] {
            assert!(why.contains(name), "{why}");
        }
        may_follow(&guest(), &all, "node-a").unwrap();
        // It is under way, and nothing is ended for this any more.
        to_open(&guest(), "node-a", "node-b", &all, true).unwrap();

        // Not one that goes, nor one that is not open yet and stays.
        for a in &mut all {
            a.status.attached = false;
        }
        may_follow(&guest(), &all, "node-b").unwrap_err();
        for a in &mut all {
            a.meta.deleted_at = Some(Timestamp(1));
        }
        may_follow(&guest(), &all, "node-b").unwrap();
    }
}
