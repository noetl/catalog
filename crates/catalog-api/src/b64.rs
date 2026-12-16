//! **Strict standard base64** (RFC 4648 §4), decode only, std only (roadmap PR 20a:
//! `content_b64` of the v2 publish / import bodies; no base64 crate is a dependency
//! of this crate, and one is not added for a decoder this small).
//!
//! Strict means exactly one spelling of every byte string is accepted:
//!
//! * the standard alphabet `A–Z a–z 0–9 + /` only (no URL-safe `-` / `_`);
//! * **padding required**: the length is a multiple of 4, `=` appears only as the
//!   last one or two characters of the final quantum;
//! * **no whitespace or line breaks** anywhere;
//! * **canonical trailing bits**: the unused low bits of the last symbol before the
//!   padding must be zero (so `QQ==` decodes, `QR==` is refused);
//! * the empty string decodes to the empty byte string.
//!
//! The error is fieldless: it never carries any part of the input.

/// Why a string is not strict standard base64. Carries no input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InvalidBase64;

impl std::fmt::Display for InvalidBase64 {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("not strict standard base64 (RFC 4648, padded, no whitespace)")
    }
}

impl std::error::Error for InvalidBase64 {}

/// The 6-bit value of a standard-alphabet symbol.
fn sextet(c: u8) -> Option<u8> {
    match c {
        b'A'..=b'Z' => Some(c - b'A'),
        b'a'..=b'z' => Some(c - b'a' + 26),
        b'0'..=b'9' => Some(c - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    }
}

/// Decode `text` as strict standard base64 (module docs).
pub fn decode_strict(text: &str) -> Result<Vec<u8>, InvalidBase64> {
    let b = text.as_bytes();
    if !b.len().is_multiple_of(4) {
        return Err(InvalidBase64);
    }
    let mut out = Vec::with_capacity(b.len() / 4 * 3);
    let (quads, rest) = b.as_chunks::<4>();
    debug_assert!(rest.is_empty(), "the length is a multiple of 4");
    let quanta = quads.len();
    for (q, chunk) in quads.iter().enumerate() {
        let last = q + 1 == quanta;
        let pad = chunk.iter().rev().take_while(|c| **c == b'=').count();
        // Padding only at the very end, at most two characters of it.
        if pad > 2 || (pad > 0 && !last) {
            return Err(InvalidBase64);
        }
        let mut v = [0u8; 4];
        for (i, c) in chunk[..4 - pad].iter().enumerate() {
            v[i] = sextet(*c).ok_or(InvalidBase64)?;
        }
        let n = (u32::from(v[0]) << 18)
            | (u32::from(v[1]) << 12)
            | (u32::from(v[2]) << 6)
            | u32::from(v[3]);
        let bytes = n.to_be_bytes();
        match pad {
            0 => out.extend_from_slice(&bytes[1..4]),
            1 => {
                // Two bytes; the last symbol's low 2 bits must be zero.
                if v[2] & 0b11 != 0 {
                    return Err(InvalidBase64);
                }
                out.extend_from_slice(&bytes[1..3]);
            }
            _ => {
                // One byte; the second symbol's low 4 bits must be zero.
                if v[1] & 0b1111 != 0 {
                    return Err(InvalidBase64);
                }
                out.push(bytes[1]);
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A reference encoder, for round trips only.
    fn encode(data: &[u8]) -> String {
        const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = String::new();
        for chunk in data.chunks(3) {
            let mut buf = [0u8; 3];
            buf[..chunk.len()].copy_from_slice(chunk);
            let n = (u32::from(buf[0]) << 16) | (u32::from(buf[1]) << 8) | u32::from(buf[2]);
            for i in 0..4 {
                if i <= chunk.len() {
                    let idx = ((n >> (18 - 6 * i)) & 63) as usize;
                    out.push(char::from(A[idx]));
                } else {
                    out.push('=');
                }
            }
        }
        out
    }

    #[test]
    fn rfc_4648_test_vectors_decode() {
        for (enc, dec) in [
            ("", ""),
            ("Zg==", "f"),
            ("Zm8=", "fo"),
            ("Zm9v", "foo"),
            ("Zm9vYg==", "foob"),
            ("Zm9vYmE=", "fooba"),
            ("Zm9vYmFy", "foobar"),
        ] {
            assert_eq!(decode_strict(enc).unwrap(), dec.as_bytes(), "{enc}");
        }
        // The whole alphabet, `+` and `/` included.
        assert_eq!(decode_strict("+/+/").unwrap(), vec![0xfb, 0xff, 0xbf]);
    }

    #[test]
    fn every_byte_string_round_trips() {
        let data: Vec<u8> = (0..=255u8).chain((0..=255u8).rev()).collect();
        for len in 0..data.len() {
            let enc = encode(&data[..len]);
            assert_eq!(decode_strict(&enc).unwrap(), &data[..len], "len {len}");
        }
    }

    #[test]
    fn anything_not_strict_is_refused() {
        for bad in [
            "Zg",        // missing padding
            "Zg=",       // short padding
            "Zm9",       // length not a multiple of 4
            "Zg==Zg==",  // padding before the end
            "Z===",      // three padding characters
            "====",      // padding only
            "Zm9v\n",    // newline
            "Zm9v YmFy", // inner space
            " Zm9v",     // leading space
            "Zm9v\r\nYmFy",
            "Zm-v", // URL-safe alphabet
            "Zm_v",
            "Zm9v!A==", // a byte outside the alphabet
            "QR==",     // non-zero trailing bits (one byte)
            "Zm9=",     // non-zero trailing bits (two bytes)
            "Zg=a",     // a symbol after padding
            "Zé==",     // non-ASCII
        ] {
            assert_eq!(decode_strict(bad), Err(InvalidBase64), "{bad:?}");
        }
        assert_eq!(decode_strict("QQ==").unwrap(), b"A");
    }

    #[test]
    fn the_error_carries_no_input() {
        let shown = InvalidBase64.to_string();
        assert!(!shown.contains("hunter2"));
        assert_eq!(format!("{InvalidBase64:?}"), "InvalidBase64");
    }
}
