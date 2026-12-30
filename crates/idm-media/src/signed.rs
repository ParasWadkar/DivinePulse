//! Knowing a newer yt-dlp from anything else calling itself one.
//!
//! Everything here is pinned, and for yt-dlp a pin goes stale within weeks:
//! sites change, and yesterday's build stops reading them. Waiting for a
//! release of this program to say which build is trusted meant YouTube being
//! broken until there was one.
//!
//! yt-dlp's publisher signs the list of checksums that goes with each
//! release. So what is compiled in is the publisher's key rather than one
//! build's checksum, and a list that key signed is as good as the pin. The
//! list and its signature are kept beside the program and read again each
//! time it is about to run, so nothing on disk is believed for being there:
//! somebody able to change the program could change the list, and could not
//! sign it.
//!
//! Only as much of OpenPGP as that takes: one detached version 4 signature,
//! RSA with SHA-512, over the bytes of the file. Anything else is refused.

use std::path::Path;

/// The publisher's key: `AC0CBBE6848D6A873464AF4E57CF65933B5A7581`, as
/// published in yt-dlp's own repository. The bare RSA key out of it.
const KEY: &[u8] = include_bytes!("../../../sidecars/yt-dlp.key.der");

/// The list, and the signature on it, as they are kept beside the program.
pub const LIST: &str = "yt-dlp.sums";
pub const SIGNATURE: &str = "yt-dlp.sums.sig";

/// When 2026.12.12 was signed. A list from before it is genuine and still
/// refused: an old build with a known hole is signed too.
const OLDEST: u32 = 1_797_120_954;

/// The checksum a signed list gives for `file`, or `None` when the list is
/// not one this trusts.
pub fn checksum(list: &[u8], signature: &[u8], file: &str) -> Option<String> {
    if signed_at(list, signature)? < OLDEST {
        return None;
    }
    std::str::from_utf8(list).ok()?.lines().find_map(|line| {
        let (hash, name) = line.split_once(char::is_whitespace)?;
        let whole = hash.len() == 64 && hash.bytes().all(|byte| byte.is_ascii_hexdigit());
        (whole && name.trim().trim_start_matches('*') == file).then(|| hash.to_ascii_lowercase())
    })
}

/// The same, from the copies kept in `dir`.
pub fn checksum_in(dir: &Path, file: &str) -> Option<String> {
    let list = std::fs::read(dir.join(LIST)).ok()?;
    let signature = std::fs::read(dir.join(SIGNATURE)).ok()?;
    checksum(&list, &signature, file)
}

/// When the list was signed, if the publisher signed it.
fn signed_at(list: &[u8], signature: &[u8]) -> Option<u32> {
    use aws_lc_rs::signature::{RSA_PKCS1_2048_8192_SHA512, UnparsedPublicKey};

    let packet = Packet::read(signature)?;
    // What is signed is the file, then the signature's own first part, then
    // how long that part was.
    let mut message = Vec::with_capacity(list.len() + packet.hashed.len() + 6);
    message.extend_from_slice(list);
    message.extend_from_slice(packet.hashed);
    message.extend_from_slice(&[4, 0xff]);
    message.extend_from_slice(&u32::try_from(packet.hashed.len()).ok()?.to_be_bytes());

    UnparsedPublicKey::new(&RSA_PKCS1_2048_8192_SHA512, KEY)
        .verify(&message, &packet.value)
        .ok()?;
    // Read only now: until then the time is only what the file says.
    packet.created()
}

struct Packet<'a> {
    /// Everything the signature covers of itself.
    hashed: &'a [u8],
    value: Vec<u8>,
}

impl<'a> Packet<'a> {
    fn read(bytes: &'a [u8]) -> Option<Self> {
        // A signature packet, in the old form with a two-byte length, which
        // is what GnuPG writes.
        let [0x89, high, low, rest @ ..] = bytes else { return None };
        let body = rest.get(..usize::from(u16::from_be_bytes([*high, *low])))?;
        // Version 4, over a file as it is, RSA, SHA-512.
        let [4, 0x00, 1, 10, a, b, ..] = body else { return None };
        let end = 6 + usize::from(u16::from_be_bytes([*a, *b]));
        let hashed = body.get(..end)?;
        let after = body.get(end..)?;
        let unhashed = 2 + usize::from(u16::from_be_bytes([*after.first()?, *after.get(1)?]));
        // Past two bytes of the digest, given so that a wrong key is noticed
        // sooner, to the number itself.
        let number = after.get(unhashed + 2..)?;
        let bits = usize::from(u16::from_be_bytes([*number.first()?, *number.get(1)?]));
        let digits = number.get(2..2 + bits.div_ceil(8))?;
        // Leading zeroes are left out of it, and wanted back.
        let mut value = vec![0; 512usize.checked_sub(digits.len())?];
        value.extend_from_slice(digits);
        Some(Self { hashed, value })
    }

    fn created(&self) -> Option<u32> {
        let mut rest = self.hashed.get(6..)?;
        while let [length, tail @ ..] = rest {
            // One-byte lengths only. The time is always among the short ones.
            let length = usize::from(*length);
            if length == 0 || length >= 192 {
                return None;
            }
            let part = tail.get(..length)?;
            if let [2, a, b, c, d] = part {
                return Some(u32::from_be_bytes([*a, *b, *c, *d]));
            }
            rest = tail.get(length..)?;
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIST_2026_12_12: &[u8] = include_bytes!("../tests/signed/SHA2-256SUMS");
    const SIGNATURE_2026_12_12: &[u8] = include_bytes!("../tests/signed/SHA2-256SUMS.sig");

    #[test]
    fn the_publishers_list_is_believed_and_agrees_with_the_pin() {
        let hash = checksum(LIST_2026_12_12, SIGNATURE_2026_12_12, "yt-dlp.exe").unwrap();
        assert_eq!(hash, "4ecf269cf8d492df9a1e5c8b52658a2b531bb18cb7739045229707fa3d8c76b6");
        assert_eq!(signed_at(LIST_2026_12_12, SIGNATURE_2026_12_12), Some(OLDEST));
        assert_eq!(checksum(LIST_2026_12_12, SIGNATURE_2026_12_12, "yt-dlp.exe.exe"), None);
    }

    #[test]
    fn a_list_with_one_letter_changed_is_not() {
        let mut list = LIST_2026_12_12.to_vec();
        let at = list.windows(10).position(|part| part == b"yt-dlp.exe").unwrap() - 10;
        list[at] = if list[at] == b'0' { b'1' } else { b'0' };
        assert_eq!(checksum(&list, SIGNATURE_2026_12_12, "yt-dlp.exe"), None);
    }

    #[test]
    fn a_damaged_signature_is_refused_wherever_the_damage_is() {
        for at in 0..SIGNATURE_2026_12_12.len() {
            let mut signature = SIGNATURE_2026_12_12.to_vec();
            signature[at] ^= 0x01;
            // The few bytes nothing depends on are a note to the reader:
            // whose key it was, and the start of the digest.
            let believed = checksum(LIST_2026_12_12, &signature, "yt-dlp.exe");
            assert!(
                believed.is_none() || (40..54).contains(&at),
                "a change at byte {at} went unnoticed"
            );
            let _ = checksum(LIST_2026_12_12, &SIGNATURE_2026_12_12[..at], "yt-dlp.exe");
        }
    }
}
