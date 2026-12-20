//! Root-owned trust store consulted by the PAM module.
//!
//! The bond store under `/var/lib/syauth` belongs to the desktop user, so a
//! process running as that user could replace the phone public key it
//! holds. PAM therefore verifies phone signatures only against keys listed
//! in `/etc/syauth/trusted/<user>`, which only root may write. `syauth pair`
//! adds a key with `sudo syauth trust`.
//!
//! File format: one `<pubkey-hex> <name>` entry per line; blank lines and
//! lines starting with `#` are ignored.

use std::{
    fs,
    io::{Read as _, Write as _},
    os::unix::fs::{DirBuilderExt as _, MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _},
    path::{Path, PathBuf},
};

use thiserror::Error;

use crate::bond::{PUBKEY_LEN, peer_id_from_pubkey};

/// Directory holding one trust file per user.
pub const DEFAULT_TRUST_DIR: &str = "/etc/syauth/trusted";

/// Mode of a trust file: readable by everyone, writable by its owner.
pub const TRUST_FILE_MODE: u32 = 0o644;

/// Mode of the trust directory and its parent.
pub const TRUST_DIR_MODE: u32 = 0o755;

/// Upper bound for a trust file; real files hold a few lines.
const MAX_TRUST_FILE_LEN: u64 = 64 * 1024;

/// Group and other write bits.
const GROUP_OTHER_WRITE: u32 = 0o022;

/// One phone key trusted for a user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrustedKey {
    /// Phone Ed25519 public key.
    pub pubkey: [u8; PUBKEY_LEN],
    /// Display name recorded at enrollment.
    pub name: String,
}

impl TrustedKey {
    /// Peer id derived from the public key.
    #[must_use]
    pub fn peer_id(&self) -> String {
        peer_id_from_pubkey(&self.pubkey)
    }
}

/// Errors from reading or writing a trust file.
#[derive(Debug, Error)]
pub enum TrustError {
    /// The user name cannot name a file inside the trust directory.
    #[error("invalid user name {0:?}")]
    InvalidUser(String),
    /// A path in the trust chain is writable by someone other than its
    /// required owner, or is not owned by it.
    #[error("{path} must be owned by uid {owner} and not writable by group or others")]
    Insecure {
        /// The offending path.
        path: PathBuf,
        /// The required owner.
        owner: u32,
    },
    /// The file is not a regular file or is unreasonably large.
    #[error("{0} is not a regular trust file")]
    NotRegular(PathBuf),
    /// Saving would produce a file larger than readers accept.
    #[error("{0} would exceed {MAX_TRUST_FILE_LEN} bytes; remove unused phones first")]
    TooLarge(PathBuf),
    /// A line could not be parsed.
    #[error("{path}:{line}: expected `<64 hex digit public key> <name>`")]
    Parse {
        /// The trust file.
        path: PathBuf,
        /// One-based line number.
        line: usize,
    },
    /// Underlying I/O failure.
    #[error("{path}: {source}")]
    Io {
        /// The path being accessed.
        path: PathBuf,
        /// The I/O error.
        #[source]
        source: std::io::Error,
    },
}

fn io_err(path: &Path) -> impl FnOnce(std::io::Error) -> TrustError + '_ {
    move |source| TrustError::Io {
        path: path.to_path_buf(),
        source,
    }
}

/// Path of `user`'s trust file inside `dir`.
///
/// # Errors
/// [`TrustError::InvalidUser`] if `user` is empty, `.`/`..`, or contains a
/// path separator or NUL.
pub fn trust_file_path(dir: &Path, user: &str) -> Result<PathBuf, TrustError> {
    if user.is_empty() || user == "." || user == ".." || user.contains(['/', '\0']) {
        return Err(TrustError::InvalidUser(user.to_owned()));
    }
    Ok(dir.join(user))
}

fn check_owner(path: &Path, meta: &fs::Metadata, owner: u32) -> Result<(), TrustError> {
    if meta.uid() != owner || meta.mode() & GROUP_OTHER_WRITE != 0 {
        return Err(TrustError::Insecure {
            path: path.to_path_buf(),
            owner,
        });
    }
    Ok(())
}

/// Load the keys trusted for `user`. A missing file or trust directory
/// yields an empty list.
///
/// The file, `dir`, and the parent of `dir` must be owned by `owner` (root
/// in production) and must not be writable by group or others. The file is
/// opened without following symbolic links.
///
/// # Errors
/// Any [`TrustError`]; callers must treat an error as "no trusted key".
pub fn load_trusted(dir: &Path, user: &str, owner: u32) -> Result<Vec<TrustedKey>, TrustError> {
    let path = trust_file_path(dir, user)?;
    // `exists()` would also report false for a directory we may not search.
    if !dir.try_exists().map_err(io_err(dir))? {
        return Ok(Vec::new());
    }
    for ancestor in [dir.parent(), Some(dir)].into_iter().flatten() {
        let meta = fs::metadata(ancestor).map_err(io_err(ancestor))?;
        check_owner(ancestor, &meta, owner)?;
    }
    let mut file = match fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW).open(&path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(TrustError::Io { path, source: e }),
    };
    let meta = file.metadata().map_err(io_err(&path))?;
    if !meta.is_file() || meta.len() > MAX_TRUST_FILE_LEN {
        return Err(TrustError::NotRegular(path));
    }
    check_owner(&path, &meta, owner)?;
    let mut text = String::new();
    file.read_to_string(&mut text).map_err(io_err(&path))?;
    parse(&path, &text)
}

fn parse(path: &Path, text: &str) -> Result<Vec<TrustedKey>, TrustError> {
    let mut keys = Vec::new();
    for (index, raw) in text.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (hex, name) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
        let pubkey = decode_pubkey(hex).ok_or_else(|| TrustError::Parse {
            path: path.to_path_buf(),
            line: index + 1,
        })?;
        keys.push(TrustedKey {
            pubkey,
            name: name.trim().to_owned(),
        });
    }
    Ok(keys)
}

fn decode_pubkey(hex: &str) -> Option<[u8; PUBKEY_LEN]> {
    if hex.len() != PUBKEY_LEN * 2 {
        return None;
    }
    let mut out = [0u8; PUBKEY_LEN];
    for (byte, pair) in out.iter_mut().zip(hex.as_bytes().chunks_exact(2)) {
        let pair = std::str::from_utf8(pair).ok()?;
        *byte = u8::from_str_radix(pair, 16).ok()?;
    }
    Some(out)
}

/// Atomically replace `user`'s trust file with `keys`, creating `dir` with
/// [`TRUST_DIR_MODE`] when missing. The caller must run as the owner the
/// PAM module expects (root). Before replacing the file, this checks that
/// `dir` and its parent pass the same ownership checks as [`load_trusted`],
/// so a save never reports success for a store PAM would reject.
///
/// # Errors
/// [`TrustError::InvalidUser`], [`TrustError::TooLarge`],
/// [`TrustError::Insecure`], or [`TrustError::Io`]. The previous file stays
/// unchanged on error.
pub fn save_trusted(dir: &Path, user: &str, keys: &[TrustedKey]) -> Result<(), TrustError> {
    let path = trust_file_path(dir, user)?;
    let mut text = String::from("# Phones whose signatures PAM accepts for this user. Managed by `syauth trust`.\n");
    for key in keys {
        let name: String = key.name.chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
        text.push_str(&format!("{} {}\n", hex_encode(&key.pubkey), name.trim()));
    }
    if text.len() as u64 > MAX_TRUST_FILE_LEN {
        return Err(TrustError::TooLarge(path));
    }
    fs::DirBuilder::new()
        .recursive(true)
        .mode(TRUST_DIR_MODE)
        .create(dir)
        .map_err(io_err(dir))?;
    let mut tmp = tempfile::NamedTempFile::new_in(dir).map_err(io_err(dir))?;
    // The new file's owner is this process's effective user, which is the
    // owner readers will require.
    let owner = tmp.as_file().metadata().map_err(io_err(tmp.path()))?.uid();
    for ancestor in [dir.parent(), Some(dir)].into_iter().flatten() {
        let meta = fs::metadata(ancestor).map_err(io_err(ancestor))?;
        check_owner(ancestor, &meta, owner)?;
    }
    fs::set_permissions(tmp.path(), fs::Permissions::from_mode(TRUST_FILE_MODE)).map_err(io_err(tmp.path()))?;
    tmp.write_all(text.as_bytes()).map_err(io_err(&path))?;
    tmp.as_file().sync_all().map_err(io_err(&path))?;
    tmp.persist(&path).map_err(|e| TrustError::Io { path, source: e.error })?;
    Ok(())
}

fn hex_encode(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn uid() -> u32 {
        let probe = tempfile::tempdir().expect("tempdir");
        fs::metadata(probe.path()).expect("stat").uid()
    }

    fn secure_tree() -> (tempfile::TempDir, PathBuf) {
        let root = tempfile::tempdir().expect("tempdir");
        fs::set_permissions(root.path(), fs::Permissions::from_mode(TRUST_DIR_MODE)).expect("chmod");
        let dir = root.path().join("trusted");
        (root, dir)
    }

    fn key(byte: u8, name: &str) -> TrustedKey {
        TrustedKey {
            pubkey: [byte; PUBKEY_LEN],
            name: name.to_owned(),
        }
    }

    #[test]
    fn round_trips_keys() {
        let (_root, dir) = secure_tree();
        let keys = vec![key(1, "Pixel 8"), key(2, "Spare\nphone")];
        save_trusted(&dir, "alice", &keys).expect("save");
        let loaded = load_trusted(&dir, "alice", uid()).expect("load");
        assert_eq!(loaded[0], keys[0]);
        assert_eq!(loaded[1].name, "Spare phone");
        let mode = fs::metadata(dir.join("alice")).expect("stat").mode() & 0o777;
        assert_eq!(mode, TRUST_FILE_MODE);
    }

    #[test]
    fn missing_file_is_empty() {
        let (_root, dir) = secure_tree();
        fs::DirBuilder::new().mode(TRUST_DIR_MODE).create(&dir).expect("mkdir");
        assert!(load_trusted(&dir, "bob", uid()).expect("load").is_empty());
    }

    #[test]
    fn missing_directory_is_empty() {
        let (_root, dir) = secure_tree();
        assert!(load_trusted(&dir, "bob", uid()).expect("load").is_empty());
    }

    #[test]
    fn an_unsearchable_directory_is_an_error_not_an_empty_list() {
        let (root, dir) = secure_tree();
        save_trusted(&dir, "alice", &[key(1, "x")]).expect("save");
        fs::set_permissions(root.path(), fs::Permissions::from_mode(0o000)).expect("chmod");
        let result = load_trusted(&dir, "alice", uid());
        fs::set_permissions(root.path(), fs::Permissions::from_mode(TRUST_DIR_MODE)).expect("restore");
        if nix_is_root() {
            return;
        }
        assert!(result.is_err(), "{result:?}");
    }

    fn nix_is_root() -> bool {
        uid() == 0
    }

    #[test]
    fn rejects_wrong_owner() {
        let (_root, dir) = secure_tree();
        save_trusted(&dir, "alice", &[key(1, "x")]).expect("save");
        let err = load_trusted(&dir, "alice", uid().wrapping_add(1)).expect_err("foreign owner");
        assert!(matches!(err, TrustError::Insecure { .. }), "{err}");
    }

    #[test]
    fn rejects_writable_directory_and_file() {
        let (_root, dir) = secure_tree();
        save_trusted(&dir, "alice", &[key(1, "x")]).expect("save");
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o777)).expect("chmod dir");
        assert!(matches!(load_trusted(&dir, "alice", uid()), Err(TrustError::Insecure { .. })));
        fs::set_permissions(&dir, fs::Permissions::from_mode(TRUST_DIR_MODE)).expect("chmod dir");
        fs::set_permissions(dir.join("alice"), fs::Permissions::from_mode(0o666)).expect("chmod file");
        assert!(matches!(load_trusted(&dir, "alice", uid()), Err(TrustError::Insecure { .. })));
    }

    #[test]
    fn rejects_symlinked_file() {
        let (root, dir) = secure_tree();
        save_trusted(&dir, "alice", &[key(1, "x")]).expect("save");
        std::os::unix::fs::symlink(dir.join("alice"), dir.join("mallory")).expect("symlink");
        assert!(load_trusted(&dir, "mallory", uid()).is_err());
        drop(root);
    }

    #[test]
    fn rejects_path_like_users() {
        for user in ["", ".", "..", "a/b", "a\0b"] {
            assert!(matches!(trust_file_path(Path::new("/x"), user), Err(TrustError::InvalidUser(_))));
        }
    }

    #[test]
    fn save_refuses_an_insecure_parent_without_writing() {
        let (root, dir) = secure_tree();
        fs::set_permissions(root.path(), fs::Permissions::from_mode(0o777)).expect("chmod");
        let err = save_trusted(&dir, "alice", &[key(1, "x")]).expect_err("insecure parent");
        assert!(matches!(err, TrustError::Insecure { .. }), "{err}");
        assert!(!dir.join("alice").exists());
    }

    #[test]
    fn save_refuses_files_readers_would_reject() {
        let (_root, dir) = secure_tree();
        save_trusted(&dir, "alice", &[key(1, "kept")]).expect("save");
        let huge: Vec<TrustedKey> = (0..2000).map(|i| key((i % 250) as u8, &"n".repeat(64))).collect();
        assert!(matches!(save_trusted(&dir, "alice", &huge), Err(TrustError::TooLarge(_))));
        assert_eq!(load_trusted(&dir, "alice", uid()).expect("load")[0].name, "kept");
    }

    #[test]
    fn rejects_malformed_lines() {
        let err = parse(Path::new("f"), "# ok\nnot-a-key name\n").expect_err("bad line");
        assert!(matches!(err, TrustError::Parse { line: 2, .. }));
    }
}
