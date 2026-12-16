//! **The strict ustar reader's hardening corpus** (roadmap PR 18).
//!
//! Every archive here is refused with the exact category and reason, under an `Open`
//! policy (so the refusal is the archive's, not the trust policy's), before any
//! manifest is parsed: traversal, absolute and backslash paths, every non-regular
//! entry type (links, devices, directories, FIFOs, PAX and GNU extension records),
//! duplicates, depth / count / size over the caps, header drift (checksum, mode,
//! owner, mtime, magic, size encoding, prefix split, bytes hidden after a NUL),
//! padding, trailing data, short archives, missing end blocks, member order, and
//! members outside `src/` or not listed in the manifest.

mod common;

use catalog_extract::bundle::{MAX_BUNDLE_BYTES, MAX_FILES, MAX_FILE_BYTES};
use catalog_ingest::bundle::{self, BundleError};
use common::*;

fn verify(bytes: &[u8]) -> Result<bundle::VerifiedBundle, BundleError> {
    bundle::verify_bundle(bytes, NS, &open_trust())
}

/// The demo bundle's members (manifest first), then `extra`, then the end marker.
fn demo_then(extra: impl FnOnce(&mut Vec<u8>)) -> Vec<u8> {
    let fx = Fixture::demo();
    let mut out = Vec::new();
    append_member(&mut out, "manifest.json", &fx.manifest_bytes());
    for (path, data) in &fx.files {
        append_member(&mut out, path, data);
    }
    extra(&mut out);
    finish(&mut out);
    out
}

/// A demo archive with one more member whose header is `edit`ed (checksum fixed
/// afterwards unless `edit` returns false).
fn with_header(path: &str, data: &[u8], edit: impl FnOnce(&mut [u8; 512]) -> bool) -> Vec<u8> {
    demo_then(|out| {
        let mut h = header(path, data.len());
        if edit(&mut h) {
            fix_checksum(&mut h);
        }
        append_raw(out, &h, data);
    })
}

#[test]
fn the_baseline_demo_bundle_is_accepted() {
    let v = verify(&Fixture::demo().unsigned()).expect("baseline");
    assert_eq!(v.members().len(), 2);
    let signed = verify(&Fixture::demo().signed(&Key::test())).expect("signed baseline");
    assert!(signed.signer().is_some());
}

#[test]
fn unsafe_member_paths_are_refused() {
    let cases: [(&str, &str, BundleError); 8] = [
        (
            "traversal",
            "src/../evil.yaml",
            BundleError::Malformed("member path has an empty, '.' or '..' component"),
        ),
        (
            "dot component",
            "src/./a.yaml",
            BundleError::Malformed("member path has an empty, '.' or '..' component"),
        ),
        (
            "leading dot",
            "./src/a.yaml",
            BundleError::Malformed("member path has an empty, '.' or '..' component"),
        ),
        (
            "empty component",
            "src//a.yaml",
            BundleError::Malformed("member path has an empty, '.' or '..' component"),
        ),
        (
            "absolute",
            "/etc/passwd",
            BundleError::Malformed("absolute member path"),
        ),
        (
            "backslash",
            "src\\..\\evil.yaml",
            BundleError::Malformed("backslash in a member path"),
        ),
        (
            "non-ASCII",
            "src/\u{e9}.yaml",
            BundleError::Malformed("member path is not ASCII"),
        ),
        (
            "control character",
            "src/a\u{1b}.yaml",
            BundleError::Malformed("member path is not printable ASCII"),
        ),
    ];
    for (what, path, want) in cases {
        let bytes = demo_then(|out| append_member(out, path, b"x"));
        assert_eq!(verify(&bytes).expect_err(what), want, "{what}");
    }
}

#[test]
fn every_non_regular_entry_type_is_refused() {
    let cases: [(u8, &str); 12] = [
        (b'1', "hard links are not accepted"),
        (b'2', "symbolic links are not accepted"),
        (b'3', "character devices are not accepted"),
        (b'4', "block devices are not accepted"),
        (b'5', "directories are not accepted"),
        (b'6', "FIFOs are not accepted"),
        (b'7', "contiguous files are not accepted"),
        (b'x', "PAX extended header entries are not accepted"),
        (b'g', "PAX extended header entries are not accepted"),
        (b'L', "GNU long-name entries are not accepted"),
        (b'K', "GNU long-name entries are not accepted"),
        (
            0,
            "old-style (pre-POSIX) regular file entries are not accepted",
        ),
    ];
    for (flag, reason) in cases {
        let bytes = with_header("src/zz.yaml", b"", |h| {
            h[156] = flag;
            if flag == b'2' || flag == b'1' {
                h[157..157 + 11].copy_from_slice(b"/etc/passwd");
            }
            true
        });
        assert_eq!(
            verify(&bytes).expect_err(reason),
            BundleError::Malformed(reason),
            "typeflag {flag:#04x}"
        );
    }
    // A PAX record in front of everything (as `tar --format=pax` writes).
    let pax = b"29 path=src/../../etc/passwd\n";
    let mut out = Vec::new();
    let mut h = header("PaxHeaders/manifest.json", pax.len());
    h[156] = b'x';
    fix_checksum(&mut h);
    append_raw(&mut out, &h, pax);
    let fx = Fixture::demo();
    append_member(&mut out, "manifest.json", &fx.manifest_bytes());
    finish(&mut out);
    assert_eq!(
        verify(&out).expect_err("pax first"),
        BundleError::Malformed("PAX extended header entries are not accepted")
    );
}

#[test]
fn duplicates_are_refused() {
    let fx = Fixture::demo();
    let entry = &fx.files["src/entry.yaml"];
    let dup_src = demo_then(|out| append_member(out, "src/entry.yaml", entry));
    assert_eq!(
        verify(&dup_src).expect_err("dup src"),
        BundleError::Malformed("duplicate archive member")
    );
    let dup_manifest = demo_then(|out| append_member(out, "manifest.json", b"{}"));
    assert_eq!(
        verify(&dup_manifest).expect_err("dup manifest"),
        BundleError::Malformed("duplicate archive member")
    );
}

#[test]
fn caps_are_enforced_before_anything_is_used() {
    // Depth: 17 components (the CLI has no depth cap; the catalog's is 16).
    let deep = format!("src/{}x.yaml", "d/".repeat(15));
    assert_eq!(deep.split('/').count(), 17);
    assert_eq!(
        verify(&demo_then(|out| append_member(out, &deep, b"x"))).expect_err("deep"),
        BundleError::LimitExceeded("member path deeper than 16 components")
    );
    // Exactly 16 is structurally fine (refused later only as an unlisted member;
    // `src/z/…` sorts after the demo members, so the order is canonical).
    let ok_deep = format!("src/z/{}x.yaml", "d/".repeat(13));
    assert_eq!(ok_deep.split('/').count(), 16);
    assert_eq!(
        verify(&demo_then(|out| append_member(out, &ok_deep, b"x"))).expect_err("unlisted"),
        BundleError::Malformed("a bundle member is not listed in the manifest")
    );

    // Path length: 241 bytes (storable with a prefix split).
    let long = format!("src/{}/{}", "a".repeat(150), "b".repeat(86));
    assert_eq!(long.len(), 241);
    assert_eq!(
        verify(&demo_then(|out| append_member(out, &long, b"x"))).expect_err("long"),
        BundleError::LimitExceeded("member path longer than 240 bytes")
    );

    // Member size: a header claiming 16 MiB + 1 — refused from the header alone.
    let big = with_header("src/zz.yaml", b"", |h| {
        let text = format!("{:011o}", MAX_FILE_BYTES + 1);
        h[124..135].copy_from_slice(text.as_bytes());
        true
    });
    assert_eq!(
        verify(&big).expect_err("big member"),
        BundleError::LimitExceeded("member larger than 16 MiB")
    );

    // Member count: the manifest plus 4096 members is one over the cap.
    let fx = Fixture::demo();
    let mut out = Vec::new();
    append_member(&mut out, "manifest.json", &fx.manifest_bytes());
    for i in 0..MAX_FILES {
        append_member(&mut out, &format!("src/f{i:05}.yaml"), b"");
    }
    finish(&mut out);
    assert_eq!(
        verify(&out).expect_err("count"),
        BundleError::LimitExceeded("more than 4096 archive members")
    );

    // Whole bundle over 64 MiB.
    let huge = vec![0u8; MAX_BUNDLE_BYTES as usize + 512];
    assert_eq!(
        verify(&huge).expect_err("huge"),
        BundleError::LimitExceeded("bundle larger than 64 MiB")
    );
}

#[test]
fn header_drift_is_refused() {
    let not_canonical = BundleError::NotCanonical("non-canonical member header");
    type Edit = fn(&mut [u8; 512]) -> bool;
    let cases: [(&str, Edit, BundleError); 10] = [
        (
            "checksum mismatch",
            |h| {
                h[0] = b'y';
                false
            },
            BundleError::Malformed("header checksum mismatch"),
        ),
        (
            "checksum field in another encoding",
            |h| {
                // GNU style: 7 digits then NUL (the CLI writes 6, NUL, space).
                let sum: Vec<u8> = h[148..154].to_vec();
                h[148] = b'0';
                h[149..155].copy_from_slice(&sum);
                h[155] = 0;
                false
            },
            BundleError::NotCanonical("non-canonical header checksum field"),
        ),
        (
            "mode 0755",
            |h| {
                h[100..107].copy_from_slice(b"0000755");
                true
            },
            not_canonical,
        ),
        (
            "uid 1000",
            |h| {
                h[108..115].copy_from_slice(b"0001750");
                true
            },
            not_canonical,
        ),
        (
            "mtime set",
            |h| {
                h[136..147].copy_from_slice(b"14000000000");
                true
            },
            not_canonical,
        ),
        (
            "GNU magic",
            |h| {
                h[257..265].copy_from_slice(b"ustar  \0");
                true
            },
            not_canonical,
        ),
        (
            "user name set",
            |h| {
                h[265..269].copy_from_slice(b"root");
                true
            },
            not_canonical,
        ),
        (
            "size field space-terminated",
            |h| {
                h[135] = b' ';
                true
            },
            BundleError::NotCanonical("non-canonical member size field"),
        ),
        (
            "short path stored with a prefix split",
            |h| {
                h[..100].fill(0);
                h[..7].copy_from_slice(b"zz.yaml");
                h[345..348].copy_from_slice(b"src");
                true
            },
            not_canonical,
        ),
        (
            "bytes hidden after the name's NUL",
            |h| {
                h[20..24].copy_from_slice(b"evil");
                true
            },
            not_canonical,
        ),
    ];
    for (what, edit, want) in cases {
        let bytes = with_header("src/zz.yaml", b"", edit);
        assert_eq!(verify(&bytes).expect_err(what), want, "{what}");
    }
}

#[test]
fn padding_trailing_data_and_short_archives_are_refused() {
    // Non-zero padding after a member's data.
    let mut padded = demo_then(|out| append_member(out, "src/zz.yaml", b"abc"));
    let at = padded.len() - 1024 - 1;
    padded[at] = b'!';
    assert_eq!(
        verify(&padded).expect_err("padding"),
        BundleError::NotCanonical("non-zero member padding")
    );

    let valid = Fixture::demo().unsigned();
    let mut trailing = valid.clone();
    trailing.extend_from_slice(&[b'x'; 512]);
    assert_eq!(
        verify(&trailing).expect_err("trailing block"),
        BundleError::NotCanonical("data after the end-of-archive marker")
    );
    let mut third_zero = valid.clone();
    third_zero.extend_from_slice(&[0; 512]);
    assert_eq!(
        verify(&third_zero).expect_err("third zero block"),
        BundleError::NotCanonical("data after the end-of-archive marker")
    );
    let mut dirty_end = valid.clone();
    let n = dirty_end.len();
    dirty_end[n - 1] = 1;
    assert_eq!(
        verify(&dirty_end).expect_err("dirty end"),
        BundleError::NotCanonical("data after the end-of-archive marker")
    );
    let mut ragged = valid.clone();
    ragged.push(b'x');
    assert_eq!(
        verify(&ragged).expect_err("ragged"),
        BundleError::Malformed("archive is not a whole number of 512-byte blocks")
    );

    // Missing end blocks: none, or only one.
    let no_end = valid[..valid.len() - 1024].to_vec();
    assert_eq!(
        verify(&no_end).expect_err("no end"),
        BundleError::Malformed("archive ends without an end-of-archive marker")
    );
    let one_end = valid[..valid.len() - 512].to_vec();
    assert_eq!(
        verify(&one_end).expect_err("one end block"),
        BundleError::Malformed("archive ends without its second end-of-archive block")
    );

    // Truncated in the middle of a member's data.
    let mut short = Vec::new();
    append_member(&mut short, "manifest.json", &[b'{'; 2000]);
    short.truncate(1024);
    assert_eq!(
        verify(&short).expect_err("short"),
        BundleError::Malformed("archive member is truncated")
    );

    // Empty: no bytes at all, or only the end marker.
    assert_eq!(
        verify(&[]).expect_err("no bytes"),
        BundleError::Malformed("archive ends without an end-of-archive marker")
    );
    assert_eq!(
        verify(&[0; 1024]).expect_err("only end"),
        BundleError::Malformed("empty archive")
    );
}

#[test]
fn member_order_and_placement_are_canonical() {
    let fx = Fixture::demo();
    let m = fx.manifest_bytes();

    let mut out = Vec::new();
    append_member(&mut out, "src/child.yaml", &fx.files["src/child.yaml"]);
    append_member(&mut out, "manifest.json", &m);
    finish(&mut out);
    assert_eq!(
        verify(&out).expect_err("manifest second"),
        BundleError::NotCanonical("manifest.json is not the first member")
    );

    let mut out = Vec::new();
    append_member(&mut out, "manifest.json", &m);
    append_member(&mut out, "src/entry.yaml", &fx.files["src/entry.yaml"]);
    append_member(&mut out, "src/child.yaml", &fx.files["src/child.yaml"]);
    finish(&mut out);
    assert_eq!(
        verify(&out).expect_err("out of order"),
        BundleError::NotCanonical("archive members are not in canonical order")
    );

    let outside = demo_then(|out| append_member(out, "zz.txt", b"x"));
    assert_eq!(
        verify(&outside).expect_err("outside src"),
        BundleError::Malformed("archive member outside src/")
    );

    let unlisted = demo_then(|out| append_member(out, "src/zz.yaml", b"x"));
    assert_eq!(
        verify(&unlisted).expect_err("unlisted"),
        BundleError::Malformed("a bundle member is not listed in the manifest")
    );

    // A file on disk is size-capped before it is read.
    let dir = tempfile::tempdir().expect("td");
    let path = dir.path().join("x.noetl");
    let file = std::fs::File::create(&path).expect("create");
    file.set_len(MAX_BUNDLE_BYTES + 1).expect("sparse");
    assert_eq!(
        bundle::read_bundle_file(&path).expect_err("too big"),
        BundleError::LimitExceeded("bundle larger than 64 MiB")
    );
    assert_eq!(
        bundle::read_bundle_file(dir.path()).expect_err("a directory"),
        BundleError::Unreadable("the bundle is not a regular file")
    );
    assert_eq!(
        bundle::read_bundle_file(&dir.path().join("missing.noetl")).expect_err("missing"),
        BundleError::Unreadable("cannot stat the bundle file")
    );
}
