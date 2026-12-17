//! The vendored copy of fabric's service contract, checked rather than hoped for.
//!
//! This agent speaks to fabric's orchestrator over gRPC, so it needs the schema.
//! It is a copy (see `proto/vendor/README.md` for why a dependency would not do),
//! and the one honest cost of a copy is that it can fall behind the original
//! without anybody noticing until a field means something else.

use std::path::{Path, PathBuf};

fn vendored() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("proto/vendor/velstra.proto")
}

fn digest(bytes: &[u8]) -> String {
    use sha2::Digest;
    sha2::Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

#[test]
fn the_vendored_copy_is_the_file_its_digest_says_it_is() {
    let recorded = std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("proto/vendor/velstra.proto.sha256"),
    )
    .expect("the recorded digest");
    let actual = digest(&std::fs::read(vendored()).expect("the vendored proto"));
    assert_eq!(
        actual,
        recorded.trim(),
        "the vendored proto was edited in place. It is somebody else's contract: change it in \
         fabric, copy it here, and move the digest with it"
    );
}

#[test]
fn the_vendored_copy_matches_fabric_when_fabric_is_here() {
    // Skips loudly rather than failing. A red test on a machine that simply does
    // not have the other repository checked out is a test people learn to
    // scroll past, and this one has real work to do on the machines that do.
    // A Cloud change can be reviewed alongside an unmerged Fabric worktree.
    // Point this check at that worktree explicitly instead of comparing the
    // new client contract with an older checkout of Fabric's main branch.
    let source = std::env::var_os("VELSTRA_FABRIC_PROTO_SOURCE").map(PathBuf::from);
    let candidates = [
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../fabric/velstra-proto/proto/velstra.proto"),
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../fabric/velstra-proto/proto/velstra.proto"),
    ];
    let Some(theirs) = source
        .as_ref()
        .or_else(|| candidates.iter().find(|p| p.exists()))
    else {
        // Where the checkout is a precondition rather than a convenience — CI,
        // which checks out the revision pinned in `ci/fabric.rev` — a missing
        // one is a broken gate, and a skip there would pass for the wrong
        // reason.
        assert!(
            std::env::var_os("VELSTRA_FABRIC_REQUIRED").is_none(),
            "VELSTRA_FABRIC_REQUIRED is set, and no fabric checkout was found beside this \
             repository. Check it out first: ci/checkout-fabric.sh"
        );
        eprintln!("skipped: the fabric repository is not checked out beside this one");
        return;
    };
    let theirs = std::fs::read(theirs).expect("fabric's proto");
    let ours = std::fs::read(vendored()).expect("the vendored proto");
    assert_eq!(
        digest(&ours),
        digest(&theirs),
        "the vendored copy differs from fabric's. Refresh it, its digest and the pin in \
         ci/fabric.rev together, as velstra-cloud-fabric/proto/vendor/README.md describes"
    );
}
