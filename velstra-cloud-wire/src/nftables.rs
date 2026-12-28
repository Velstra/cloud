//! Whether the `nft` of this machine knows the rules a node writes.
//!
//! Asked by the node agent when it starts and by `velstra-cloud-node setup`
//! before it writes a seed. The program is asked and not its version number: a
//! distribution may have added the words to an older release.

use crate::probe;

/// The words not every release knows, in a table that is never loaded: which
/// address an IPv6 neighbour advertisement is about.
pub const NEWEST_RULE: &str = "table bridge velstra-probe {
  chain probe {
    icmpv6 type nd-neighbor-advert icmpv6 taddr fe80::1 accept
  }
}
";

/// What a machine needs, for the end of a sentence.
const NEEDED: &str = "a node with guests needs nftables";
const NEEDED_FOR_A_GATEWAY: &str = "a node that is the gateway for its guests needs an nftables \
                                    that knows `icmpv6 taddr`, as the one of Debian 13 does";

/// Ask whether there is a `binary`, and let it read the rule without loading it if
/// this node `is_gateway`: only such a node writes it, see `local_network`.
///
/// The error is a sentence for an operator. Only a program that is missing or
/// does not know the words is refused. Whether this process may load rules, and
/// whether the kernel takes them, is another question: `nft` reads the words
/// first and complains about the rest afterwards.
pub fn check_nftables(binary: &str, is_gateway: bool) -> Result<(), String> {
    let release =
        probe::run(binary, &["--version"], "").map_err(|why| format!("{why}; {NEEDED}"))?;
    if !is_gateway {
        return Ok(());
    }
    let output = probe::run(binary, &["-c", "-f", "-"], NEWEST_RULE)
        .map_err(|why| format!("{why}; {NEEDED_FOR_A_GATEWAY}"))?;
    if !String::from_utf8_lossy(&output.stderr).contains("syntax error") {
        return Ok(());
    }
    let release = String::from_utf8_lossy(&release.stdout);
    Err(format!(
        "{binary} is too old ({}); {NEEDED_FOR_A_GATEWAY}",
        release.trim()
    ))
}

#[cfg(test)]
mod tests {
    use std::{fs, path::PathBuf, process::Command};

    use super::*;

    /// A stand-in for `nft` that says `complaint` about every ruleset.
    fn nft(name: &str, complaint: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("velstra-nft-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("nft");
        let script = format!(
            "#!/bin/sh\n[ \"$1\" = --version ] && {{ echo 'nftables v1.0.6 (Lester Gooch #5)'; exit; }}\n\
             cat >/dev/null\n[ -z '{complaint}' ] || {{ echo '{complaint}' >&2; exit 1; }}\n"
        );
        // By a shell: a file this process has open for writing cannot be executed
        // while another test forks.
        let written = Command::new("sh")
            .args([
                "-c",
                "printf '%s' \"$1\" > \"$2\" && chmod 755 \"$2\"",
                "sh",
            ])
            .arg(script)
            .arg(&file)
            .status()
            .unwrap();
        assert!(written.success());
        file
    }

    fn asked(name: &str, complaint: &str) -> Result<(), String> {
        check_nftables(nft(name, complaint).to_str().unwrap(), true)
    }

    #[test]
    fn one_that_does_not_know_the_words_is_named_with_what_is_needed() {
        let said = "/dev/stdin:3:43-47: Error: syntax error, unexpected string";
        let why = asked("old", said).unwrap_err();
        assert!(why.contains("too old (nftables v1.0.6"), "{why}");
        assert!(why.contains("Debian 13"), "{why}");
    }

    #[test]
    fn one_that_knows_them_is_accepted_whoever_asks() {
        assert_eq!(asked("new", ""), Ok(()));
        let said = "netlink: Error: cache initialization failed: Operation not permitted";
        assert_eq!(asked("unprivileged", said), Ok(()));
    }

    #[test]
    fn a_machine_without_one_is_refused() {
        for is_gateway in [true, false] {
            let why = check_nftables("/nowhere/nft", is_gateway).unwrap_err();
            assert!(why.contains("/nowhere/nft"), "{why}");
            assert!(why.contains("needs nftables"), "{why}");
        }
    }

    /// With Fabric, or without a network of its own, a node writes no such rule.
    #[test]
    fn an_old_one_is_enough_for_a_node_that_is_no_gateway() {
        let old = nft("no-gateway", "Error: syntax error, unexpected string");
        assert_eq!(check_nftables(old.to_str().unwrap(), false), Ok(()));
    }
}
