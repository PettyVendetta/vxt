//! Sealed files: a boot snapshot encrypted under a key bound to this computer and the firmware.
//!
//! Layout: the eight bytes [`MAGIC`], a random 24-byte nonce, then the XChaCha20-Poly1305 ciphertext
//! of the plain file with its 16-byte tag. The magic is the associated data, so it cannot be swapped
//! for another format's header either.

use std::io;

use chacha20poly1305::aead::{Aead, OsRng, Payload};
use chacha20poly1305::{AeadCore, KeyInit, XChaCha20Poly1305, XNonce};

/// File magic of a sealed snapshot. A plain snapshot starts with `VSEMSNAP` instead.
pub(crate) const MAGIC: &[u8; 8] = b"VXTSEAL1";
/// Bytes of nonce after the magic.
const NONCE_LEN: usize = 24;
/// Bytes of the AEAD tag at the end of the ciphertext.
const TAG_LEN: usize = 16;

/// Encrypt `plain` under `key` with a fresh random nonce.
///
/// # Errors
/// Fails only if the cipher rejects the input, which it does not for any realistic size.
pub(crate) fn seal(key: &[u8; 32], plain: &[u8]) -> io::Result<Vec<u8>> {
    let cipher = XChaCha20Poly1305::new(key.into());
    let nonce = XChaCha20Poly1305::generate_nonce(&mut OsRng);
    let body = cipher
        .encrypt(&nonce, Payload { msg: plain, aad: MAGIC })
        .map_err(|_| io::Error::other("sealing failed"))?;
    let mut out = Vec::with_capacity(MAGIC.len() + NONCE_LEN + body.len());
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&nonce);
    out.extend_from_slice(&body);
    Ok(out)
}

/// Decrypt a file written by [`seal`] under `key`.
///
/// # Errors
/// `InvalidData` for a file without the sealed magic, a file too short to hold a nonce and a tag, or
/// a failed tag check (a wrong key, a changed byte, or another computer's file).
pub(crate) fn open(key: &[u8; 32], sealed: &[u8]) -> io::Result<Vec<u8>> {
    let invalid = |why: &str| io::Error::new(io::ErrorKind::InvalidData, why.to_owned());
    if sealed.len() < MAGIC.len() + NONCE_LEN + TAG_LEN || sealed[..MAGIC.len()] != MAGIC[..] {
        return Err(invalid("not a sealed V-Synth snapshot"));
    }
    let (nonce, body) = sealed[MAGIC.len()..].split_at(NONCE_LEN);
    let cipher = XChaCha20Poly1305::new(key.into());
    cipher
        .decrypt(XNonce::from_slice(nonce), Payload { msg: body, aad: MAGIC })
        .map_err(|_| invalid("the sealed snapshot does not open with this computer's key"))
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: [u8; 32] = [7; 32];

    #[test]
    fn round_trip() {
        let plain = b"the snapshot bytes".to_vec();
        let sealed = seal(&KEY, &plain).expect("seal");
        assert_eq!(&sealed[..8], MAGIC);
        assert_eq!(open(&KEY, &sealed).expect("open"), plain);
    }

    #[test]
    fn wrong_key_fails() {
        let sealed = seal(&KEY, b"data").expect("seal");
        let err = open(&[8; 32], &sealed).expect_err("a wrong key must fail");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn flipped_byte_fails() {
        let mut sealed = seal(&KEY, b"data that is long enough to flip").expect("seal");
        let last = sealed.len() - 1;
        sealed[last] ^= 1;
        let err = open(&KEY, &sealed).expect_err("a changed byte must fail");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn plain_snapshot_is_refused() {
        let mut plain = b"VSEMSNAP".to_vec();
        plain.extend_from_slice(&[0; 64]);
        let err = open(&KEY, &plain).expect_err("a plain snapshot must fail");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn short_file_is_refused() {
        let err = open(&KEY, b"VXTSEAL1short").expect_err("a short file must fail");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn two_seals_differ() {
        assert_ne!(seal(&KEY, b"same").expect("seal"), seal(&KEY, b"same").expect("seal"));
    }
}
