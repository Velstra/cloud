//! Every field of every resource survives its own wire.
//!
//! The conversion between the model's `snake_case` and the contract's
//! `camelCase` is a *guess* in one direction: `hugepages1gi` and `l3Vni` are the
//! same shape on the wire and came from different names. The guess is documented
//! and correct for both — and it is a guess, so the only honest defence is to
//! run every name the model actually has through it.
//!
//! This is what caught `l3_vni` coming back as `l_3_vni`, which meant a router
//! could not be written back from the shape it was read in. It had been that way
//! since routers were added, and nothing noticed because no client sends a
//! status.

use std::collections::BTreeSet;

use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use velstra_cloud_model::{
    ceph::{BlockDevice, CephClusterSpec, CephClusterStatus, DeviceUse, NodeCeph, OsdSpec},
    enrollment::{EnrollmentSpec, EnrollmentStatus, Reported},
    identity::{
        CredentialSpec, CredentialStatus, SessionSpec, SessionStatus, UserSpec, UserStatus,
    },
    installed::{InstallKind, Installed},
    migration::{MigrationSpec, MigrationStatus},
    release::{Artefact, ReleaseSpec, ReleaseStatus, Wanted},
    resources::*,
    rollout::{NodePhase, NodeProgress, RolloutPhase, RolloutSpec, RolloutStatus},
};
use velstra_cloud_wire::KEYED_BY_NAME;

fn is_keyed_by_name(field: &str) -> bool {
    KEYED_BY_NAME
        .iter()
        .any(|known| field == *known || field == velstra_cloud_wire::to_camel(known))
}

/// The wire's own promise: what goes out comes back.
fn survives<T: Serialize + DeserializeOwned + PartialEq + std::fmt::Debug>(what: &str, value: T) {
    let json = serde_json::to_value(&value).expect("serialises");
    let wire = velstra_cloud_wire::to_wire(json.clone());

    // Every key on the wire is camelCase. A snake_case key that leaked through
    // is a field a client is told about in a spelling the contract does not use.
    assert_no_underscores(what, &wire, "");

    let back = velstra_cloud_wire::from_wire(wire);
    assert_eq!(
        back, json,
        "{what}: the wire did not give back what it was given"
    );
    let parsed: T = serde_json::from_value(back)
        .unwrap_or_else(|e| panic!("{what}: cannot be read back from its own wire: {e}"));
    assert_eq!(parsed, value, "{what}: round-tripped into something else");
}

fn assert_no_underscores(what: &str, value: &Value, path: &str) {
    match value {
        Value::Object(map) => {
            for (key, child) in map {
                assert!(
                    !key.contains('_'),
                    "{what}: {path}{key} reaches the wire in snake_case"
                );
                let path = format!("{path}{key}.");
                // Labels and other free-form maps hold keys a person chose, and
                // `cost_center` is theirs to spell. Only *field* names are the
                // contract's.
                match child {
                    Value::Object(named) if is_keyed_by_name(key) => named
                        .values()
                        .for_each(|child| assert_no_underscores(what, child, &path)),
                    _ => assert_no_underscores(what, child, &path),
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                assert_no_underscores(what, item, path);
            }
        }
        _ => {}
    }
}

/// A volume with option names as a hypervisor spells them: with every sign that means
/// something in a field name.
fn plugged_in() -> velstra_cloud_model::migration::ReceiverVolume {
    velstra_cloud_model::migration::ReceiverVolume {
        attachment: "7c9e".into(),
        device_options: [
            ("max-discard-sectors", "1"),
            ("rerror", "auto"),
            ("discard_granularity", "512"),
            ("logicalBlockSize", "512"),
            ("x2apic", "on"),
            ("name", "disk"),
            ("revision", "3"),
        ]
        .map(|(name, value)| (name.to_string(), value.to_string()))
        .into(),
    }
}

#[test]
fn what_is_keyed_by_a_name_keeps_that_name() {
    let volume = "projects/p1/volumes/v2data";
    let status = MigrationStatus {
        receiver_volumes: Some([(volume.into(), plugged_in())].into()),
        ..MigrationStatus::default()
    };

    let wire = velstra_cloud_wire::to_wire(serde_json::to_value(&status).unwrap());

    // The field is spelled as the contract does it, and so are the fields below the name.
    let sent = &wire["receiverVolumes"][volume];
    assert_eq!(sent["attachment"], "7c9e", "{wire}");
    assert_eq!(sent["deviceOptions"]["discard_granularity"], "512");
    let back = velstra_cloud_wire::from_wire(wire);
    assert_eq!(back["receiver_volumes"][volume]["attachment"], "7c9e");
}

/// Every map there is, with keys that would each be spelled anew if they were taken for
/// the name of a field.
#[test]
fn no_map_has_its_keys_touched_in_either_direction() {
    let keys = [
        "projects/p1/volumes/v2data",
        "x2apic",
        "logicalBlockSize",
        "discard_granularity",
        "max-discard-sectors",
        "cache.no-flush",
        "Team_1a/costCenter-9z",
        "name",
        "revision",
        "labels",
    ];
    for map in KEYED_BY_NAME {
        let texts: Value = keys
            .map(|key| (key.to_string(), json!("7")))
            .into_iter()
            .collect();
        let messages: Value = keys
            .map(|key| (key.to_string(), json!({ "taken_up": 7 })))
            .into_iter()
            .collect();
        for value in [texts, messages] {
            let model = json!({ "status": { map: value } });

            let wire = velstra_cloud_wire::to_wire(model.clone());

            let sent = &wire["status"][velstra_cloud_wire::to_camel(map)];
            for key in keys {
                assert!(sent.get(key).is_some(), "{map}: {key} is not in {sent}");
            }
            assert_eq!(velstra_cloud_wire::from_wire(wire), model, "{map}");
        }
    }
}

/// A map that is added to the contract has to be named in the wire, or its keys are
/// spelled anew on the way.
#[test]
fn every_map_of_the_contract_is_known_to_be_one() {
    // The message around a map is not on the JSON wire: there the field is the map.
    const IN_JSON: [(&str, &str); 1] = [("volumes", "receiver_volumes")];
    let proto = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../velstra-cloud-proto/proto/velstra/cloud/v1/cloud.proto");
    let proto = std::fs::read_to_string(proto).unwrap();

    let maps: BTreeSet<&str> = proto
        .lines()
        .filter_map(|line| line.trim().strip_prefix("map<")?.split_once('>'))
        .filter_map(|(_, field)| field.split_whitespace().next())
        .map(|field| {
            let in_json = IN_JSON.iter().find(|(message, _)| *message == field);
            in_json.map_or(field, |(_, json)| *json)
        })
        .collect();

    assert_eq!(maps, BTreeSet::from(KEYED_BY_NAME));
}

/// The same for the model, which can have one that the contract does not have yet.
#[test]
fn every_map_of_the_model_is_known_to_be_one() {
    let model = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../velstra-cloud-model/src");
    let mut sources = Vec::new();
    let mut dirs = vec![model];
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                dirs.push(path);
            } else if path.extension().is_some_and(|e| e == "rs") {
                sources.push(std::fs::read_to_string(&path).unwrap());
            }
        }
    }

    let maps: BTreeSet<String> = sources
        .iter()
        .flat_map(|source| map_fields(source, &map_aliases(&sources)))
        .collect();

    assert_eq!(maps, KEYED_BY_NAME.map(str::to_string).into());
}

#[test]
fn a_map_is_found_however_it_is_written_down() {
    let source = "\n\
        pub type Named = BTreeMap<String, u8>;\n\
        #[derive(Clone, Serialize)]\npub struct One {\n    pub plain: String,\n    \
        pub by_alias: Option<Named>,\n    pub broken_line:\n        HashMap<String, u8>,\n}\n\
        #[derive(Serialize)]\nenum Two {\n    Case {\n        in_an_enum: BTreeMap<String, u8>,\n    \
        },\n}\n#[derive(Debug)]\nstruct NotSent {\n    inner: BTreeMap<String, u8>,\n}\n"
        .to_string();

    let found = map_fields(&source, &map_aliases(std::slice::from_ref(&source)));

    assert_eq!(found, ["by_alias", "broken_line", "in_an_enum"]);
}

/// What `pub type X = …Map<…>` calls a map.
fn map_aliases(sources: &[String]) -> Vec<String> {
    sources
        .iter()
        .flat_map(|source| source.lines())
        .filter_map(|line| line.trim_start_matches("pub ").strip_prefix("type "))
        .filter_map(|line| line.split_once(" = "))
        .filter(|(_, kind)| kind.contains("Map<"))
        .map(|(name, _)| name.to_string())
        .collect()
}

/// The fields of the types in this source that serialise, and are a map.
fn map_fields(source: &str, aliases: &[String]) -> Vec<String> {
    let is_map = |kind: &str| {
        let mut words = kind.split(|c: char| !c.is_alphanumeric());
        kind.contains("Map<") || words.any(|word| aliases.iter().any(|alias| alias == word))
    };
    let is_field = |name: &str| name.chars().all(|c| c.is_ascii_lowercase() || c == '_');
    let mut found = Vec::new();
    for item in source.split("\n}\n") {
        // From its derive on: what stands above it is not part of the type.
        let Some(at) = item.rfind("#[derive(") else {
            continue;
        };
        let (derives, fields) = item[at..].split_once(")]").unwrap_or_default();
        if !derives.contains("Serialize") {
            continue;
        }
        // A type that is too long for its line stands on the next one.
        let words = fields.split_whitespace().collect::<Vec<_>>().join(" ");
        for (at, _) in words.match_indices(": ") {
            let name = words[..at].rsplit(' ').next().unwrap_or_default();
            // Up to the next field, or to the end of the type.
            let kind = words[at + 2..].split(": ").next().unwrap_or_default();
            if is_field(name) && is_map(kind) {
                found.push(name.to_string());
            }
        }
    }
    found
}

/// A status with every field set, because a defaulted one skips the fields that
/// are `skip_serializing_if` — which are exactly the ones a round trip can lose
/// without anybody noticing.
#[test]
fn every_resource_survives_its_own_wire() {
    survives(
        "NodeStatus",
        NodeStatus {
            shared_state: false,
            shared_state_id: String::new(),
            local_migration_targets: vec!["node-b".into()],
            reached_at: vec!["10.9.0.2".into()],
            old_disks: Some(vec!["projects/p1/instances/i1".into()]),
            host_networks: vec![velstra_cloud_model::resources::HostNetwork {
                interface: "eth0".into(),
                range: "10.0.0.0/24".into(),
            }],
            vmm: "qemu".into(),
            hypervisor: None,
            datapath: "local-network".into(),
            console_tls: true,
            balancers: vec!["projects/p1/load-balancers/web".into()],
            fetching: Vec::new(),
            pci_devices: Vec::new(),
            observed_generation: 7,
            conditions: vec![],
            capacity: Capacity {
                vcpus: 64,
                memory_mib: 1,
                disk_gib: 2,
                numa_free_mib: vec![3],
                // The field the digit rule was written for.
                hugepages_1gi: 16,
            },
            allocated: Capacity::default(),
            agent_version: "0.1.0".into(),
            installed: Installed {
                kind: InstallKind::Appliance,
                distro: "NixOS 25.11 (Xantusia)".into(),
                version: "0.2.0+20260918.c571d71".into(),
                slot: "a".into(),
            },
            console_endpoint: "10.0.0.7:8447".into(),
            last_heartbeat: velstra_cloud_model::meta::Timestamp(1),
            images: vec!["projects/p1/images/sha256-abc".into()],
            devices: vec![BlockDevice {
                path: "/dev/sdb".into(),
                kernel_name: "sdb".into(),
                size_gib: 500,
                rotational: true,
                model: "ST500".into(),
                serial: "X1".into(),
                state: DeviceUse::Filesystem {
                    fstype: "ext4".into(),
                },
            }],
            cpu: Some(velstra_cloud_model::cpu::NodeCpu {
                arch: "x86_64".into(),
                vendor: "GenuineIntel".into(),
                model_name: "Intel(R) Xeon(R) Gold 6248R".into(),
                family: 6,
                model: 85,
                stepping: 7,
                flags: ["sse4_2", "avx", "avx2"]
                    .iter()
                    .map(|s| s.to_string())
                    .collect(),
                presents: "x86-64-v3".into(),
                presented_flags: ["sse4_2", "avx"].iter().map(|s| s.to_string()).collect(),
                can_mask: true,
            }),
            ceph: Some(NodeCeph {
                client_conf: "[global]\nfsid = 1\nmon_host = 10.0.0.5\n".into(),
                client_keyring: "[client.velstra]\n\tkey = AQ==\n".into(),
                installed: true,
                version: "19.2.0".into(),
                monitor: true,
                manager: true,
                osd_devices: vec!["/dev/sdc".into()],
                pools: vec!["velstra-volumes".into()],
                cluster_hosts: vec!["hv-1".into()],
                address: "10.0.0.5".into(),
                ssh_pubkey: "ssh-ed25519 AAAA cluster".into(),
                trusts_key: true,
                seen: Some(velstra_cloud_model::ceph::CephSeen {
                    health: "HEALTH_WARN".into(),
                    warnings: vec![velstra_cloud_model::ceph::CephWarning {
                        code: "POOL_NO_REDUNDANCY".into(),
                        severity: "HEALTH_WARN".into(),
                        message: "1 pool(s) have no replicas configured".into(),
                    }],
                    pgs: vec![velstra_cloud_model::ceph::PgState {
                        state: "active+clean".into(),
                        count: 64,
                    }],
                    pgs_total: 64,
                    objects: 95,
                    used_bytes: 371_761_152,
                    total_bytes: 124_012_986_368,
                    read_bps: 1024,
                    write_bps: 2048,
                    read_ops: 3,
                    write_ops: 4,
                    osds: vec![velstra_cloud_model::ceph::OsdSeen {
                        id: 0,
                        host: "hv-1".into(),
                        device: "/dev/disk/by-id/wwn-0x7000".into(),
                        up: true,
                        r#in: true,
                        used_bytes: 371_761_152,
                        total_bytes: 124_012_986_368,
                        pgs: 64,
                        class: "hdd".into(),
                    }],
                    pool_stats: vec![velstra_cloud_model::ceph::PoolSeen {
                        pool: "velstra-volumes".into(),
                        stored_bytes: 2093,
                        objects: 6,
                        max_avail_bytes: 117_440_577_536,
                        size: 1,
                        min_size: 1,
                        pg_num: 32,
                    }],
                    at: velstra_cloud_model::meta::Timestamp(1_788_800_000_000),
                }),
            }),
        },
    );

    // The one that was broken: `l3_vni` is the field whose digit sits inside the
    // word rather than starting one.
    survives(
        "RouterStatus",
        RouterStatus {
            observed_generation: 3,
            conditions: vec![],
            gateway_mac: "02:00:5e:00:00:01".into(),
            l3_vni: 50100,
        },
    );
    survives(
        "RouterSpec",
        RouterSpec {
            networks: vec!["projects/p1/networks/n1".into()],
        },
    );

    survives(
        "FloatingIpStatus",
        FloatingIpStatus {
            observed_generation: 1,
            conditions: vec![],
            fabric_id: "fip-1".into(),
            associated: "projects/p1/ports/p1".into(),
        },
    );

    survives(
        "CephClusterSpec",
        CephClusterSpec {
            public_network: "10.0.0.0/24".into(),
            cluster_network: "10.1.0.0/24".into(),
            monitors: vec!["hv-1".into()],
            osds: vec![OsdSpec {
                node: "hv-1".into(),
                device: "/dev/sdb".into(),
                even_if_unsuitable: false,
            }],
            pools: vec![velstra_cloud_model::ceph::CephPoolSpec {
                pool: "velstra-volumes".into(),
                size: 3,
                min_size: 2,
                delete: false,
            }],
            paused: true,
        },
    );
    survives(
        "CephClusterStatus",
        CephClusterStatus {
            client_conf: "[global]\nfsid = 1\nmon_host = 10.0.0.5\n".into(),
            client_keyring: "[client.velstra]\n\tkey = AQ==\n".into(),
            ssh_pubkey: "ssh-ed25519 AAAA cluster".into(),
            observed_generation: 2,
            conditions: vec![],
            phase: velstra_cloud_model::ceph::CephPhase::Expanding,
            monitors_up: vec!["hv-1".into()],
            managers_up: vec!["hv-1".into()],
            osds_up: vec![OsdSpec {
                node: "hv-1".into(),
                device: "/dev/sdb".into(),
                even_if_unsuitable: false,
            }],
            pools_present: vec!["velstra-volumes".into()],
            seen: velstra_cloud_model::ceph::CephSeen {
                health: "HEALTH_WARN".into(),
                warnings: vec![velstra_cloud_model::ceph::CephWarning {
                    code: "POOL_NO_REDUNDANCY".into(),
                    severity: "HEALTH_WARN".into(),
                    message: "1 pool(s) have no replicas configured".into(),
                }],
                pgs: vec![velstra_cloud_model::ceph::PgState {
                    state: "active+clean".into(),
                    count: 64,
                }],
                pgs_total: 64,
                objects: 95,
                used_bytes: 371_761_152,
                total_bytes: 124_012_986_368,
                read_bps: 1024,
                write_bps: 2048,
                read_ops: 3,
                write_ops: 4,
                osds: vec![velstra_cloud_model::ceph::OsdSeen {
                    id: 0,
                    host: "hv-1".into(),
                    device: "/dev/disk/by-id/wwn-0x7000".into(),
                    up: true,
                    r#in: true,
                    used_bytes: 371_761_152,
                    total_bytes: 124_012_986_368,
                    pgs: 64,
                    class: "hdd".into(),
                }],
                pool_stats: vec![velstra_cloud_model::ceph::PoolSeen {
                    pool: "velstra-volumes".into(),
                    stored_bytes: 2093,
                    objects: 6,
                    max_avail_bytes: 117_440_577_536,
                    size: 1,
                    min_size: 1,
                    pg_num: 32,
                }],
                at: velstra_cloud_model::meta::Timestamp(1_788_800_000_000),
            },
            seen_by: "hv-1".into(),
        },
    );

    survives(
        "UserSpec",
        UserSpec {
            service: false,
            display_name: "Ada".into(),
            email: "ada@example.org".into(),
            disabled: true,
            cell_admin: true,
        },
    );
    survives(
        "UserStatus",
        UserStatus {
            observed_generation: 1,
            conditions: vec![],
            last_login: velstra_cloud_model::meta::Timestamp(9),
        },
    );
    survives(
        "CredentialSpec",
        CredentialSpec {
            password_hash: "$argon2id$…".into(),
            updated_at: velstra_cloud_model::meta::Timestamp(1),
            user_uid: "7ff7dacb".into(),
        },
    );
    survives(
        "ReleaseSpec",
        ReleaseSpec {
            url: "https://github.com/Velstra/cloud/releases/download/v0.2.0/".into(),
        },
    );
    survives(
        "ReleaseStatus",
        ReleaseStatus {
            observed_generation: 2,
            conditions: vec![],
            version: "0.2.0+20260918.c571d71".into(),
            image: Some(Artefact {
                file: "velstra-cloud-node_0.2.0+20260918.c571d71_amd64.raw.zst".into(),
                sha256: "ab".repeat(32),
                fetched: true,
            }),
            package: Some(Artefact {
                file: "velstra-cloud_0.2.0+20260918.c571d71_amd64.deb".into(),
                sha256: "cd".repeat(32),
                fetched: false,
            }),
            installer: None,
            checked_at: velstra_cloud_model::meta::Timestamp(7),
        },
    );
    survives(
        "RolloutSpec",
        RolloutSpec {
            release: "releases/v0.2.0".into(),
            nodes: vec!["peter".into()],
            evacuate: true,
            max_unavailable: 2,
            paused: true,
        },
    );
    survives(
        "RolloutStatus",
        RolloutStatus {
            observed_generation: 3,
            conditions: vec![],
            phase: RolloutPhase::Running,
            nodes: vec![NodeProgress {
                node: "peter".into(),
                from: "0.1.0+20260910.681269c".into(),
                to: "0.2.0+20260918.c571d71".into(),
                phase: NodePhase::Applying,
                message: "fetching the image".into(),
                since: velstra_cloud_model::meta::Timestamp(5),
            }],
            message: "0 of 1 on 0.2.0+20260918.c571d71".into(),
            started_at: velstra_cloud_model::meta::Timestamp(4),
            finished_at: velstra_cloud_model::meta::Timestamp(0),
        },
    );
    survives(
        "Wanted",
        Wanted {
            release: "releases/v0.2.0".into(),
            version: "0.2.0+20260918.c571d71".into(),
            file: "velstra-cloud_0.2.0+20260918.c571d71_amd64.deb".into(),
            sha256: "cd".repeat(32),
        },
    );
    survives("CredentialStatus", CredentialStatus::default());
    survives(
        "SessionSpec",
        SessionSpec {
            subject: "ada".into(),
            expires_at: velstra_cloud_model::meta::Timestamp(2),
            issued_at: velstra_cloud_model::meta::Timestamp(1),
            user_uid: "7ff7dacb".into(),
        },
    );
    survives("SessionStatus", SessionStatus::default());

    survives(
        "InstanceSpec",
        InstanceSpec {
            boot_volume: "projects/p1/volumes/root-1".into(),
            flavor: None,
            start_order: 0,
            machine_type: None,
            start_delay_s: 0,
            on_node_loss: Default::default(),
            console: false,
            devices: Vec::new(),
            vcpus: 2,
            memory_mib: 4096,
            image: "projects/p1/images/sha256-abc".into(),
            root_disk_gib: 20,
            desired_state: DesiredState::Running,
            ports: vec!["projects/p1/ports/p1".into()],
            networks: Vec::new(),
            volumes: Vec::new(),
            ssh_keys: vec!["ssh-ed25519 …".into()],
            user_data: Some("#cloud-config".into()),
            node: Some("hv-1".into()),
            placement_policy: PlacementPolicy::default(),
        },
    );
    survives(
        "MigrationSpec",
        MigrationSpec {
            instance: "projects/p1/instances/i1".into(),
            from_node: "hv-1".into(),
            to_node: "hv-2".into(),
            mode: velstra_cloud_model::migration::MigrationMode::Live,
            downtime_ms: 300,
            connections: 2,
            timeout_s: 600,
        },
    );
    survives("MigrationStatus", MigrationStatus::default());
    survives(
        "MigrationStatus",
        MigrationStatus {
            receiver_volumes: Some([("projects/p1/volumes/v2data".into(), plugged_in())].into()),
            ..MigrationStatus::default()
        },
    );
    survives(
        "AttachmentStatus",
        AttachmentStatus {
            device_options: plugged_in().device_options,
            ..AttachmentStatus::default()
        },
    );
    survives(
        "VolumeSpec",
        VolumeSpec {
            size_gib: 10,
            pool: "pools/p".into(),
            source_image: Some("projects/p1/images/sha256-abc".into()),
            encryption_key: Some("keys/k".into()),
            limits: velstra_cloud_model::throttle::Limits {
                iops: 5_000,
                read_mibps: 200,
                write_mibps: 100,
            },
            ..Default::default()
        },
    );
    survives("PoolStatus", PoolStatus::default());
    survives("SubnetSpec", SubnetSpec::default());
    survives("PortSpec", PortSpec::default());
    survives(
        "SecurityGroupSpec",
        velstra_cloud_model::security::SecurityGroupSpec::default(),
    );
    survives("ImageSpec", ImageSpec::default());
    survives("ProjectSpec", ProjectSpec::default());
    survives("OperationStatus", OperationStatus::default());
    survives("AttachmentSpec", AttachmentSpec::default());
    survives("SnapshotSpec", SnapshotSpec::default());
    survives("NetworkSpec", NetworkSpec::default());
}

/// The two shapes the digit rule has to tell apart, spelled out.
#[test]
fn a_digit_in_a_field_name_survives_whichever_word_it_belongs_to() {
    for name in [
        // The digit starts a word: `hugepages` + `1gi`.
        "hugepages_1gi",
        // The digit is inside one: `l3` + `vni`.
        "l3_vni",
        "l3_vni_extra",
        "ipv6_address",
        "sha256_digest",
        "size_gib",
        "observed_generation",
        // The digits **end** the name, so there is no next character to decide
        // with. `ticket_sha256` is the one that found this: it came back as
        // `ticket_sha_256`, which is a field nothing has — so serde did not
        // find it, took its default of an empty string, and every console
        // attach was refused as "that is not this session's ticket". Nothing
        // failed anywhere and the answer was simply wrong.
        "ticket_sha256",
        "digest_sha256",
        "encoded_base64",
    ] {
        let camel = velstra_cloud_wire::to_camel(name);
        let back = velstra_cloud_wire::to_wire(serde_json::json!({ camel.clone(): 1 }));
        let snake = velstra_cloud_wire::from_wire(back);
        let got = snake.as_object().unwrap().keys().next().unwrap().clone();
        assert_eq!(got, name, "{name} became {camel} and came back as {got}");
    }
}

/// Every field name in the model survives the wire, checked by walking the
/// model itself rather than by remembering to list one.
///
/// The two tests above check the objects somebody thought to add and the names
/// somebody thought to name, and that is how `ticket_sha256` got through: a new
/// spec was added and neither list grew. This one cannot be forgotten, because
/// it does not have a list — it takes every field of every spec and status the
/// contract serves and puts each through `to_camel` and back.
///
/// A failure here is not a style question. A name that does not round-trip is a
/// field serde does not find on the way in, so it takes its `default` — and a
/// default that happens to be an empty string or a zero is an answer that is
/// simply wrong, with nothing failing anywhere to say so.
#[test]
fn every_field_name_the_model_has_survives_the_wire() {
    fn walk(value: &serde_json::Value, path: &str, bad: &mut Vec<String>) {
        match value {
            serde_json::Value::Object(map) => {
                for (key, v) in map {
                    // Their keys are carried as they are. The wire layer
                    // deliberately does not touch them.
                    if is_keyed_by_name(key) {
                        continue;
                    }
                    let camel = velstra_cloud_wire::to_camel(key);
                    let round =
                        velstra_cloud_wire::from_wire(serde_json::json!({ camel.clone(): 1 }));
                    let back = round
                        .as_object()
                        .and_then(|m| m.keys().next().cloned())
                        .unwrap_or_default();
                    if &back != key {
                        bad.push(format!("{path}{key} → {camel} → {back}"));
                    }
                    walk(v, &format!("{path}{key}."), bad);
                }
            }
            serde_json::Value::Array(items) => {
                for item in items {
                    walk(item, path, bad);
                }
            }
            _ => {}
        }
    }

    let mut bad = Vec::new();
    for (name, document) in every_spec_and_status() {
        walk(&document, &format!("{name}."), &mut bad);
    }
    assert!(
        bad.is_empty(),
        "these field names do not survive the wire, so a reader takes their \
         default instead of their value:\n  {}",
        bad.join("\n  ")
    );
}

/// One default-constructed document per kind the contract serves.
///
/// Defaults are enough here: this is about **names**, and a default object
/// carries every field that is not `skip_serializing_if`. The ones that are
/// skipped are covered by the fully-populated objects in the test above.
fn every_spec_and_status() -> Vec<(&'static str, serde_json::Value)> {
    use velstra_cloud_model::*;
    macro_rules! both {
        ($($name:literal => $spec:ty, $status:ty),* $(,)?) => {
            vec![$(
                ($name, serde_json::to_value(<$spec>::default()).expect("a spec serialises")),
                ($name, serde_json::to_value(<$status>::default()).expect("a status serialises")),
            )*]
        };
    }
    both! {
        "instances" => resources::InstanceSpec, resources::InstanceStatus,
        "nodes" => resources::NodeSpec, resources::NodeStatus,
        "volumes" => resources::VolumeSpec, resources::VolumeStatus,
        "pools" => resources::PoolSpec, resources::PoolStatus,
        "images" => resources::ImageSpec, resources::ImageStatus,
        "networks" => resources::NetworkSpec, resources::NetworkStatus,
        "subnets" => resources::SubnetSpec, resources::SubnetStatus,
        "ports" => resources::PortSpec, resources::PortStatus,
        "attachments" => resources::AttachmentSpec, resources::AttachmentStatus,
        "projects" => resources::ProjectSpec, resources::ProjectStatus,
        "console-sessions" => console::ConsoleSessionSpec, console::ConsoleSessionStatus,
        "captures" => capture::CaptureSpec, capture::CaptureStatus,
        "backups" => backup::BackupSpec, backup::BackupStatus,
        "migrations" => migration::MigrationSpec, migration::MigrationStatus,
        "security-groups" => security::SecurityGroupSpec, security::SecurityGroupStatus,
    }
}

/// A machine that announced, and the decision about it, survive the wire.
///
/// These are the types every field of which arrives through `from_wire`, and
/// the ones where a spelling that did not survive cost the most: `memoryMib`
/// read as none, `runsGuests` refused as unknown. Both were the camel-renamed
/// struct being converted twice; this pins that they are not.
#[test]
fn an_enrolment_survives_its_wire() {
    survives(
        "EnrollmentSpec",
        EnrollmentSpec {
            node: "peter".into(),
            runs_guests: true,
            serves_storage: true,
            is_control_plane: false,
            pool: "local-2".into(),
            approved: true,
            refused: false,
        },
    );
    survives(
        "EnrollmentStatus",
        EnrollmentStatus {
            public_key: "MCowBQYDK2VwAyEA".into(),
            fingerprint: "1A:2B:3C:4D:5E:6F:70:81".into(),
            seen_certificate: "9F:2C".into(),
            cell_certificate: "9F:2C".into(),
            reported: Reported {
                hostname: "peter".into(),
                addresses: vec!["10.10.10.47".into()],
                vcpus: 16,
                memory_mib: 65536,
                disks: vec!["nvme0n1".into()],
                serial: "PT-0042".into(),
            },
            approved_by: "admin".into(),
            approved_by_uid: "5a3c".into(),
            ..Default::default()
        },
    );
}
