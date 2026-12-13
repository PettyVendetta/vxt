//! This computer's ID, hashed, and the cache keys derived from it, which bind the JIT code cache and
//! the boot snapshots to this computer and the firmware. The raw ID is never stored, logged or returned.

use std::sync::OnceLock;

use sha2::{Digest, Sha256};

static BINDING: OnceLock<Option<[u8; 32]>> = OnceLock::new();

/// SHA-256 of this computer's ID, read once. Without a readable ID (a Linux system with no machine-id
/// file, say) it is the hash of the user's home folder path instead, which still differs between
/// computers and users: saved projects need the boot snapshot, so a computer without an ID must still
/// keep one. `None` only when neither can be read.
pub(crate) fn machine_binding() -> Option<[u8; 32]> {
    *BINDING.get_or_init(|| {
        let hash = |label: &[u8], id: &str| -> [u8; 32] {
            let mut hasher = Sha256::new();
            hasher.update(label);
            hasher.update(id.as_bytes());
            hasher.finalize().into()
        };
        if let Ok(raw) = machine_uid::get()
            && !raw.trim().is_empty()
        {
            return Some(hash(b"vxt-code-cache-machine-v1:", raw.trim()));
        }
        let home = std::env::var("HOME").or_else(|_| std::env::var("USERPROFILE")).ok()?;
        (!home.trim().is_empty()).then(|| hash(b"vxt-cache-home-v1:", home.trim()))
    })
}

/// What a key derived by [`cache_key`] protects. Each purpose gets its own key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum KeyPurpose {
    /// The HMAC key that signs each entry of a JIT code cache file.
    CodeCache,
    /// The encryption key of a boot snapshot file.
    Snapshot,
}

impl KeyPurpose {
    fn label(self) -> &'static [u8] {
        match self {
            Self::CodeCache => b"vxt-code-cache-mac-v1",
            Self::Snapshot => b"vxt-snapshot-seal-v1",
        }
    }
}

/// A 32-byte key for `purpose`, bound to this computer and to the firmware whose package hash is
/// `firmware_hash`: HMAC-SHA256 keyed with [`machine_binding`] over the purpose's label, a zero byte
/// and the hash. `None` without a machine ID, so the caller keeps no cache file.
pub(crate) fn cache_key(purpose: KeyPurpose, firmware_hash: &str) -> Option<[u8; 32]> {
    use hmac::{Hmac, Mac};
    let machine = machine_binding()?;
    let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(&machine).ok()?;
    mac.update(purpose.label());
    mac.update(&[0]);
    mac.update(firmware_hash.as_bytes());
    Some(mac.finalize().into_bytes().into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_differ_by_purpose_and_firmware() {
        let Some(code) = cache_key(KeyPurpose::CodeCache, "abc") else { return };
        assert_eq!(Some(code), cache_key(KeyPurpose::CodeCache, "abc"));
        assert_ne!(Some(code), cache_key(KeyPurpose::Snapshot, "abc"));
        assert_ne!(Some(code), cache_key(KeyPurpose::CodeCache, "abd"));
        assert_ne!(Some(code), machine_binding());
    }
}
