//! What a seed holds that this program did not put there, and must not lose.
//!
//! The seed is one file for every process on a machine, and most of its keys
//! are not setup's: the migration address, the console's certificate, the
//! store's and the fabric's credentials are written by an operator or by
//! configuration management. Setup rewrites the whole file — `ensure-tls` on
//! any boot whose addresses moved, `setup` and `quickstart` whenever they are
//! run again — and it used to write back only what it had a field for. So a
//! control plane that joined a store over TLS lost the certificates for it on
//! the next boot with a new lease, and the API could not start.
//!
//! Two rules, for two situations:
//!
//! * **Rewriting a seed** ([`unrendered`]) keeps every key it does not write
//!   itself. Nothing was asked, so nothing was answered differently.
//! * **New answers over an old seed** ([`unanswered`]) keep every key the
//!   answers say nothing about. A key the wizard *does* ask for is replaced,
//!   and dropped when the answer was no — that is what answering again means.

use std::collections::{BTreeMap, BTreeSet};

use crate::{
    roles::Role,
    setup::{Machine, render},
};

/// The keys the wizard's questions settle.
const ASKED: &[&str] = &[
    "VELSTRA_REGION",
    "VELSTRA_CELL",
    "VELSTRA_ROLES",
    "VELSTRA_API_URL",
    "VELSTRA_API_CA",
    "VELSTRA_NODE",
    "VELSTRA_VMM",
    "VELSTRA_POOL",
    "VELSTRA_POOL_BACKEND",
    "VELSTRA_LVM_GROUP",
    "VELSTRA_LVM_THIN_POOL",
    "VELSTRA_CEPH_CONF",
    "VELSTRA_CEPH_USER",
    "VELSTRA_CEPH_POOL",
    "VELSTRA_CEPH_IMAGE_POOL",
    "VELSTRA_CEPH_POOL_ID",
    "VELSTRA_STORE",
    "VELSTRA_LISTEN",
    "VELSTRA_BOOTSTRAP_ADMIN",
    "VELSTRA_CELLS",
    "VELSTRA_LOCAL_NETWORK",
    "VELSTRA_FABRIC",
    "VELSTRA_FABRIC_CONTROL",
    "VELSTRA_FABRIC_VTEP",
    "VELSTRA_FABRIC_UNDERLAY",
    "VELSTRA_FABRIC_SRV6_LOCATOR",
];

/// The keys that have a field and no question: the installer or this program
/// fills them in, or an operator adds the line.
const NOT_ASKED: &[&str] = &[
    "VELSTRA_HOSTNAME",
    "VELSTRA_TLS_CERT",
    "VELSTRA_TLS_KEY",
    "VELSTRA_ADVERTISE",
    "VELSTRA_ADVERTISE_ADDRESSES",
    "VELSTRA_BOOTSTRAP_CEPH_OSDS",
    "VELSTRA_SSH_KEY",
    "VELSTRA_CONSOLE_LOGIN",
    "VELSTRA_PASSTHROUGH",
];

/// Answers a file may carry that belong in a file of their own. The seed is
/// world-readable; each of these is written beside it, 0600.
const SECRET: &[&str] = &[
    "VELSTRA_TOKEN",
    "VELSTRA_POOL_TOKEN",
    "VELSTRA_BOOTSTRAP_PASSWORD",
];

/// The `KEY=value` lines of a seed. Comments, blank lines and anything else are
/// skipped; [`crate::setup::parse`] is where a malformed line is an error. A key
/// given twice has the last value, as it does for systemd.
fn pairs(text: &str) -> BTreeMap<&str, &str> {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.starts_with('#'))
        .filter_map(|line| line.split_once('='))
        .map(|(key, value)| (key.trim(), value.trim()))
        .collect()
}

fn owned<'a>(kept: impl Iterator<Item = (&'a str, &'a str)>) -> Vec<(String, String)> {
    kept.map(|(k, v)| (k.to_string(), v.to_string())).collect()
}

/// The keys of `text` that rendering `m`, which was read from it, would lose.
pub(crate) fn unrendered(text: &str, m: &Machine) -> Vec<(String, String)> {
    let rendered = render(m);
    let written = pairs(&rendered);
    owned(pairs(text).into_iter().filter(|(key, value)| {
        !written.contains_key(key)
            && !SECRET.contains(key)
            // A key with a field and no value is a question nobody answered,
            // and to the process reading it a blank is worse than an absence.
            && !(value.is_empty() && (ASKED.contains(key) || NOT_ASKED.contains(key)))
    }))
}

/// The keys of the seed in `previous` that the answers in `m` say nothing about.
pub(crate) fn unanswered(previous: &str, m: &Machine) -> Vec<(String, String)> {
    let rendered = render(m);
    let written = pairs(&rendered);
    let before = pairs(previous);
    let same_cell = before.get("VELSTRA_CELL") == Some(&m.cell.as_str());
    let same_api = before.get("VELSTRA_API_URL") == Some(&m.api_url.as_str());
    let answered = |key: &str| match key {
        // Asked only of a hypervisor. A control plane has them too: they are
        // what its controller calls itself and what its own agent reports as.
        "VELSTRA_NODE" | "VELSTRA_VMM" => m.roles.contains(&Role::Hypervisor),
        // Not asked of a control plane, which is the API and points its own
        // agent at itself. One cell's address means nothing in another.
        "VELSTRA_API_URL" => !m.api_url.is_empty() || !same_cell,
        "VELSTRA_API_CA" => {
            !m.api_ca.is_empty() || !same_cell || !(m.api_url.is_empty() || same_api)
        }
        _ => ASKED.contains(&key),
    };
    owned(before.iter().map(|(k, v)| (*k, *v)).filter(|(key, value)| {
        !written.contains_key(key)
            && !SECRET.contains(key)
            && !answered(key)
            && !(value.is_empty() && (ASKED.contains(key) || NOT_ASKED.contains(key)))
    }))
}

/// The names of what was in `previous` and is not in `now`: said out loud after
/// a rewrite, because a setting that disappears quietly is found on the wire.
pub(crate) fn gone(previous: &str, now: &str) -> Vec<String> {
    let now = pairs(now);
    pairs(previous)
        .into_iter()
        .filter(|(key, value)| !value.is_empty() && !now.contains_key(key))
        .map(|(key, _)| key.to_string())
        .collect()
}

/// `carried`, as lines, without the keys `out` already states.
pub(crate) fn lines(out: &str, carried: &[(String, String)]) -> String {
    let written: BTreeSet<&str> = pairs(out).into_keys().collect();
    carried
        .iter()
        .filter(|(key, _)| !written.contains(key.as_str()))
        .map(|(key, value)| format!("{key}={value}\n"))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::setup::{Fabric, parse, write_seed};

    /// What an operator adds to a control plane's seed that no question covers.
    const OPERATORS: &str = "\
VELSTRA_MIGRATION_ADDRESS=10.0.20.11
VELSTRA_MIGRATION_TLS_DIR=/etc/velstra/migration
VELSTRA_CONSOLE_LISTEN=10.0.10.11:8447
VELSTRA_CONSOLE_TLS_CERT=/etc/velstra/console/cert.pem
VELSTRA_CONSOLE_TLS_KEY=/etc/velstra/console/key.pem
VELSTRA_STORE_CA=/etc/velstra/etcd/ca.pem
VELSTRA_STORE_CERT=/etc/velstra/etcd/cert.pem
VELSTRA_STORE_KEY=/etc/velstra/etcd/key.pem
VELSTRA_FABRIC_CA=/etc/velstra/fabric/ca.pem
VELSTRA_FABRIC_CERT=/etc/velstra/fabric/cert.pem
VELSTRA_FABRIC_KEY=/etc/velstra/fabric/key.pem
VELSTRA_SOMETHING_NEWER=an answer = with an equals sign
";

    const CONTROL_PLANE: &str = "\
VELSTRA_REGION=eu-central
VELSTRA_CELL=cell-1
VELSTRA_ROLES=control-plane
VELSTRA_API_URL=https://localhost:8443
VELSTRA_API_CA=/var/lib/velstra/tls/cert.pem
VELSTRA_NODE=cp-1
VELSTRA_STORE=https://10.0.10.11:2379
VELSTRA_TLS_CERT=/var/lib/velstra/tls/cert.pem
VELSTRA_TLS_KEY=/var/lib/velstra/tls/key.pem
VELSTRA_LISTEN=0.0.0.0:8443
";

    fn control_plane() -> Machine {
        Machine {
            region: "eu-central".into(),
            cell: "cell-1".into(),
            roles: vec![Role::ControlPlane],
            store: "127.0.0.1:2379".into(),
            listen: "127.0.0.1:8443".into(),
            ..Default::default()
        }
    }

    fn holds(seed: &str, lines: &str) {
        for line in lines.lines() {
            assert!(seed.lines().any(|l| l == line), "lost {line}:\n{seed}");
        }
    }

    /// `ensure-tls` runs on every boot of the appliance and rewrites the seed
    /// when an address moved. It asks nothing, so it may lose nothing.
    #[test]
    fn a_rewritten_seed_keeps_every_key() {
        let before = format!("# ours\n{CONTROL_PLANE}{OPERATORS}");
        let after = render(&parse(&before).unwrap());
        holds(&after, CONTROL_PLANE);
        holds(&after, OPERATORS);
        assert_eq!(gone(&before, &after), Vec::<String>::new());
        // And a second time: what is carried is carried once.
        assert_eq!(render(&parse(&after).unwrap()), after);
    }

    /// The wizard, run again on a machine somebody has configured further.
    #[test]
    fn new_answers_keep_what_they_say_nothing_about() {
        let dir = tempdir("again");
        std::fs::write(
            dir.join("node.env"),
            format!("{CONTROL_PLANE}VELSTRA_PASSTHROUGH=10de:2204\n{OPERATORS}"),
        )
        .unwrap();
        write_seed(&dir, &control_plane()).unwrap();
        let after = std::fs::read_to_string(dir.join("node.env")).unwrap();
        holds(&after, OPERATORS);
        // The API kept serving TLS, its own agent kept its address and name,
        // and the held-back card did not go back to the host.
        holds(
            &after,
            "VELSTRA_TLS_CERT=/var/lib/velstra/tls/cert.pem\n\
             VELSTRA_TLS_KEY=/var/lib/velstra/tls/key.pem\n\
             VELSTRA_API_URL=https://localhost:8443\n\
             VELSTRA_API_CA=/var/lib/velstra/tls/cert.pem\n\
             VELSTRA_NODE=cp-1\n\
             VELSTRA_PASSTHROUGH=10de:2204",
        );
        // And what was asked is what was answered.
        holds(
            &after,
            "VELSTRA_LISTEN=127.0.0.1:8443\nVELSTRA_STORE=127.0.0.1:2379",
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// "No" is an answer. A fabric declined on the second run is gone, and so is
    /// the old cell's API when the machine is told it belongs to another.
    #[test]
    fn an_answer_that_changed_replaces_the_old_one() {
        let before =
            format!("{CONTROL_PLANE}VELSTRA_FABRIC=https://fabric:50052\nVELSTRA_LVM_GROUP=vg0\n");
        let kept = unanswered(
            &before,
            &Machine {
                cell: "cell-2".into(),
                ..control_plane()
            },
        );
        for key in [
            "VELSTRA_FABRIC",
            "VELSTRA_LVM_GROUP",
            "VELSTRA_API_URL",
            "VELSTRA_API_CA",
        ] {
            assert!(!kept.iter().any(|(k, _)| k == key), "{key} came back");
        }
        // Which is said, by name.
        let now = render(&control_plane());
        assert!(gone(&before, &now).contains(&"VELSTRA_FABRIC".to_string()));
    }

    /// The seed is world-readable, so a credential in an answer file goes to its
    /// own file and never through here.
    #[test]
    fn a_secret_is_not_carried_into_the_seed() {
        let text = format!("{CONTROL_PLANE}VELSTRA_TOKEN=abc\nVELSTRA_POOL_TOKEN=def\n");
        for kept in [
            unrendered(&text, &control_plane()),
            unanswered(&text, &control_plane()),
        ] {
            assert!(!kept.iter().any(|(k, _)| SECRET.contains(&k.as_str())));
        }
    }

    /// A blank answer stays an absence; a blank nobody here understands is left
    /// for whoever wrote it.
    #[test]
    fn only_a_blank_setup_understands_is_dropped() {
        let text = format!("{CONTROL_PLANE}VELSTRA_CELLS=\nVELSTRA_SOMETHING_NEWER=\n");
        let after = render(&parse(&text).unwrap());
        assert!(!after.contains("VELSTRA_CELLS"), "{after}");
        holds(&after, "VELSTRA_SOMETHING_NEWER=");
    }

    /// The two lists are what decides whether a second run replaces a key, so a
    /// key `render` learns has to be put on one of them.
    #[test]
    fn every_key_setup_writes_is_on_exactly_one_list() {
        let everything = Machine {
            hostname: "h".into(),
            api_url: "https://a:1".into(),
            api_ca: "/ca".into(),
            node: "n".into(),
            vmm: "qemu".into(),
            pool: "p".into(),
            pool_backend: "lvm".into(),
            lvm_group: "g".into(),
            lvm_thin_pool: "t".into(),
            ceph_conf: "c".into(),
            ceph_user: "u".into(),
            ceph_pool: "p".into(),
            ceph_image_pool: "i".into(),
            ceph_pool_id: "d".into(),
            tls_cert: "/c".into(),
            tls_key: "/k".into(),
            advertise: "https://a:1".into(),
            advertise_addresses: vec!["a".into()],
            bootstrap_ceph_osds: vec!["vdb".into()],
            admin: "admin".into(),
            cells: vec!["c=u".into()],
            ssh_key: "k".into(),
            root_password: "p".into(),
            passthrough: "x".into(),
            local_network: true,
            roles: vec![Role::ControlPlane, Role::Hypervisor, Role::Pool],
            fabric: Some(Fabric {
                orchestrator: "o".into(),
                control: "c".into(),
                vtep: "v".into(),
                underlay: "u".into(),
                srv6_locator: "s".into(),
            }),
            ..control_plane()
        };
        let rendered = render(&everything);
        for key in pairs(&rendered).keys() {
            assert!(
                ASKED.contains(key) != NOT_ASKED.contains(key),
                "{key} is on neither list or on both"
            );
        }
        for key in ASKED.iter().chain(NOT_ASKED) {
            assert!(
                rendered.contains(&format!("{key}=")),
                "{key} is never written"
            );
        }
    }

    fn tempdir(name: &str) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("velstra-carried-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }
}
