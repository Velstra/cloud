//! What an image's first bytes have to say before anything converts it.
//!
//! Two rules. An image is in the format its record names, and an image is
//! **self-contained**: every byte a guest will see is in the file the digest
//! was taken of. A qcow2 that names a second file is not.
//!
//! Pure, because two parties ask: the controller while it reads the bytes once
//! to verify them, so the reason lands on the image's status, and every node
//! before it converts its own copy.
//!
//! Field offsets are those of `docs/interop/qcow2.rst` in the QEMU source.

use crate::resources::ImageFormat;

/// How much of a file has to be read to judge it. The header and everything
/// that extends it are in the first cluster, and a cluster is at most 2 MiB.
pub const HEAD_BYTES: usize = 2 << 20;

/// The largest disk an image may hold, by what its header says.
pub const LARGEST_DISK_BYTES: u64 = 4 << 40;

const MAGIC: [u8; 4] = [b'Q', b'F', b'I', 0xfb];

const V2_HEADER_BYTES: usize = 72;
const V3_HEADER_BYTES: usize = 104;
const CLUSTER_BITS: std::ops::RangeInclusive<u32> = 9..=21;

/// The incompatible features an image may have: it was not closed cleanly, it
/// is compressed with something other than zlib, it has extended L2 entries.
/// None of them points outside the file. "Corrupt" (bit 1) and "external data
/// file" (bit 2) are missing on purpose, and so is every bit without a meaning
/// yet: a reader that does not know one must not open the file.
const ALLOWED_FEATURES: u64 = 1 | (1 << 3) | (1 << 4);
const CORRUPT: u64 = 1 << 1;
const EXTERNAL_DATA: u64 = 1 << 2;

const EXTENSION_END: u32 = 0;
const EXTENSION_DATA_FILE: u32 = 0x4441_5441;

/// Judge an image: its start, as [`check`] does, and how large its disk is.
///
/// `file_bytes` is the size of the whole file, which is the size of a raw disk.
/// The answer is the size of the disk.
pub fn check_image(head: &[u8], file_bytes: u64, recorded: ImageFormat) -> Result<u64, String> {
    let disk = check(head, recorded)?.unwrap_or(file_bytes);
    if disk > LARGEST_DISK_BYTES {
        return Err(format!(
            "it claims to hold {} GiB, and {} GiB is the most an image may",
            disk.div_ceil(1 << 30),
            LARGEST_DISK_BYTES >> 30
        ));
    }
    Ok(disk)
}

/// Judge the start of a file against the format its record names.
///
/// `head` is the first [`HEAD_BYTES`] of the file, or all of a shorter one.
/// The answer is the size of the disk inside, when the format states one.
pub fn check(head: &[u8], recorded: ImageFormat) -> Result<Option<u64>, String> {
    match (recorded, head.starts_with(&MAGIC)) {
        (ImageFormat::Raw, false) => Ok(None),
        (ImageFormat::Raw, true) => Err(
            "the image is recorded as raw and its first bytes are a qcow2 header; \
             correct spec.format on the image"
                .into(),
        ),
        (ImageFormat::Qcow2, false) => Err(
            "the image is recorded as qcow2 and does not start with a qcow2 header; \
             correct spec.format on the image"
                .into(),
        ),
        (ImageFormat::Qcow2, true) => self_contained(head).map(Some),
    }
}

/// The size of the disk in a qcow2 that needs no other file.
fn self_contained(head: &[u8]) -> Result<u64, String> {
    if head.len() < V2_HEADER_BYTES {
        return Err(truncated());
    }
    let (features, header_bytes) = match u32_at(head, 4)? {
        2 => (0, V2_HEADER_BYTES),
        3 => {
            let length = u32_at(head, 100)? as usize;
            if length < V3_HEADER_BYTES || length % 8 != 0 {
                return Err(format!(
                    "the qcow2 header claims a length of {length} bytes"
                ));
            }
            (u64_at(head, 72)?, length)
        }
        other => return Err(format!("qcow2 version {other} is not supported")),
    };
    if u64_at(head, 8)? != 0 || u32_at(head, 16)? != 0 {
        return Err(not_self_contained("a backing file"));
    }
    if features & EXTERNAL_DATA != 0 {
        return Err(not_self_contained("an external data file"));
    }
    if features & CORRUPT != 0 {
        return Err("the qcow2 image is marked corrupt; repair or rebuild it".into());
    }
    if features & !ALLOWED_FEATURES != 0 {
        return Err(format!(
            "the qcow2 image needs features this platform does not know ({:#x})",
            features & !ALLOWED_FEATURES
        ));
    }
    if u32_at(head, 32)? != 0 {
        return Err("the qcow2 image is encrypted, and there is no key for it here".into());
    }
    let cluster_bits = u32_at(head, 20)?;
    if !CLUSTER_BITS.contains(&cluster_bits) {
        return Err(format!(
            "the qcow2 header claims clusters of 2^{cluster_bits} bytes"
        ));
    }
    let cluster = 1 << cluster_bits;
    if header_bytes > cluster {
        return Err("the qcow2 header is longer than its cluster".into());
    }
    check_extensions(head, header_bytes, cluster)?;
    u64_at(head, 24)
}

/// Walk the header extensions, which end with an empty one or the cluster.
fn check_extensions(head: &[u8], from: usize, cluster: usize) -> Result<(), String> {
    let mut at = from;
    while at + 8 <= cluster {
        let kind = u32_at(head, at)?;
        if kind == EXTENSION_END {
            return Ok(());
        }
        if kind == EXTENSION_DATA_FILE {
            return Err(not_self_contained("an external data file"));
        }
        let length = u32_at(head, at + 4)? as usize;
        if length > cluster {
            return Err("a qcow2 header extension is longer than its cluster".into());
        }
        at += 8 + length.next_multiple_of(8);
    }
    Ok(())
}

fn not_self_contained(what: &str) -> String {
    format!(
        "an image must be self-contained, and this qcow2 names {what}; \
         publish it again as one file (`qemu-img convert -O qcow2` makes one)"
    )
}

fn truncated() -> String {
    "the file ends inside its qcow2 header".into()
}

fn u32_at(head: &[u8], at: usize) -> Result<u32, String> {
    head.get(at..at + 4)
        .and_then(|b| b.try_into().ok())
        .map(u32::from_be_bytes)
        .ok_or_else(truncated)
}

fn u64_at(head: &[u8], at: usize) -> Result<u64, String> {
    head.get(at..at + 8)
        .and_then(|b| b.try_into().ok())
        .map(u64::from_be_bytes)
        .ok_or_else(truncated)
}

#[cfg(test)]
mod tests {
    use super::*;

    const GIB: u64 = 1 << 30;

    /// A header as `qemu-img create` writes it, with room for extensions.
    fn header(version: u32) -> Vec<u8> {
        let mut head = vec![0u8; 1 << 16];
        head[..4].copy_from_slice(&MAGIC);
        put32(&mut head, 4, version);
        put32(&mut head, 20, 16);
        put64(&mut head, 24, 10 * GIB);
        if version == 3 {
            put32(&mut head, 96, 4);
            put32(&mut head, 100, 112);
        }
        head
    }

    fn put32(head: &mut [u8], at: usize, value: u32) {
        head[at..at + 4].copy_from_slice(&value.to_be_bytes());
    }

    fn put64(head: &mut [u8], at: usize, value: u64) {
        head[at..at + 8].copy_from_slice(&value.to_be_bytes());
    }

    fn refusal(head: &[u8]) -> String {
        check(head, ImageFormat::Qcow2).expect_err("accepted")
    }

    #[test]
    fn a_self_contained_image_says_how_big_its_disk_is() {
        for version in [2, 3] {
            assert_eq!(
                check(&header(version), ImageFormat::Qcow2),
                Ok(Some(10 * GIB)),
                "version {version}"
            );
        }
    }

    #[test]
    fn an_image_may_hold_as_much_as_the_limit_and_no_more() {
        let mut head = header(3);
        for (disk, fits) in [
            (LARGEST_DISK_BYTES, true),
            (LARGEST_DISK_BYTES + 1, false),
            (u64::MAX, false),
        ] {
            put64(&mut head, 24, disk);
            let qcow2 = check_image(&head, 512, ImageFormat::Qcow2);
            let raw = check_image(b"a boot sector", disk, ImageFormat::Raw);
            assert_eq!(qcow2.is_ok(), fits, "{disk}: {qcow2:?}");
            assert_eq!(raw, qcow2);
        }
    }

    #[test]
    fn the_harmless_features_are_accepted() {
        for bit in [0, 3, 4] {
            let mut head = header(3);
            put64(&mut head, 72, 1 << bit);
            assert!(check(&head, ImageFormat::Qcow2).is_ok(), "bit {bit}");
        }
    }

    #[test]
    fn an_image_that_needs_a_second_file_is_refused() {
        let mut offset = header(3);
        put64(&mut offset, 8, 0x200);
        assert!(refusal(&offset).contains("self-contained"));

        let mut length = header(2);
        put32(&mut length, 16, 12);
        assert!(refusal(&length).contains("self-contained"));

        let mut feature = header(3);
        put64(&mut feature, 72, 1 << 2);
        assert!(refusal(&feature).contains("self-contained"));

        // Named after another extension, and without the feature bit.
        let mut extension = header(3);
        put32(&mut extension, 112, 0x6803_f857);
        put32(&mut extension, 116, 5);
        put32(&mut extension, 128, EXTENSION_DATA_FILE);
        put32(&mut extension, 132, 8);
        assert!(refusal(&extension).contains("self-contained"));
    }

    #[test]
    fn what_this_reader_does_not_know_is_refused() {
        for bit in [1, 5, 40, 63] {
            let mut head = header(3);
            put64(&mut head, 72, 1 << bit);
            assert!(check(&head, ImageFormat::Qcow2).is_err(), "bit {bit}");
        }
        for version in [0, 1, 4] {
            let mut head = header(3);
            put32(&mut head, 4, version);
            assert!(refusal(&head).contains("version"), "version {version}");
        }
        let mut encrypted = header(3);
        put32(&mut encrypted, 32, 2);
        assert!(refusal(&encrypted).contains("encrypted"));
        let mut clusters = header(3);
        put32(&mut clusters, 20, 40);
        assert!(refusal(&clusters).contains("clusters"));
        let mut short = header(3);
        put32(&mut short, 100, 80);
        assert!(refusal(&short).contains("length"));
        let mut long = header(3);
        put32(&mut long, 100, 1 << 20);
        assert!(refusal(&long).contains("longer than its cluster"));
        let mut long_extension = header(3);
        put32(&mut long_extension, 112, 0x6803_f857);
        put32(&mut long_extension, 116, u32::MAX);
        assert!(refusal(&long_extension).contains("extension"));
    }

    #[test]
    fn a_file_that_ends_inside_its_header_is_refused_and_does_not_panic() {
        let whole = header(3);
        for length in 4..V3_HEADER_BYTES {
            assert!(
                check(&whole[..length], ImageFormat::Qcow2).is_err(),
                "{length} bytes were enough"
            );
        }
    }

    #[test]
    fn a_file_is_what_its_record_says_or_it_is_refused() {
        assert_eq!(check(b"any disk at all", ImageFormat::Raw), Ok(None));
        assert_eq!(check(b"", ImageFormat::Raw), Ok(None));
        let as_raw = check(&header(3), ImageFormat::Raw).unwrap_err();
        assert!(as_raw.contains("recorded as raw"), "{as_raw}");
        let as_qcow2 = check(b"any disk at all", ImageFormat::Qcow2).unwrap_err();
        assert!(as_qcow2.contains("recorded as qcow2"), "{as_qcow2}");
    }
}
