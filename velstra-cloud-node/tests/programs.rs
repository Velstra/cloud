//! `nix/programs.json` says which programs the agents, the installer and the
//! controller run, and where a machine has them from. What the sources run is in it,
//! and nothing else is. The `programs` check of the flake asks each service on NixOS.

use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
};

use serde_json::Value;

const CRATES: [&str; 3] = [
    "velstra-cloud-nodeagent",
    "velstra-cloud-node",
    "velstra-cloud-controller",
];

/// Calls that do not name their program: the file, what stands there instead, and
/// what it can be. None is a path somebody configured, or a name from a caller that
/// is looked at itself.
const NOT_NAMED: &[(&str, &str, &[&str])] = &[
    ("alerts.rs", "program", &[]),
    ("ceph_access.rs", "binary", &["qemu-img"]),
    ("ceph_deploy.rs", "&admin.systemctl", &["systemctl"]),
    ("ceph_pool.rs", "&self.config.ceph", &["ceph"]),
    ("ceph_pool.rs", "&self.config.rbd", &["rbd"]),
    ("cephadm.rs", "&self.ceph", &[]),
    ("cephadm.rs", "&self.cephadm", &["cephadm"]),
    ("confine.rs", "program", &["qemu-img"]),
    ("datapath.rs", "&self.ip", &["ip"]),
    ("directory_pool.rs", "&self.qemu_img", &["qemu-img"]),
    ("disk_transfer.rs", "program", &[]),
    ("install.rs", "cmd", &[]),
    ("localnet.rs", "&self.ip", &["ip"]),
    ("localnet.rs", "&self.modprobe", &["modprobe"]),
    ("localnet.rs", "&self.nft", &["nft"]),
    ("localnet.rs", "nft", &["nft"]),
    (
        "lvm_pool.rs",
        "tool",
        &[
            "blkdiscard",
            "lvchange",
            "lvcreate",
            "lvextend",
            "lvremove",
            "lvs",
            "vgs",
        ],
    ),
    ("mtu.rs", "ip", &["ip"]),
    ("qemu.rs", "binary", &[]),
    ("qemu_release.rs", "&self.binary", &[]),
    ("update.rs", "tool", &[]),
];

/// Started by the system's manager and not by a call of ours.
const STARTED_FOR_US: [&str; 1] = ["ch-remote"];

/// How a program is started here, up to its name. Only the first may go without one.
const CALLS: [&str; 4] = ["Command::new(", "run(", "run_stdin(", "run_tool("];

fn repository() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("..")
}

fn listed() -> Value {
    let list = fs::read_to_string(repository().join("nix/programs.json")).unwrap();
    serde_json::from_str(&list).unwrap()
}

fn names(list: &Value) -> BTreeSet<String> {
    let names = list.as_array().expect("a list of programs");
    names.iter().map(|n| n.as_str().unwrap().into()).collect()
}

fn sources(dir: &Path, found: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            sources(&path, found);
        } else if path.extension().is_some_and(|e| e == "rs") {
            found.push(path);
        }
    }
}

/// The source without its comments and its tests, which stand at the end.
fn code(path: &Path) -> String {
    let text = fs::read_to_string(path).unwrap();
    let end = text.find("#[cfg(test)]\nmod ").unwrap_or(text.len());
    let lines = text[..end].lines();
    lines
        .filter(|line| !line.trim_start().starts_with("//"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// What stands where the program's name belongs, at each `call` in `code`.
fn started<'a>(code: &'a str, call: &'a str) -> impl Iterator<Item = &'a str> {
    code.match_indices(call).filter_map(move |(at, _)| {
        let before = code[..at].chars().next_back().unwrap_or(' ');
        if before == '.' || before == '_' || before.is_alphanumeric() {
            return None;
        }
        let rest = code[at + call.len()..].trim_start();
        // The first of several places a tool is looked for.
        let rest = rest.strip_prefix("&[").unwrap_or(rest).trim_start();
        Some(rest[..rest.find([',', ')', ']']).unwrap_or(0)].trim())
    })
}

fn run_by_the_sources() -> BTreeSet<String> {
    let mut programs: BTreeSet<String> = STARTED_FOR_US.map(String::from).into();
    for name in CRATES {
        let mut files = Vec::new();
        sources(&repository().join(name).join("src"), &mut files);
        for file in files {
            let file_name = file.file_name().unwrap().to_str().unwrap();
            let code = code(&file);
            for call in CALLS {
                for what in started(&code, call) {
                    if let Some(name) = what.strip_prefix('"') {
                        let name = name.trim_end_matches('"');
                        if !name.contains('/') && !name.starts_with("velstra-") {
                            programs.insert(name.into());
                        }
                    } else if call == CALLS[0] {
                        let (_, _, can_be) = NOT_NAMED
                            .iter()
                            .find(|(at, expression, _)| *at == file_name && *expression == what)
                            .unwrap_or_else(|| {
                                panic!("{}: say what `{what}` can be", file.display())
                            });
                        programs.extend(can_be.iter().map(|name| name.to_string()));
                    }
                }
            }
        }
    }
    programs
}

#[test]
fn every_program_that_is_run_is_listed() {
    let run = run_by_the_sources();
    let listed: BTreeSet<String> = listed()["programs"]
        .as_object()
        .unwrap()
        .keys()
        .cloned()
        .collect();
    let missing: Vec<_> = run.difference(&listed).collect();
    let unused: Vec<_> = listed.difference(&run).collect();
    assert!(
        missing.is_empty() && unused.is_empty(),
        "nix/programs.json lacks {missing:?}, and nothing runs {unused:?}"
    );
}

#[test]
fn every_listed_program_belongs_to_a_service_or_says_why_not() {
    let list = listed();
    let mut placed = names(&list["installer"]);
    for programs in list["services"].as_object().unwrap().values() {
        placed.extend(names(programs));
    }
    for (name, about) in list["programs"].as_object().unwrap() {
        let is_explained = about["notOnNixos"].as_str().is_some_and(|w| !w.is_empty());
        assert_ne!(placed.contains(name), is_explained, "{name}");
    }
    for name in placed {
        assert!(!list["programs"][&name].is_null(), "{name} is not listed");
    }
}

/// `deb` is the Debian package a program is from. One that every Debian has needs no
/// line in ours.
#[test]
fn the_debian_package_names_what_the_programs_are_from() {
    let list = listed();
    let recipe = fs::read_to_string(repository().join("nix/debian.nix")).unwrap();
    let named: BTreeSet<&str> = recipe
        .lines()
        .filter_map(|line| {
            let (field, packages) = line.trim().split_once(": ")?;
            ["Depends", "Recommends", "Suggests"]
                .contains(&field)
                .then_some(packages)
        })
        .flat_map(|packages| packages.split(", "))
        .map(|package| package.split(' ').next().unwrap())
        .collect();
    let on_every_debian = names(&list["onEveryDebian"]);
    for (name, about) in list["programs"].as_object().unwrap() {
        let Some(package) = about["deb"].as_str() else {
            let why = about["notOnDebian"].as_str().unwrap_or_default();
            assert!(!why.is_empty(), "{name}: neither a package nor a reason");
            continue;
        };
        assert!(
            named.contains(package) || on_every_debian.contains(package),
            "{name} is from {package}, which nix/debian.nix does not name"
        );
    }
}
