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
//!   A file of answers is a statement about the whole machine, so what it leaves
//!   out no longer has access to it ([`GRANTS`]).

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

/// Who and what may get into the machine. The wizard has no question for these,
/// so it leaves them alone. A file has a line for each, and one whose line was
/// taken out must not get back in by way of the old seed.
const GRANTS: &[&str] = &[
    "VELSTRA_SSH_KEY",
    "VELSTRA_CONSOLE_LOGIN",
    "VELSTRA_PASSTHROUGH",
];

/// Where a package's own etcd listens, and what `setup` says when nobody named a
/// store.
pub(crate) const LOCAL_STORE: &str = "127.0.0.1:2379";

/// Where answers came from, which decides what their silence means.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Answers {
    Asked,
    File,
    /// `quickstart`, which reads the addresses to advertise from the old seed
    /// itself where `--advertise` was left out. Empty is then what was asked
    /// for: `--advertise ""` takes the list back.
    Quickstart,
}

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

/// What `text` says for `key`.
pub(crate) fn value<'a>(text: &'a str, key: &str) -> Option<&'a str> {
    pairs(text).get(key).copied()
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
pub(crate) fn unanswered(previous: &str, m: &Machine, from: Answers) -> Vec<(String, String)> {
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
        "VELSTRA_ADVERTISE" | "VELSTRA_ADVERTISE_ADDRESSES" => from == Answers::Quickstart,
        _ => ASKED.contains(&key) || (from == Answers::File && GRANTS.contains(&key)),
    };
    owned(before.iter().map(|(k, v)| (*k, *v)).filter(|(key, value)| {
        !written.contains_key(key)
            && !SECRET.contains(key)
            && !answered(key)
            && !(value.is_empty() && (ASKED.contains(key) || NOT_ASKED.contains(key)))
    }))
}

/// Where a new hypervisor serves its guests' consoles.
const CONSOLE_LISTEN: &str = "VELSTRA_CONSOLE_LISTEN";

/// These answers for a machine that has no seed yet: with its guest consoles on
/// loopback, unless something was said about them.
///
/// Left to itself the agent serves them to an API on another machine on every
/// address, and without a certificate in plaintext. Machines that were set up
/// that way go on; no new one begins. One that has the API on it too is on
/// loopback anyway.
pub(crate) fn on_a_new_machine(m: &Machine) -> Machine {
    let mut m = m.clone();
    let said = m
        .carried
        .iter()
        .any(|(key, value)| key.starts_with("VELSTRA_CONSOLE_") && !value.is_empty());
    if m.roles.contains(&Role::Hypervisor) && !m.roles.contains(&Role::ControlPlane) && !said {
        m.carried
            .push((CONSOLE_LISTEN.into(), "127.0.0.1:8447".into()));
    }
    m
}

/// The store of a control plane that was given one, when these answers only have
/// the default to offer.
///
/// That is what they hold when nobody said anything, and in a file from before
/// the cell grew it is what they still say. The members of a cluster serve TLS
/// on their own addresses, so an API sent back to the default does not start.
pub(crate) fn kept_store(previous: &str, m: &Machine) -> Option<String> {
    let before = pairs(previous);
    let store = *before.get("VELSTRA_STORE")?;
    let same_cell = before.get("VELSTRA_CELL") == Some(&m.cell.as_str());
    (m.roles.contains(&Role::ControlPlane)
        && same_cell
        && m.store == LOCAL_STORE
        && !store.is_empty()
        && store != LOCAL_STORE)
        .then(|| store.to_string())
}

/// Keys with a secret's name that hold none: these keys are public.
const PUBLIC: &[&str] = &["VELSTRA_SSH_KEY", "VELSTRA_IMAGE_SIGNING_KEYS"];

/// Whether this line would put a secret where every account can read it.
///
/// By its name, because a password looks like anything. A key is almost always
/// the path of one, and so is a password when its name says so.
fn looks_secret(key: &str, value: &str) -> bool {
    let value = value.trim_matches(['"', '\'']);
    let has_login = value
        .split_once("://")
        .and_then(|(_, rest)| rest.split('/').next()?.rsplit_once('@'))
        .is_some_and(|(login, _)| login.contains(':'));
    if value.contains("PRIVATE KEY") || has_login {
        return true;
    }
    if value.is_empty() || SECRET.contains(&key) || PUBLIC.contains(&key) {
        return false;
    }
    let key = key.to_ascii_uppercase();
    let named = |words: &[&str]| key.split('_').any(|word| words.contains(&word));
    // Base64 may start with a slash as well, and mostly ends in what no path has.
    let is_path = value.starts_with('/') && !value.contains(['=', '+', ' ']);
    let names_a_file = ["_FILE", "_PATH", "_DIR"]
        .iter()
        .any(|end| key.ends_with(end));
    if named(&[
        "PASSWORD",
        "PASSWD",
        "PASSPHRASE",
        "SECRET",
        "TOKEN",
        "CREDENTIAL",
        "CREDENTIALS",
        "PSK",
    ]) {
        return !(is_path && names_a_file);
    }
    named(&["KEY", "KEYS"]) && !is_path
}

/// The names in `text` of what must not be in a file everybody can read.
pub(crate) fn secrets(text: &str) -> Vec<String> {
    pairs(text)
        .into_iter()
        .filter(|(key, value)| looks_secret(key, value))
        .map(|(key, _)| key.to_string())
        .collect()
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
    use crate::setup::{Fabric, parse, write_answers, write_seed};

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
        holds(&after, "VELSTRA_LISTEN=127.0.0.1:8443");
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
            Answers::Asked,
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
            unanswered(&text, &control_plane(), Answers::File),
        ] {
            assert!(!kept.iter().any(|(k, _)| SECRET.contains(&k.as_str())));
        }
    }

    #[test]
    fn a_new_hypervisor_does_not_begin_with_a_plaintext_console() {
        let listens = |roles: Vec<Role>, carried: &[(&str, &str)]| {
            let m = Machine {
                roles,
                carried: owned(carried.iter().copied()),
                ..Default::default()
            };
            render(&on_a_new_machine(&m)).contains("VELSTRA_CONSOLE_LISTEN=127.0.0.1:8447\n")
        };
        assert!(listens(vec![Role::Hypervisor], &[]));
        assert!(!listens(vec![Role::ControlPlane, Role::Hypervisor], &[]));
        assert!(!listens(vec![Role::Pool], &[]));
        for said in [
            ("VELSTRA_CONSOLE_LISTEN", "10.0.10.21:8447"),
            ("VELSTRA_CONSOLE_TLS_CERT", "/etc/velstra/console.pem"),
        ] {
            assert!(!listens(vec![Role::Hypervisor], &[said]), "{said:?}");
        }
    }

    /// And one that is set up a second time is not taken out of the reach of
    /// the control plane it already serves.
    #[test]
    fn an_existing_hypervisor_keeps_the_console_it_has() {
        let dir = tempdir("console");
        let hypervisor = Machine {
            roles: vec![Role::Hypervisor],
            ..Default::default()
        };
        let seed = dir.join("node.env");
        std::fs::write(&seed, "VELSTRA_ROLES=hypervisor\n").unwrap();
        write_answers(&dir, &hypervisor, Answers::Asked).unwrap();
        let text = std::fs::read_to_string(&seed).unwrap();
        assert!(!text.contains("VELSTRA_CONSOLE_LISTEN"), "{text}");
        std::fs::remove_file(&seed).unwrap();
        write_answers(&dir, &hypervisor, Answers::Asked).unwrap();
        holds(
            &std::fs::read_to_string(&seed).unwrap(),
            "VELSTRA_CONSOLE_LISTEN=127.0.0.1:8447",
        );
    }

    /// `quickstart --advertise ""` wrote a certificate without the old names,
    /// and left them in the seed for the next start to put back.
    #[test]
    fn quickstart_can_take_the_advertised_addresses_back() {
        let before = "VELSTRA_ADVERTISE_ADDRESSES=cell-1.example.net:443\n";
        let kept = |from| unanswered(before, &control_plane(), from);
        assert!(kept(Answers::Quickstart).is_empty());
        assert_eq!(
            kept(Answers::Asked).len(),
            1,
            "setup has no question for them"
        );
    }

    /// The default is what the answers hold when nobody named a store, and a
    /// grown cell's API does not start with it.
    #[test]
    fn a_second_setup_keeps_the_store_it_was_given() {
        for from in [Answers::Asked, Answers::File] {
            let dir = tempdir("store");
            let store = "VELSTRA_STORE=https://10.0.10.11:2379,https://10.0.10.12:2379";
            let before = CONTROL_PLANE.replace("VELSTRA_STORE=https://10.0.10.11:2379", store);
            std::fs::write(dir.join("node.env"), before + OPERATORS).unwrap();
            write_answers(&dir, &control_plane(), from).unwrap();
            let after = std::fs::read_to_string(dir.join("node.env")).unwrap();
            holds(&after, store);
            // One that was named is the answer.
            let named = Machine {
                store: "https://10.0.10.13:2379".into(),
                ..control_plane()
            };
            write_answers(&dir, &named, from).unwrap();
            let after = std::fs::read_to_string(dir.join("node.env")).unwrap();
            holds(&after, "VELSTRA_STORE=https://10.0.10.13:2379");
            let _ = std::fs::remove_dir_all(&dir);
        }
        let another_cell = Machine {
            cell: "cell-2".into(),
            ..control_plane()
        };
        assert_eq!(kept_store(CONTROL_PLANE, &another_cell), None);
    }

    /// Taking the line out of the file is how access is taken away.
    #[test]
    fn access_that_an_answers_file_leaves_out_is_revoked() {
        let grants = "VELSTRA_SSH_KEY=ssh-ed25519 AAAA somebody\n\
                      VELSTRA_CONSOLE_LOGIN=1\n\
                      VELSTRA_PASSTHROUGH=10de:2204\n";
        let dir = tempdir("revoked");
        let seed = dir.join("node.env");
        std::fs::write(&seed, format!("{CONTROL_PLANE}{grants}{OPERATORS}")).unwrap();
        std::fs::write(dir.join("root-password"), "x\n").unwrap();

        // The wizard has no question for them, so its silence says nothing.
        write_answers(&dir, &control_plane(), Answers::Asked).unwrap();
        holds(&std::fs::read_to_string(&seed).unwrap(), grants);
        assert!(dir.join("root-password").exists());

        write_answers(&dir, &control_plane(), Answers::File).unwrap();
        let after = std::fs::read_to_string(&seed).unwrap();
        for key in GRANTS {
            assert!(!after.contains(key), "{key} is still there:\n{after}");
        }
        // The console's password is a file, and what opens the console reads it.
        assert!(!dir.join("root-password").exists());
        holds(&after, OPERATORS);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn what_looks_like_a_secret_is_named() {
        for line in [
            "VELSTRA_DB_PASSWORD=hunter2",
            "VELSTRA_DB_PASSWORD=/hunter2",
            "VELSTRA_S3_SECRET=abc",
            "MY_TOKEN=abc",
            "VELSTRA_WG_KEY=/9ZkW0x3mJ0m9o3x1y2z3A4B5C6D7E8F9G0H1I2J3K4=",
            "VELSTRA_SOME_KEY=AQDx",
            "VELSTRA_THING=-----BEGIN PRIVATE KEY-----",
            "VELSTRA_PROXY=http://me:hunter2@proxy:3128",
            "vendor_password=x",
        ] {
            assert_eq!(secrets(line).len(), 1, "{line}");
        }
        let fine = format!(
            "{CONTROL_PLANE}{OPERATORS}\
             VELSTRA_TOKEN_FILE=/etc/velstra/node-token\n\
             VELSTRA_TOKEN=goes to its own file\n\
             VELSTRA_SSH_KEY=ssh-ed25519 AAAA somebody\n\
             VELSTRA_IMAGE_SIGNING_KEYS=ab12\n\
             VELSTRA_KEYMAP=de\n\
             VELSTRA_DB_PASSWORD=\n\
             VELSTRA_URL=https://host:8443/a@b:c\n"
        );
        assert_eq!(secrets(&fine), Vec::<String>::new());
    }

    /// Somebody who closed the file to others did it for a reason.
    #[test]
    fn a_rewrite_does_not_open_the_seed_to_more_readers() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempdir("mode");
        let seed = dir.join("node.env");
        let mode = || std::fs::metadata(&seed).unwrap().permissions().mode() & 0o777;
        write_seed(&dir, &control_plane()).unwrap();
        assert_eq!(mode(), 0o644);
        for (set, stays) in [(0o600, 0o600), (0o640, 0o640), (0o666, 0o644)] {
            std::fs::set_permissions(&seed, std::fs::Permissions::from_mode(set)).unwrap();
            write_seed(&dir, &control_plane()).unwrap();
            assert_eq!(mode(), stays);
        }
        let _ = std::fs::remove_dir_all(&dir);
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
