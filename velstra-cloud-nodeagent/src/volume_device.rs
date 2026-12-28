//! How a volume is plugged into a QEMU guest.
//!
//! There are three moments at which this matters, and one list for all of them:
//! when a volume is attached to a guest that runs, when the node says how it is
//! plugged in, and when the guest is moved and its next QEMU is started with the
//! same device. A setting that belongs to a volume's device goes into
//! [`SETTINGS`]. From there it is reported, compared and made again; what is
//! only added to the commands here is refused by a test.
//!
//! What a guest has is asked of its QEMU and never concluded from what this
//! agent would do. So a volume that was plugged in by an earlier agent arrives
//! as it is.

use std::path::Path;

use serde_json::{Map, Value, json};
use velstra_cloud_model::carried::{DeviceOptions, READ_ONLY};

use crate::{
    ceph_access::{self, CephAccess},
    disk_image,
    host::{HostError, Result},
    hostfs,
    options::checked_path,
};

/// The driver of the device. Not a setting: a guest cannot keep its disk and get
/// another one.
const DRIVER: &str = "virtio-blk-pci";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    /// The PCI slot and function, `06.0`. QEMU gives it back as one number.
    Slot,
    Number,
    Switch,
    Word,
    /// The name of something else in the same QEMU. None is made for a volume, so
    /// a device that has one cannot be made again.
    Nothing,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Part {
    /// What the guest sees.
    Device,
    /// How the machine keeps what is written: `query-block` says it.
    Storage,
}

/// Everything that makes a volume's device what it is, by QEMU's names.
const SETTINGS: [(&str, Part, Kind); 25] = [
    ("addr", Part::Device, Kind::Slot),
    ("serial", Part::Device, Kind::Word),
    ("logical_block_size", Part::Device, Kind::Number),
    ("physical_block_size", Part::Device, Kind::Number),
    ("min_io_size", Part::Device, Kind::Number),
    ("opt_io_size", Part::Device, Kind::Number),
    ("discard", Part::Device, Kind::Switch),
    ("discard_granularity", Part::Device, Kind::Number),
    ("max-discard-sectors", Part::Device, Kind::Number),
    ("write-zeroes", Part::Device, Kind::Switch),
    ("max-write-zeroes-sectors", Part::Device, Kind::Number),
    ("write-cache", Part::Device, Kind::Word),
    ("config-wce", Part::Device, Kind::Switch),
    ("share-rw", Part::Device, Kind::Switch),
    ("rerror", Part::Device, Kind::Word),
    ("werror", Part::Device, Kind::Word),
    ("num-queues", Part::Device, Kind::Number),
    ("queue-size", Part::Device, Kind::Number),
    ("seg-max-adjust", Part::Device, Kind::Switch),
    ("packed", Part::Device, Kind::Switch),
    ("iothread", Part::Device, Kind::Nothing),
    (READ_ONLY, Part::Storage, Kind::Switch),
    ("cache.direct", Part::Storage, Kind::Switch),
    ("cache.no-flush", Part::Storage, Kind::Switch),
    ("detect-zeroes", Part::Storage, Kind::Word),
];

/// What a volume is plugged in with when it is attached. The rest is QEMU's own
/// choice, which it is asked for afterwards.
pub fn when_attached(read_only: bool) -> DeviceOptions {
    [(READ_ONLY.to_string(), read_only.to_string())].into()
}

/// What `query-block` and `qom-get` are asked for.
pub fn settings_of_the_device() -> impl Iterator<Item = &'static str> {
    SETTINGS
        .iter()
        .filter(|(_, part, _)| *part == Part::Device)
        .map(|(name, ..)| *name)
}

/// The id a volume's device has in QEMU.
pub fn device_id(volume: &str) -> String {
    hostfs::qmp_id(volume)
}

/// Where the device of a volume that was attached is, for `qom-get`.
pub fn path_of(volume: &str) -> String {
    format!("/machine/peripheral/{}", device_id(volume))
}

/// The same for commands about its storage. They take the part of the device that
/// has the disk, and refuse the device itself.
pub fn storage_path_of(volume: &str) -> String {
    format!("{}/virtio-backend", path_of(volume))
}

/// QEMU block node names are limited to 31 bytes. Keep short historical IDs
/// stable and use a deterministic digest for longer resource names.
pub fn block_node_name(volume: &str) -> String {
    use sha2::{Digest, Sha256};
    let id = device_id(volume);
    if id.len() <= 31 {
        id
    } else {
        let hex: String = Sha256::digest(volume.as_bytes())
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        format!("v{hex}")[..31].to_string()
    }
}

/// `device_add`, or `-device` of a receiver.
pub fn device(volume: &str, options: &DeviceOptions) -> Result<Value> {
    let mut device = Map::new();
    device.insert("driver".into(), DRIVER.into());
    device.insert("drive".into(), block_node_name(volume).into());
    device.insert("id".into(), device_id(volume).into());
    for (name, part, kind, text) in known(volume, options)? {
        if part == Part::Device
            && let Some(value) = value_of(volume, name, kind, text)?
        {
            device.insert(name.into(), value);
        }
    }
    Ok(Value::Object(device))
}

/// `blockdev-add`, or `-blockdev` of a receiver, for a volume at `at`.
pub fn storage(
    ceph: &CephAccess,
    volume: &str,
    at: &str,
    options: &DeviceOptions,
) -> Result<Value> {
    let file = match ceph_access::split(at) {
        Some(rbd) => ceph.blockdev(&rbd),
        None => {
            let at = checked_path(Path::new(at))?;
            // `file` is for regular files and refuses a device.
            let is_device = at.starts_with("/dev/");
            json!({ "driver": if is_device { "host_device" } else { "file" }, "filename": at })
        }
    };
    let mut storage = json!({
        "node-name": block_node_name(volume),
        "driver": disk_image::name(disk_image::volume_format(at)),
        "file": file,
    });
    for (name, part, kind, text) in known(volume, options)? {
        if part == Part::Storage
            && let Some(value) = value_of(volume, name, kind, text)?
        {
            match name.split_once('.') {
                Some((group, name)) => storage[group][name] = value,
                None => storage[name] = value,
            }
        }
    }
    Ok(storage)
}

/// What one setting of the device is, from the answer to `qom-get`.
pub fn read_device(name: &str, answer: &Value) -> Option<String> {
    let (_, _, kind) = SETTINGS.iter().find(|(known, ..)| *known == name)?;
    text_of(*kind, answer)
}

/// The settings of its storage, from its entry in `query-block`.
pub fn read_storage(block: &Value) -> DeviceOptions {
    let inserted = &block["inserted"];
    let said = [
        (READ_ONLY, &inserted["ro"]),
        ("cache.direct", &inserted["cache"]["direct"]),
        ("cache.no-flush", &inserted["cache"]["no-flush"]),
        ("detect-zeroes", &inserted["detect_zeroes"]),
    ];
    said.into_iter()
        .filter_map(|(name, answer)| Some((name.to_string(), read_device(name, answer)?)))
        .collect()
}

type Known<'a> = (&'static str, Part, Kind, &'a str);

/// The settings with what this agent knows about them. One it does not know was
/// given to the device by a newer agent, and leaving it out would make another one.
fn known<'a>(volume: &str, options: &'a DeviceOptions) -> Result<Vec<Known<'a>>> {
    let known = options.iter().map(|(name, text)| {
        let setting = SETTINGS.iter().find(|(known, ..)| known == name);
        let Some((name, part, kind)) = setting else {
            return Err(HostError::failed(format!(
                "{volume} is plugged in with {name:?}, which the agent of this node does not know. \
                 Update it"
            )));
        };
        Ok((*name, *part, *kind, text.as_str()))
    });
    known.collect()
}

fn value_of(volume: &str, name: &str, kind: Kind, text: &str) -> Result<Option<Value>> {
    let value = match kind {
        Kind::Slot => slot(text).map(|_| Value::from(text)),
        Kind::Number => text.parse::<u64>().ok().map(Value::from),
        Kind::Switch => text.parse::<bool>().ok().map(Value::from),
        Kind::Word => (!text.contains(char::is_control)).then(|| Value::from(text)),
        Kind::Nothing if text.is_empty() => return Ok(None),
        Kind::Nothing => None,
    };
    value.map(Some).ok_or_else(|| {
        HostError::failed(format!(
            "{volume} is plugged in with {name}={text:?}, which this node cannot give a device"
        ))
    })
}

fn text_of(kind: Kind, answer: &Value) -> Option<String> {
    match kind {
        Kind::Slot => {
            let at = answer.as_u64().filter(|at| *at < 256)?;
            Some(format!("{:02x}.{}", at >> 3, at & 7))
        }
        Kind::Number => answer.as_u64().map(|number| number.to_string()),
        Kind::Switch => answer.as_bool().map(|is_on| is_on.to_string()),
        Kind::Word | Kind::Nothing => answer.as_str().map(str::to_string),
    }
}

fn slot(text: &str) -> Option<(u8, u8)> {
    let (device, function) = text.split_once('.')?;
    let device = u8::from_str_radix(device, 16).ok().filter(|d| *d < 32)?;
    let function = function.parse().ok().filter(|f| *f < 8)?;
    Some((device, function))
}

#[cfg(test)]
mod tests {
    use super::*;

    const VOLUME: &str = "projects/p1/volumes/data";
    const AT: &str = "/srv/pool/projects~p1~volumes~data.qcow2";

    /// What QEMU 10.0 says of a volume that was attached with nothing but its
    /// defaults, as far as it is in the list.
    fn asked(name: &str) -> Value {
        match name {
            "addr" => json!(48),
            "serial" | "iothread" => json!(""),
            "logical_block_size" | "physical_block_size" => json!(512),
            "min_io_size" | "opt_io_size" => json!(0),
            "discard_granularity" => json!(4294967295u64),
            "max-discard-sectors" | "max-write-zeroes-sectors" => json!(4194303),
            "num-queues" => json!(2),
            "queue-size" => json!(256),
            "write-cache" | "rerror" | "werror" => json!("auto"),
            "share-rw" | "packed" => json!(false),
            "discard" | "write-zeroes" | "config-wce" | "seg-max-adjust" => json!(true),
            other => panic!("{other} is new in the list: say here what QEMU answers"),
        }
    }

    fn reported() -> DeviceOptions {
        let device = settings_of_the_device()
            .map(|name| (name.to_string(), read_device(name, &asked(name)).unwrap()));
        let block = json!({"inserted": {
            "ro": true,
            "cache": {"writeback": true, "direct": false, "no-flush": false},
            "detect_zeroes": "off",
        }});
        device.chain(read_storage(&block)).collect()
    }

    /// Every setting is reported, and every one is in what a receiver is started
    /// with. A new one fails here until it is.
    #[test]
    fn a_receiver_gets_every_setting_that_is_reported() {
        let options = reported();
        assert_eq!(options.len(), SETTINGS.len());
        let device = device(VOLUME, &options).unwrap();
        let storage = storage(&CephAccess::default(), VOLUME, AT, &options).unwrap();
        for (name, part, kind) in SETTINGS {
            let given = match (part, name.split_once('.')) {
                (Part::Device, _) => &device[name],
                (Part::Storage, Some((group, name))) => &storage[group][name],
                (Part::Storage, None) => &storage[name],
            };
            let given = match given {
                Value::String(text) => text.clone(),
                Value::Null => String::new(),
                other => other.to_string(),
            };
            assert_eq!(given, options[name], "{name}");
            assert!(!given.is_empty() || matches!(kind, Kind::Word | Kind::Nothing));
        }
        assert_eq!(device["addr"], "06.0");
        assert_eq!(storage["read-only"], true);
    }

    /// Nothing gets into the commands around the list.
    #[test]
    fn what_is_not_in_the_list_is_not_given_to_a_device() {
        let options = reported();
        let named = |name: &str| SETTINGS.iter().any(|(known, ..)| *known == name);
        let device = device(VOLUME, &options).unwrap();
        for name in device.as_object().unwrap().keys() {
            let identifies = ["driver", "drive", "id"].contains(&name.as_str());
            assert!(identifies || named(name), "{name}");
        }
        let storage = storage(&CephAccess::default(), VOLUME, AT, &options).unwrap();
        for (name, value) in storage.as_object().unwrap() {
            let is_group = name == "cache"
                && value
                    .as_object()
                    .unwrap()
                    .keys()
                    .all(|k| named(&format!("cache.{k}")));
            let identifies = ["node-name", "driver", "file"].contains(&name.as_str());
            assert!(identifies || is_group || named(name), "{name}");
        }
    }

    #[test]
    fn a_device_that_cannot_be_made_again_is_refused() {
        for (name, text) in [
            ("invented-later", "1"),
            ("iothread", "io1"),
            ("addr", "6"),
            ("addr", "40.0"),
            ("addr", "06.0,drive=root"),
            ("queue-size", "many"),
            ("discard", "on"),
            ("serial", "a\nb"),
        ] {
            let options = [(name.to_string(), text.to_string())].into();
            let said = device(VOLUME, &options).unwrap_err().to_string();
            assert!(said.contains(VOLUME) && said.contains(name), "{said}");
        }
    }

    #[test]
    fn a_volume_is_opened_as_the_storage_it_is_on() {
        let ceph = CephAccess::default();
        for (at, driver, format) in [
            ("/srv/pool/projects~p1~volumes~d.qcow2", "file", "qcow2"),
            (
                "/dev/vg0/velstra-projects-p1-volumes-d",
                "host_device",
                "raw",
            ),
            (
                "/dev/vg0/velstra-projects-p1-volumes-d.qcow2",
                "host_device",
                "raw",
            ),
            ("rbd:volumes/projects~p1~volumes~d", "rbd", "raw"),
        ] {
            for options in [when_attached(true), reported()] {
                let sent = storage(&ceph, VOLUME, at, &options).unwrap();
                assert_eq!(sent["driver"], format, "{at}");
                assert_eq!(sent["file"]["driver"], driver, "{at}");
                assert_eq!(sent["read-only"], true);
                assert_eq!(sent["node-name"], "projects_p1_volumes_data");
            }
        }
    }
}
