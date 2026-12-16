//! A strict reader of the **one** ustar form noetl/cli writes (`src/bundle/mod.rs`
//! `write` / `append_member`). Hand-written, with no `tar` crate: the catalog accepts
//! a bundle only if its bytes are exactly what that writer produces for the same
//! members, so a general tar parser would be parsing surface with nothing to admit.
//!
//! The canonical form, per member:
//!
//! * a 512-byte POSIX ustar header: the path in `name` (≤ 100 bytes), or split at the
//!   first `/` that fits into `prefix` (≤ 155) and `name` (≤ 100); mode `0000644`,
//!   uid/gid `0000000`, size as 11 octal digits, mtime `00000000000`, each field
//!   NUL-terminated; checksum as 6 octal digits, NUL, space; typeflag `'0'`; magic
//!   `ustar\0`, version `00`; empty link name, user and group names; every other
//!   byte zero;
//! * the data, zero-padded to a 512-byte boundary;
//!
//! then exactly two zero blocks and nothing after them. `manifest.json` is first, an
//! optional `signature.json` second, then `src/...` members in strictly ascending
//! byte order (the CLI's `BTreeMap` order).
//!
//! Every header is checked by **re-encoding** the canonical header for its parsed
//! (path, size) and comparing all 512 bytes, so any drift — mode, owner, mtime,
//! magic, link name, a different prefix split, a stray byte — is refused. Nothing is
//! allocated per member: members are borrowed slices of the (already size-capped)
//! input, and a member's size is checked against the caps and the input length
//! before it is used.

use std::collections::{BTreeMap, BTreeSet};

use catalog_extract::bundle::{
    check_member_path, ManifestError, MANIFEST, MAX_BUNDLE_BYTES, MAX_FILES, MAX_FILE_BYTES,
    SIGNATURE, SRC_PREFIX,
};

use super::BundleError;

const BLOCK: usize = 512;

/// The members of a structurally valid, canonical archive.
#[derive(Debug)]
pub(crate) struct Archive<'a> {
    /// The exact `manifest.json` bytes (what the bundle id hashes and a signature
    /// covers).
    pub manifest: &'a [u8],
    /// The exact `signature.json` bytes, when present.
    pub signature: Option<&'a [u8]>,
    /// Every `src/...` member, by path.
    pub members: BTreeMap<String, &'a [u8]>,
}

/// The canonical header noetl/cli writes for a regular file at `path` holding
/// `size` bytes; `None` when the path cannot be stored in a ustar header.
pub(crate) fn encode_header(path: &str, size: u64) -> Option<[u8; BLOCK]> {
    let (prefix, name) = ustar_split(path)?;
    let mut h = [0u8; BLOCK];
    h[..name.len()].copy_from_slice(name.as_bytes());
    put_octal(&mut h, 100, 8, 0o644);
    put_octal(&mut h, 108, 8, 0);
    put_octal(&mut h, 116, 8, 0);
    // 11 octal digits hold at most 8 GiB - 1; the caps are far below that.
    if size >= 1 << 33 {
        return None;
    }
    put_octal(&mut h, 124, 12, size);
    put_octal(&mut h, 136, 12, 0);
    h[156] = b'0';
    h[257..263].copy_from_slice(b"ustar\0");
    h[263..265].copy_from_slice(b"00");
    h[345..345 + prefix.len()].copy_from_slice(prefix.as_bytes());
    h[148..156].copy_from_slice(b"        ");
    let sum: u32 = h.iter().map(|b| u32::from(*b)).sum();
    let text = format!("{sum:06o}\0 ");
    h[148..156].copy_from_slice(text.as_bytes());
    Some(h)
}

/// `width - 1` zero-padded octal digits at `at`, then the NUL already there.
fn put_octal(h: &mut [u8; BLOCK], at: usize, width: usize, value: u64) {
    let text = format!("{:0w$o}", value, w = width - 1);
    h[at..at + width - 1].copy_from_slice(text.as_bytes());
}

/// The CLI's `ustar_split`: the whole path in `name` when it fits, else the first
/// `/` that leaves a prefix ≤ 155 bytes and a non-empty name ≤ 100 bytes.
fn ustar_split(path: &str) -> Option<(&str, &str)> {
    if path.len() <= 100 {
        return Some(("", path));
    }
    path.match_indices('/')
        .map(|(i, _)| (&path[..i], &path[i + 1..]))
        .find(|(prefix, name)| prefix.len() <= 155 && !name.is_empty() && name.len() <= 100)
}

/// Strict octal: `digits` ASCII octal digits, then one NUL.
fn parse_octal(field: &[u8]) -> Option<u64> {
    let (&last, digits) = field.split_last()?;
    if last != 0 || digits.is_empty() || !digits.iter().all(|b| (b'0'..=b'7').contains(b)) {
        return None;
    }
    digits.iter().try_fold(0u64, |acc, d| {
        acc.checked_mul(8)?.checked_add(u64::from(d - b'0'))
    })
}

/// A NUL-terminated header text field: the bytes before the first NUL (all of it
/// when there is none).
fn text_field(field: &[u8]) -> &[u8] {
    let end = field.iter().position(|b| *b == 0).unwrap_or(field.len());
    &field[..end]
}

fn manifest_error(e: ManifestError) -> BundleError {
    match e {
        ManifestError::LimitExceeded(r) => BundleError::LimitExceeded(r),
        other => BundleError::Malformed(other.reason()),
    }
}

/// Why an entry that is not a regular file is refused.
fn forbidden_entry(typeflag: u8) -> &'static str {
    match typeflag {
        b'x' | b'g' => "PAX extended header entries are not accepted",
        b'L' | b'K' => "GNU long-name entries are not accepted",
        b'1' => "hard links are not accepted",
        b'2' => "symbolic links are not accepted",
        b'3' => "character devices are not accepted",
        b'4' => "block devices are not accepted",
        b'5' => "directories are not accepted",
        b'6' => "FIFOs are not accepted",
        b'7' => "contiguous files are not accepted",
        0 => "old-style (pre-POSIX) regular file entries are not accepted",
        _ => "unsupported tar entry type",
    }
}

/// Walk `bytes` as a canonical bundle archive (module docs). Refuses at the first
/// problem; checks only structure, never the manifest's content.
pub(crate) fn read(bytes: &[u8]) -> Result<Archive<'_>, BundleError> {
    if bytes.len() as u64 > MAX_BUNDLE_BYTES {
        return Err(BundleError::LimitExceeded("bundle larger than 64 MiB"));
    }
    if !bytes.len().is_multiple_of(BLOCK) {
        return Err(BundleError::Malformed(
            "archive is not a whole number of 512-byte blocks",
        ));
    }
    let mut off = 0usize;
    let mut order: Vec<(String, &[u8])> = Vec::new();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    loop {
        let Some(h) = bytes.get(off..off + BLOCK) else {
            return Err(BundleError::Malformed(
                "archive ends without an end-of-archive marker",
            ));
        };
        if h.iter().all(|b| *b == 0) {
            let Some(second) = bytes.get(off + BLOCK..off + 2 * BLOCK) else {
                return Err(BundleError::Malformed(
                    "archive ends without its second end-of-archive block",
                ));
            };
            if second.iter().any(|b| *b != 0) || off + 2 * BLOCK != bytes.len() {
                return Err(BundleError::NotCanonical(
                    "data after the end-of-archive marker",
                ));
            }
            break;
        }
        if order.len() >= MAX_FILES {
            return Err(BundleError::LimitExceeded("more than 4096 archive members"));
        }
        let typeflag = h[156];
        if typeflag != b'0' {
            return Err(BundleError::Malformed(forbidden_entry(typeflag)));
        }
        let Some(recorded) = parse_checksum(&h[148..156]) else {
            return Err(BundleError::NotCanonical(
                "non-canonical header checksum field",
            ));
        };
        let actual: u32 = h[..148]
            .iter()
            .chain(b"        ".iter())
            .chain(h[156..].iter())
            .map(|b| u32::from(*b))
            .sum();
        if recorded != actual {
            return Err(BundleError::Malformed("header checksum mismatch"));
        }
        let Some(size) = parse_octal(&h[124..136]) else {
            return Err(BundleError::NotCanonical("non-canonical member size field"));
        };
        if size > MAX_FILE_BYTES {
            return Err(BundleError::LimitExceeded("member larger than 16 MiB"));
        }
        let name = text_field(&h[0..100]);
        let prefix = text_field(&h[345..500]);
        if !name.is_ascii() || !prefix.is_ascii() {
            return Err(BundleError::Malformed("member path is not ASCII"));
        }
        let path = if prefix.is_empty() {
            String::from_utf8_lossy(name).into_owned()
        } else {
            format!(
                "{}/{}",
                String::from_utf8_lossy(prefix),
                String::from_utf8_lossy(name)
            )
        };
        check_member_path(&path).map_err(manifest_error)?;
        match encode_header(&path, size) {
            Some(expected) if expected[..] == h[..] => {}
            _ => return Err(BundleError::NotCanonical("non-canonical member header")),
        }
        // `size` ≤ 16 MiB, so this cannot overflow.
        let size = size as usize;
        let start = off + BLOCK;
        let padded = size.div_ceil(BLOCK) * BLOCK;
        let Some(region) = bytes.get(start..start + padded) else {
            return Err(BundleError::Malformed("archive member is truncated"));
        };
        let (data, padding) = region.split_at(size);
        if padding.iter().any(|b| *b != 0) {
            return Err(BundleError::NotCanonical("non-zero member padding"));
        }
        if !seen.insert(path.clone()) {
            return Err(BundleError::Malformed("duplicate archive member"));
        }
        order.push((path, data));
        off = start + padded;
    }

    let mut it = order.into_iter();
    let Some((first, manifest)) = it.next() else {
        return Err(BundleError::Malformed("empty archive"));
    };
    if first != MANIFEST {
        return Err(BundleError::NotCanonical(
            "manifest.json is not the first member",
        ));
    }
    let mut signature = None;
    let mut members = BTreeMap::new();
    let mut last: Option<String> = None;
    for (i, (path, data)) in it.enumerate() {
        if last.as_ref().is_some_and(|l| *l >= path) {
            return Err(BundleError::NotCanonical(
                "archive members are not in canonical order",
            ));
        }
        last = Some(path.clone());
        if path == SIGNATURE {
            // Ascending order puts it right after the manifest; anywhere else is
            // already refused above, but say so precisely.
            if i != 0 {
                return Err(BundleError::NotCanonical(
                    "signature.json is not the second member",
                ));
            }
            signature = Some(data);
        } else if path.starts_with(SRC_PREFIX) {
            members.insert(path, data);
        } else {
            return Err(BundleError::Malformed("archive member outside src/"));
        }
    }
    Ok(Archive {
        manifest,
        signature,
        members,
    })
}

/// The checksum field as the CLI writes it: 6 octal digits, NUL, space.
fn parse_checksum(field: &[u8]) -> Option<u32> {
    if field.len() != 8 || field[6] != 0 || field[7] != b' ' {
        return None;
    }
    let digits = &field[..6];
    if !digits.iter().all(|b| (b'0'..=b'7').contains(b)) {
        return None;
    }
    Some(
        digits
            .iter()
            .fold(0u32, |acc, d| acc * 8 + u32::from(d - b'0')),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strict_octal() {
        assert_eq!(parse_octal(b"00000000017\0"), Some(15));
        assert_eq!(parse_octal(b"0000000001 \0"), None);
        assert_eq!(parse_octal(b"00000000017 "), None);
        assert_eq!(parse_octal(b"00000000018\0"), None);
        assert_eq!(parse_checksum(b"001234\0 "), Some(0o1234));
        assert_eq!(parse_checksum(b"001234 \0"), None);
    }

    #[test]
    fn long_paths_split_at_the_first_fitting_slash() {
        let path = format!("src/{}/{}", "d".repeat(120), "f".repeat(60));
        let (prefix, name) = ustar_split(&path).expect("splits");
        assert_eq!(prefix, format!("src/{}", "d".repeat(120)));
        assert_eq!(name, "f".repeat(60));
        let h = encode_header(&path, 3).expect("header");
        assert_eq!(text_field(&h[345..500]), prefix.as_bytes());
        // A single 101-byte component cannot be stored.
        assert!(encode_header(&"a".repeat(101), 0).is_none());
    }
}
