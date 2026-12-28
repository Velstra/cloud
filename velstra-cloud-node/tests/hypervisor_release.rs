//! The minimum Cloud Hypervisor release, in every place that names one.
//!
//! The agent and `setup` share one constant. The Debian `preinst`, the Nix
//! package and CI cannot, so this holds them to it, and runs the `preinst`
//! against a machine made of a few files.

use std::{
    path::{Path, PathBuf},
    process::{Command, Output},
};

use velstra_cloud_wire::hypervisor::{
    CLOUD_HYPERVISOR_FIRMWARE, CLOUD_HYPERVISOR_MINIMUM, CLOUD_HYPERVISOR_REFUSED, judge,
};

fn repository_file(path: &str) -> String {
    let full = Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join(path);
    std::fs::read_to_string(&full).unwrap_or_else(|e| panic!("{}: {e}", full.display()))
}

/// The one line that starts with `before`, without it and without quotes.
fn after(text: &str, before: &str) -> String {
    let found: Vec<&str> = text
        .lines()
        .filter_map(|line| line.trim().strip_prefix(before))
        .collect();
    assert_eq!(found.len(), 1, "{before:?} is there {} times", found.len());
    found[0].trim_matches(['"', ';', ' ']).to_string()
}

#[test]
fn the_package_and_ci_use_one_release_and_the_agent_accepts_it() {
    let nix = repository_file("nix/cloud-hypervisor.nix");
    let workflow = repository_file(".github/workflows/ci.yml");
    let ci = workflow
        .split("- name: ")
        .find(|step| step.starts_with("Install Cloud Hypervisor\n"))
        .expect("CI installs Cloud Hypervisor");
    let packaged = after(&nix, "version = ");
    assert_eq!(after(ci, "version=v"), packaged);
    assert!(
        nix.contains(&after(ci, "sha256=")),
        "CI checks another digest than the package"
    );
    assert!(judge(&format!("cloud-hypervisor v{packaged}")).is_ok());
}

/// A guest that is moved between the two keeps the path.
#[test]
fn debian_and_nixos_have_the_same_firmware_at_the_same_place() {
    let nix = repository_file("nix/cloud-hypervisor-firmware.nix");
    let docs = repository_file("docs/install.md");
    let digest = after(&nix, "sha256 = ");
    let release = after(&nix, "release = ");
    assert!(docs.contains(&format!("{digest}  CLOUDHV.fd")), "{digest}");
    assert!(
        docs.contains(&format!("/{release}/CLOUDHV.fd")),
        "{release}"
    );
    assert!(docs.contains(&format!(" CLOUDHV.fd {CLOUD_HYPERVISOR_FIRMWARE}\n")));
    let module = repository_file("nix/node.nix");
    assert!(module.contains(&format!("\"L+ {CLOUD_HYPERVISOR_FIRMWARE} ")));
}

#[test]
fn the_preinst_asks_for_the_release_the_agent_asks_for() {
    let script = repository_file("nix/debian-preinst.sh");
    let minimum = CLOUD_HYPERVISOR_MINIMUM;
    assert_eq!(after(&script, "MIN_MAJOR="), minimum.major.to_string());
    assert_eq!(after(&script, "MIN_MINOR="), minimum.minor.to_string());
    let refused = CLOUD_HYPERVISOR_REFUSED;
    let refused = format!("{}.{}", refused.major, refused.minor);
    assert_eq!(after(&script, "REFUSED="), refused);
}

/// A machine that is a directory: a seed and a hypervisor that says `version`.
struct FakeRoot(PathBuf);

impl FakeRoot {
    fn new(name: &str) -> Self {
        let root =
            std::env::temp_dir().join(format!("velstra-preinst-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("usr/bin")).unwrap();
        Self(root)
    }

    fn seed(self, dir: &str, text: &str) -> Self {
        std::fs::create_dir_all(self.0.join(dir)).unwrap();
        std::fs::write(self.0.join(dir).join("node.env"), text).unwrap();
        self
    }

    /// Written by a shell: a file this process has open for writing cannot be
    /// executed while another test forks.
    fn hypervisor(self, says: &str) -> Self {
        let done = Command::new("sh")
            .arg("-c")
            .arg("printf '#!/bin/sh\\necho \"%s\"\\n' \"$1\" > \"$2\" && chmod 755 \"$2\"")
            .args(["sh", says])
            .arg(self.0.join("usr/bin/cloud-hypervisor"))
            .status()
            .unwrap();
        assert!(done.success());
        self
    }

    fn preinst(&self, args: &[&str]) -> Output {
        Command::new("sh")
            .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("../nix/debian-preinst.sh"))
            .args(args)
            .env("VELSTRA_PREINST_ROOT", &self.0)
            .output()
            .unwrap()
    }
}

impl Drop for FakeRoot {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

const SEED: &str = "VELSTRA_ROLES=hypervisor,pool\nVELSTRA_VMM=cloud-hypervisor\n";
const UPGRADE: [&str; 2] = ["upgrade", "0.1.0"];

#[test]
fn an_upgrade_is_judged_exactly_as_the_agent_will_judge_the_machine() {
    let releases = [
        "cloud-hypervisor v54.2",
        "cloud-hypervisor v54.10",
        "cloud-hypervisor v55.0",
        "cloud-hypervisor 55.0.0",
        "cloud-hypervisor v55.1",
        "cloud-hypervisor 54.2.0",
        "cloud-hypervisor v54.1",
        "cloud-hypervisor v53.1",
        "cloud-hypervisor 45.0.0",
        "cloud-hypervisor v9.9",
        "cloud-hypervisor v54.2-31-gabc123",
        "cloud-hypervisor v55.x",
        "cloud-hypervisor v55",
        "something else v99.0",
        "",
    ];
    for says in releases {
        let machine = FakeRoot::new("judged")
            .seed("etc/velstra", SEED)
            .hypervisor(says);
        let done = machine.preinst(&UPGRADE);
        assert_eq!(done.status.success(), judge(says).is_ok(), "{says:?}");
        if !done.status.success() {
            let said = String::from_utf8_lossy(&done.stderr).into_owned();
            assert!(said.contains("was not upgraded"), "{said}");
            assert!(
                said.contains(&CLOUD_HYPERVISOR_MINIMUM.to_string()),
                "{said}"
            );
        }
    }
}

#[test]
fn a_missing_hypervisor_stops_the_upgrade_and_an_old_seed_is_found_too() {
    let missing = FakeRoot::new("missing").seed("etc/velstra", SEED);
    assert!(!missing.preinst(&UPGRADE).status.success());
    let old_place = FakeRoot::new("old-place")
        .seed("var/lib/velstra", SEED)
        .hypervisor("cloud-hypervisor v50.0");
    assert!(!old_place.preinst(&UPGRADE).status.success());
}

#[test]
fn a_machine_that_starts_no_guests_with_it_is_never_stopped() {
    let old = "cloud-hypervisor v45.0";
    let qemu = FakeRoot::new("qemu")
        .seed(
            "etc/velstra",
            "VELSTRA_ROLES=hypervisor\nVELSTRA_VMM=qemu\n",
        )
        .hypervisor(old);
    assert!(qemu.preinst(&UPGRADE).status.success());
    let pool = FakeRoot::new("pool")
        .seed(
            "etc/velstra",
            "VELSTRA_ROLES=pool\nVELSTRA_VMM=cloud-hypervisor\n",
        )
        .hypervisor(old);
    assert!(pool.preinst(&UPGRADE).status.success());
    let no_seed = FakeRoot::new("no-seed").hypervisor(old);
    assert!(no_seed.preinst(&UPGRADE).status.success());
    let first_install = FakeRoot::new("install")
        .seed("etc/velstra", SEED)
        .hypervisor(old);
    assert!(first_install.preinst(&["install"]).status.success());
}

/// Also for a first installation, and past every reason to look no further at
/// the hypervisor.
#[test]
fn a_unit_an_operator_wrote_is_kept_beside_the_packaged_one() {
    let unit = "velstra-fabric-controller.service";
    for (nth, args) in [&["install"][..], &UPGRADE[..]].into_iter().enumerate() {
        let machine = FakeRoot::new(&format!("unit-{nth}"));
        let (theirs, kept) = (
            machine.0.join("lib/systemd/system"),
            machine.0.join("etc/systemd/system"),
        );
        std::fs::create_dir_all(&theirs).unwrap();
        std::fs::create_dir_all(&kept).unwrap();
        std::fs::write(theirs.join(unit), "theirs").unwrap();
        assert!(machine.preinst(args).status.success());
        let after = std::fs::read_to_string(kept.join(unit)).unwrap();
        assert_eq!(after, "theirs", "{args:?}");

        // One that is already there is what runs, and stays.
        std::fs::write(kept.join(unit), "edited").unwrap();
        assert!(machine.preinst(args).status.success());
        let after = std::fs::read_to_string(kept.join(unit)).unwrap();
        assert_eq!(after, "edited", "{args:?}");
    }
}
