//! Boot snapshot cache: the file name is the package's SHA-256 and the snapshot format version.

use std::fs::{self, File};
use std::fmt::Write as _;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use sh4_jit::code_cache::{CODE_FORMAT, CodeKey};
use sha2::{Digest, Sha256};

/// SHA-256 of a file as lowercase hex, read in streaming fashion.
///
/// # Errors
/// Fails if the file cannot be read (a directory package is not supported: hash its ZIP instead).
pub fn hash_file(path: &Path) -> io::Result<String> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let mut hex = String::with_capacity(64);
    for b in hasher.finalize() {
        let _ = write!(hex, "{b:02x}");
    }
    Ok(hex)
}

use crate::CardMode;

/// The snapshot file for a package hash (default V-Synth 2.0): `<cache>/<hash>-v<snapshot version>.snap`.
#[must_use]
pub fn snapshot_path(cache_dir: &Path, hash: &str) -> PathBuf {
    snapshot_path_for(cache_dir, hash, CardMode::VSynth)
}

/// The snapshot file for a package hash and V-Card mode:
/// - `VSynth` -> `<cache>/<hash>-v<version>.snap`
/// - `Vc1`    -> `<cache>/<hash>-vc1-v<version>.snap`
/// - `Vc2`    -> `<cache>/<hash>-vc2-v<version>.snap`
#[must_use]
pub fn snapshot_path_for(cache_dir: &Path, hash: &str, card: CardMode) -> PathBuf {
    match card {
        CardMode::VSynth => cache_dir.join(format!("{hash}-v{}.snap", machine::SNAPSHOT_VERSION)),
        CardMode::Vc1 => cache_dir.join(format!("{hash}-vc1-v{}.snap", machine::SNAPSHOT_VERSION)),
        CardMode::Vc2 => cache_dir.join(format!("{hash}-vc2-v{}.snap", machine::SNAPSHOT_VERSION)),
    }
}

/// The JIT code file for a package hash, V-Card mode and code key:
/// `<cache>/<hash>[-vc1|-vc2]-v<snapshot version>-jit-c<code format>-<key:016x>.code`.
#[must_use]
pub fn code_cache_path(cache_dir: &Path, hash: &str, card: CardMode, key: CodeKey) -> PathBuf {
    cache_dir.join(format!("{}-{:016x}.code", code_cache_stem(hash, card), key.0))
}

/// The part of a JIT code file name that comes before its key, shared by all keys of one hash and card.
fn code_cache_stem(hash: &str, card: CardMode) -> String {
    let tag = match card {
        CardMode::VSynth => "",
        CardMode::Vc1 => "-vc1",
        CardMode::Vc2 => "-vc2",
    };
    format!("{hash}{tag}-v{}-jit-c{CODE_FORMAT}", machine::SNAPSHOT_VERSION)
}

/// Delete the JIT code files of `hash` and `card` other than `keep`, with their `.lock` files. Files
/// of other hashes and cards, and the snapshot, are left alone. Errors are ignored.
pub fn remove_stale_code_caches(cache_dir: &Path, hash: &str, card: CardMode, keep: &Path) {
    let prefix = format!("{}-", code_cache_stem(hash, card));
    let keep_name = keep.file_name();
    let Ok(entries) = fs::read_dir(cache_dir) else { return };
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else { continue };
        let Some(key) = name.strip_prefix(&prefix).and_then(|rest| rest.strip_suffix(".code")) else { continue };
        if key.len() != 16 || !key.bytes().all(|b| b.is_ascii_hexdigit()) || path.file_name() == keep_name {
            continue;
        }
        let _ = fs::remove_file(&path);
        let mut lock = path.clone().into_os_string();
        lock.push(".lock");
        let _ = fs::remove_file(PathBuf::from(lock));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use machine::SNAPSHOT_VERSION;

    /// A fresh directory under the system temp dir, unique to this test run.
    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("vxt-code-cache-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create test dir");
        dir
    }

    #[test]
    fn code_cache_path_names_card_and_key() {
        let dir = Path::new("/cache");
        assert_eq!(
            code_cache_path(dir, "abc", CardMode::VSynth, CodeKey(0xff)),
            dir.join(format!("abc-v{SNAPSHOT_VERSION}-jit-c{CODE_FORMAT}-00000000000000ff.code"))
        );
        assert_eq!(
            code_cache_path(dir, "abc", CardMode::Vc1, CodeKey(0xff)),
            dir.join(format!("abc-vc1-v{SNAPSHOT_VERSION}-jit-c{CODE_FORMAT}-00000000000000ff.code"))
        );
        assert_eq!(
            code_cache_path(dir, "abc", CardMode::Vc2, CodeKey(0xff)),
            dir.join(format!("abc-vc2-v{SNAPSHOT_VERSION}-jit-c{CODE_FORMAT}-00000000000000ff.code"))
        );
    }

    #[test]
    fn stale_code_files_are_removed() {
        let dir = temp_dir("stale");
        let keep = code_cache_path(&dir, "abc", CardMode::VSynth, CodeKey(2));
        let older = code_cache_path(&dir, "abc", CardMode::VSynth, CodeKey(1));
        let other_card = code_cache_path(&dir, "abc", CardMode::Vc1, CodeKey(1));
        let other_hash = code_cache_path(&dir, "abd", CardMode::VSynth, CodeKey(1));
        let snapshot = snapshot_path_for(&dir, "abc", CardMode::VSynth);
        let mut older_lock = older.clone().into_os_string();
        older_lock.push(".lock");
        let mut other_card_lock = other_card.clone().into_os_string();
        other_card_lock.push(".lock");
        let files = [&keep, &older, &other_card, &other_hash, &snapshot];
        for file in files {
            fs::write(file, b"fake").expect("write fake file");
        }
        fs::write(&older_lock, b"").expect("write fake lock");
        fs::write(&other_card_lock, b"").expect("write fake lock");

        remove_stale_code_caches(&dir, "abc", CardMode::VSynth, &keep);

        assert!(keep.is_file(), "the kept file stays");
        assert!(!older.exists(), "an older key of the same hash and card goes");
        assert!(!PathBuf::from(&older_lock).exists(), "and its lock goes with it");
        assert!(other_card.is_file(), "another card's file stays");
        assert!(PathBuf::from(&other_card_lock).is_file(), "and its lock");
        assert!(other_hash.is_file(), "another hash's file stays");
        assert!(snapshot.is_file(), "the snapshot stays");
        let _ = fs::remove_dir_all(&dir);
    }
}
