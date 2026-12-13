//! Boot snapshot cache: the file name is the package's SHA-256 and the snapshot format version.

use std::fs::{self, File};
use std::fmt::Write as _;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use machine::Machine;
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
use crate::machine_id::{KeyPurpose, cache_key};
use crate::sealed;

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

/// The key of this build's JIT code file for a package hash, bound to this computer and the firmware
/// (see [`CodeKey::bound_to`]). `None` when the computer has no machine ID or the code generator cannot
/// be set up.
#[must_use]
pub fn code_cache_key(block_timing: bool, hash: &str) -> Option<CodeKey> {
    let key = sh4_jit::code_cache::code_key(block_timing).ok()?;
    let machine = crate::machine_id::machine_binding()?;
    Some(key.bound_to(&[hash.as_bytes(), &machine]))
}

/// The part of a JIT code file name between the hash and the version, by V-Card mode.
fn card_tag(card: CardMode) -> &'static str {
    match card {
        CardMode::VSynth => "",
        CardMode::Vc1 => "-vc1",
        CardMode::Vc2 => "-vc2",
    }
}

/// The part of a JIT code file name that comes before its key, shared by all keys of one hash and card.
fn code_cache_stem(hash: &str, card: CardMode) -> String {
    format!("{hash}{}-v{}-jit-c{CODE_FORMAT}", card_tag(card), machine::SNAPSHOT_VERSION)
}

/// Whether `name` is a code file of `hash` and `card`, of any snapshot version, code format and key:
/// `<hash><card>-v<digits>-jit-c<digits>-<16 hex>.code`. The card must match exactly, so `abc` does not
/// match `abc-vc1` and `abcd` does not match `abc`.
fn is_code_file(name: &str, hash: &str, card: CardMode) -> bool {
    let Some(rest) = name.strip_prefix(hash).and_then(|rest| rest.strip_prefix(card_tag(card))) else {
        return false;
    };
    let Some(rest) = rest.strip_prefix("-v").and_then(skip_digits) else { return false };
    let Some(rest) = rest.strip_prefix("-jit-c").and_then(skip_digits) else { return false };
    let Some(key) = rest.strip_prefix('-').and_then(|rest| rest.strip_suffix(".code")) else { return false };
    key.len() == 16 && key.bytes().all(|b| b.is_ascii_hexdigit())
}

/// `s` without its leading decimal digits, when there is at least one.
fn skip_digits(s: &str) -> Option<&str> {
    let n = s.bytes().take_while(u8::is_ascii_digit).count();
    (n > 0).then(|| &s[n..])
}

/// The `.code` file name that a file name belongs to: the name itself, or the name without its `.new`,
/// `.new.tmp` or `.lock` suffix (the compaction leftovers and the lock of a code file).
fn code_file_of(name: &str) -> Option<&str> {
    let base = [".new.tmp", ".new", ".lock"].iter().find_map(|suffix| name.strip_suffix(suffix)).unwrap_or(name);
    Path::new(base).extension().is_some_and(|ext| ext.eq_ignore_ascii_case("code")).then_some(base)
}

/// Delete the JIT code files of `hash` and `card` other than `keep`, of any snapshot version and code
/// format, with their `.new` and `.new.tmp` copies. A `.lock` goes only with its `.code`, once that is
/// removed. `keep` and its own siblings stay. Files of other hashes and cards, and the snapshot, are
/// left alone. Errors are ignored.
pub fn remove_stale_code_caches(cache_dir: &Path, hash: &str, card: CardMode, keep: &Path) {
    let keep_name = keep.file_name().and_then(|name| name.to_str());
    let Ok(entries) = fs::read_dir(cache_dir) else { return };
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else { continue };
        let Some(code) = code_file_of(name) else { continue };
        if !is_code_file(code, hash, card) || Some(code) == keep_name {
            continue;
        }
        if code == name {
            if fs::remove_file(&path).is_ok() {
                let mut lock = path.clone().into_os_string();
                lock.push(".lock");
                let _ = fs::remove_file(PathBuf::from(lock));
            }
        } else if Path::new(name).extension().is_none_or(|ext| !ext.eq_ignore_ascii_case("lock")) {
            let _ = fs::remove_file(&path);
        }
    }
}

/// The key that seals the boot snapshot of a package hash, see [`save_snapshot`].
fn snapshot_key(hash: &str) -> io::Result<[u8; 32]> {
    cache_key(KeyPurpose::Snapshot, hash).ok_or_else(|| io::Error::other("no cache key on this computer"))
}

/// Write `m` to `path` as a boot snapshot sealed under this computer's and the firmware's key (see
/// [`snapshot_key`]). The file is the plain snapshot bytes of [`Machine::snapshot_bytes`], encrypted.
///
/// # Errors
/// Fails without a cache key on this computer, if the state cannot be encoded, or if the file cannot
/// be written.
pub fn save_snapshot(m: &Machine, path: &Path, hash: &str) -> io::Result<()> {
    let key = snapshot_key(hash)?;
    let sealed = sealed::seal(&key, &m.snapshot_bytes()?)?;
    fs::write(path, sealed)
}

/// Load the boot snapshot that [`save_snapshot`] wrote to `path` for `hash`.
///
/// # Errors
/// Fails if the file cannot be read or does not open with this computer's and the firmware's key
/// (`InvalidData`, also for a plain snapshot of an older build), or if the state it holds is not
/// loadable.
pub fn load_snapshot(path: &Path, hash: &str) -> io::Result<Machine> {
    let plain = open_snapshot(path, hash)?;
    machine::snapshot::load_from(plain.as_slice())
}

/// The plain snapshot payload (the decompressed state, as `machine::delta` reads it) of the boot
/// snapshot at `path` for `hash`. Errors as [`load_snapshot`].
///
/// # Errors
/// As [`load_snapshot`], and `InvalidData` for a payload that is not of the current snapshot version.
pub fn snapshot_payload(path: &Path, hash: &str) -> io::Result<Vec<u8>> {
    let plain = open_snapshot(path, hash)?;
    machine::delta::snapshot_payload_from(plain.as_slice())
}

/// The plain snapshot file bytes of a sealed snapshot at `path`.
fn open_snapshot(path: &Path, hash: &str) -> io::Result<Vec<u8>> {
    let key = snapshot_key(hash)?;
    sealed::open(&key, &fs::read(path)?)
}

/// Whether `name` is a boot snapshot of `hash` and `card`, of any snapshot version, and optionally
/// a `.tmp` leftover: `<hash><card>-v<digits>.snap[.tmp]`. The card must match exactly, as for code
/// files.
fn is_snapshot_file(name: &str, hash: &str, card: CardMode) -> bool {
    let Some(rest) = name.strip_prefix(hash).and_then(|rest| rest.strip_prefix(card_tag(card))) else {
        return false;
    };
    let Some(rest) = rest.strip_prefix("-v").and_then(skip_digits) else { return false };
    matches!(rest, ".snap" | ".snap.tmp")
}

/// Delete the boot snapshots of `hash` and `card` other than `keep`: older snapshot versions and the
/// `.snap.tmp` leftovers of interrupted writes. Other hashes and cards, and the code files, are left
/// alone. Errors are ignored.
pub fn remove_stale_snapshots(cache_dir: &Path, hash: &str, card: CardMode, keep: &Path) {
    let keep_name = keep.file_name().and_then(|name| name.to_str());
    let Ok(entries) = fs::read_dir(cache_dir) else { return };
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else { continue };
        if is_snapshot_file(name, hash, card) && Some(name) != keep_name {
            let _ = fs::remove_file(&path);
        }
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

    /// `path` with `suffix` added to its name.
    fn suffixed(path: &Path, suffix: &str) -> PathBuf {
        let mut name = path.as_os_str().to_owned();
        name.push(suffix);
        PathBuf::from(name)
    }

    #[test]
    fn stale_code_files_are_removed() {
        let dir = temp_dir("stale");
        let keep = code_cache_path(&dir, "abc", CardMode::VSynth, CodeKey(2));
        let older = code_cache_path(&dir, "abc", CardMode::VSynth, CodeKey(1));
        let other_card = code_cache_path(&dir, "abc", CardMode::Vc1, CodeKey(1));
        let other_hash = code_cache_path(&dir, "abd", CardMode::VSynth, CodeKey(1));
        let snapshot = snapshot_path_for(&dir, "abc", CardMode::VSynth);
        // Files of an older snapshot version, an older code format, and of a hash that is a prefix of "abc".
        let older_snapshot =
            dir.join(format!("abc-v{}-jit-c{CODE_FORMAT}-0000000000000003.code", SNAPSHOT_VERSION - 1));
        let older_format = dir.join(format!("abc-v{SNAPSHOT_VERSION}-jit-c0-0000000000000004.code"));
        let longer_hash = dir.join(format!("abcd-v{SNAPSHOT_VERSION}-jit-c{CODE_FORMAT}-0000000000000001.code"));
        let other_card_name = dir.join(format!("abc-vc2-v{SNAPSHOT_VERSION}-jit-c{CODE_FORMAT}-0000000000000001.code"));
        // Names that are not code files of this key format.
        let short_key = dir.join(format!("abc-v{SNAPSHOT_VERSION}-jit-c{CODE_FORMAT}-000000000000001.code"));
        let no_format = dir.join(format!("abc-v{SNAPSHOT_VERSION}-jit-c-0000000000000001.code"));
        // Compaction leftovers of the kept key stay; those of older keys go.
        let keep_new = suffixed(&keep, ".new");
        let older_new = suffixed(&older, ".new");
        let older_tmp = suffixed(&older, ".new.tmp");
        let older_snapshot_new = suffixed(&older_snapshot, ".new");
        let older_format_tmp = suffixed(&older_format, ".new.tmp");
        let files = [
            &keep,
            &older,
            &other_card,
            &other_hash,
            &snapshot,
            &older_snapshot,
            &older_format,
            &longer_hash,
            &other_card_name,
            &short_key,
            &no_format,
            &keep_new,
            &older_new,
            &older_tmp,
            &older_snapshot_new,
            &older_format_tmp,
        ];
        for file in files {
            fs::write(file, b"fake").expect("write fake file");
        }
        let older_lock = suffixed(&older, ".lock");
        let other_card_lock = suffixed(&other_card, ".lock");
        let keep_lock = suffixed(&keep, ".lock");
        fs::write(&older_lock, b"").expect("write fake lock");
        fs::write(&other_card_lock, b"").expect("write fake lock");
        fs::write(&keep_lock, b"").expect("write fake lock");

        remove_stale_code_caches(&dir, "abc", CardMode::VSynth, &keep);

        assert!(keep.is_file(), "the kept file stays");
        assert!(keep_new.is_file(), "its own .new stays");
        assert!(keep_lock.is_file(), "and its lock");
        assert!(!older.exists(), "an older key of the same hash and card goes");
        assert!(!older_lock.exists(), "and its lock goes with it");
        assert!(!older_new.exists(), "an orphaned .new goes");
        assert!(!older_tmp.exists(), "an orphaned .new.tmp goes");
        assert!(!older_snapshot.exists(), "a file of an older snapshot version goes");
        assert!(!older_snapshot_new.exists(), "and its .new");
        assert!(!older_format.exists(), "a file of an older code format goes");
        assert!(!older_format_tmp.exists(), "and its .new.tmp");
        assert!(other_card.is_file(), "another card's file stays");
        assert!(other_card_lock.is_file(), "and its lock");
        assert!(other_card_name.is_file(), "another card's file in another name form stays");
        assert!(longer_hash.is_file(), "a hash that starts with this hash stays");
        assert!(other_hash.is_file(), "another hash's file stays");
        assert!(snapshot.is_file(), "the snapshot stays");
        assert!(short_key.is_file(), "a malformed name stays");
        assert!(no_format.is_file(), "and so does a name with no code format");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn stale_snapshots_are_removed() {
        let dir = temp_dir("stale-snapshots");
        let keep = snapshot_path_for(&dir, "abc", CardMode::VSynth);
        let older = dir.join(format!("abc-v{}.snap", SNAPSHOT_VERSION - 1));
        let leftover = dir.join(format!("abc-v{SNAPSHOT_VERSION}.snap.tmp"));
        let other_card = snapshot_path_for(&dir, "abc", CardMode::Vc1);
        let other_hash = snapshot_path_for(&dir, "abd", CardMode::VSynth);
        let longer_hash = dir.join(format!("abcd-v{SNAPSHOT_VERSION}.snap"));
        let code = code_cache_path(&dir, "abc", CardMode::VSynth, CodeKey(1));
        let malformed = dir.join(format!("abc-v{SNAPSHOT_VERSION}.snap.new"));
        let files = [&keep, &older, &leftover, &other_card, &other_hash, &longer_hash, &code, &malformed];
        for file in files {
            fs::write(file, b"fake").expect("write fake file");
        }

        remove_stale_snapshots(&dir, "abc", CardMode::VSynth, &keep);

        assert!(keep.is_file(), "the kept snapshot stays");
        assert!(!older.exists(), "an older snapshot version goes");
        assert!(!leftover.exists(), "a .snap.tmp leftover goes");
        assert!(other_card.is_file(), "another card's snapshot stays");
        assert!(other_hash.is_file(), "another hash's snapshot stays");
        assert!(longer_hash.is_file(), "a hash that starts with this hash stays");
        assert!(code.is_file(), "a code file stays");
        assert!(malformed.is_file(), "a name that is not a snapshot stays");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn snapshot_card_matching_is_exact() {
        assert!(is_snapshot_file(&format!("abc-v{SNAPSHOT_VERSION}.snap"), "abc", CardMode::VSynth));
        assert!(!is_snapshot_file(&format!("abc-vc1-v{SNAPSHOT_VERSION}.snap"), "abc", CardMode::VSynth));
        assert!(is_snapshot_file(&format!("abc-vc1-v{SNAPSHOT_VERSION}.snap"), "abc", CardMode::Vc1));
        assert!(!is_snapshot_file(&format!("abc-v{SNAPSHOT_VERSION}.snap"), "abc", CardMode::Vc1));
        assert!(!is_snapshot_file(&format!("abc-v{SNAPSHOT_VERSION}.code"), "abc", CardMode::VSynth));
    }
}
