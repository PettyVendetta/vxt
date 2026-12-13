//! This computer's ID, hashed, to bind the JIT code cache to it. The raw ID is never stored, logged or
//! returned from this module.

use std::sync::OnceLock;

use sha2::{Digest, Sha256};

static BINDING: OnceLock<Option<[u8; 32]>> = OnceLock::new();

/// SHA-256 of this computer's ID, read once. `None` when the ID cannot be read or is empty.
pub(crate) fn machine_binding() -> Option<[u8; 32]> {
    *BINDING.get_or_init(|| {
        let raw = machine_uid::get().ok()?;
        let id = raw.trim();
        if id.is_empty() {
            return None;
        }
        let mut hasher = Sha256::new();
        hasher.update(b"vxt-code-cache-machine-v1:");
        hasher.update(id.as_bytes());
        Some(hasher.finalize().into())
    })
}
