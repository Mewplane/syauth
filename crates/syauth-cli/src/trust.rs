//! `syauth trust` / `syauth untrust` — manage the root-owned trust file.
//!
//! PAM accepts a phone signature only for keys listed in
//! `/etc/syauth/trusted/<user>`. The bond store under `/var/lib/syauth` is
//! writable by the desktop user, so copying a key from it requires root:
//! `sudo` authenticates that the user, not a process acting as the user,
//! approves the new key. `syauth pair` and `syauth revoke` run these
//! commands through `sudo` themselves.

use std::{
    fs::{DirBuilder, File, OpenOptions},
    io::{self, Write},
    os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _},
    path::{Path, PathBuf},
    process::Command,
};

use clap::Parser;
use syauth_core::{BondStatus, BondStore, DEFAULT_TRUST_DIR, TrustError, TrustedKey, load_trusted, save_trusted};
use thiserror::Error;

use crate::pair::{DEFAULT_BOND_DIR, bonds_path};

/// Options for `syauth trust`.
#[derive(Debug, Parser, Clone)]
pub struct TrustOpts {
    /// Peer id of the bonded phone (see `syauth list`).
    #[arg(long)]
    pub id: String,
    /// User whose PAM authentication accepts this phone. Defaults to the
    /// user who invoked `sudo`.
    #[arg(long)]
    pub user: Option<String>,
    /// Expected phone public key (64 hex digits). `syauth pair` passes the
    /// key it negotiated, so a bond store modified in the meantime is
    /// rejected instead of trusted.
    #[arg(long, value_name = "HEX")]
    pub pubkey: Option<String>,
    /// Directory holding the bonds file.
    #[arg(long, default_value = DEFAULT_BOND_DIR)]
    pub bond_dir: PathBuf,
    /// Root-owned trust directory (tests only).
    #[arg(long, default_value = DEFAULT_TRUST_DIR, hide = true)]
    pub trust_dir: PathBuf,
}

/// Options for `syauth untrust`.
#[derive(Debug, Parser, Clone)]
pub struct UntrustOpts {
    /// Peer id to remove.
    #[arg(long)]
    pub id: String,
    /// User whose trust file to edit. Defaults to the user who invoked
    /// `sudo`.
    #[arg(long)]
    pub user: Option<String>,
    /// Root-owned trust directory (tests only).
    #[arg(long, default_value = DEFAULT_TRUST_DIR, hide = true)]
    pub trust_dir: PathBuf,
}

/// Errors from `trust` / `untrust`.
#[derive(Debug, Error)]
pub enum TrustCmdError {
    /// Writing the system trust directory needs root.
    #[error("must run as root; use `sudo syauth {0}`")]
    NotRoot(&'static str),
    /// No `--user` and no `SUDO_USER`.
    #[error("pass --user <name>")]
    NoUser,
    /// `--user` names no local account.
    #[error("no such user: {0}")]
    UnknownUser(String),
    /// The id is not a bonded phone.
    #[error("no active bond with id={0} (run `syauth list`)")]
    UnknownBond(String),
    /// The bond store's key differs from the expected `--pubkey`.
    #[error("the bond store's key for id={0} does not match the paired phone; it changed after pairing, so pair again")]
    KeyMismatch(String),
    /// Bond store failure.
    #[error("bond store error: {0}")]
    Bond(#[from] syauth_core::BondError),
    /// Trust store failure.
    #[error("trust store error: {0}")]
    Trust(#[from] TrustError),
    /// Output failure.
    #[error("i/o error: {0}")]
    Io(#[from] io::Error),
    /// The edit lock could not be taken.
    #[error("cannot lock {path}: {source}")]
    Lock {
        /// The lock file.
        path: PathBuf,
        /// The underlying error.
        #[source]
        source: io::Error,
    },
}

/// Serialize trust-file edits so a concurrent `trust` cannot write back a
/// phone that `untrust` just removed. The lock is `<trust_dir>.lock`, next to
/// the trust directory, and is released when the returned guard drops.
fn lock_trust_store(trust_dir: &Path) -> Result<nix::fcntl::Flock<File>, TrustCmdError> {
    let path = trust_dir.with_extension("lock");
    let lock_err = |source| TrustCmdError::Lock {
        path: path.clone(),
        source,
    };
    if let Some(parent) = trust_dir.parent() {
        DirBuilder::new().recursive(true).mode(0o755).create(parent).map_err(lock_err)?;
    }
    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .custom_flags(nix::libc::O_NOFOLLOW)
        .open(&path)
        .map_err(lock_err)?;
    nix::fcntl::Flock::lock(file, nix::fcntl::FlockArg::LockExclusive).map_err(|(_, errno)| lock_err(errno.into()))
}

fn euid() -> u32 {
    nix::unistd::geteuid().as_raw()
}

/// Root is required unless a test points the command at its own directory.
fn require_root(trust_dir: &Path, verb: &'static str) -> Result<(), TrustCmdError> {
    if trust_dir == Path::new(DEFAULT_TRUST_DIR) && euid() != 0 {
        return Err(TrustCmdError::NotRoot(verb));
    }
    Ok(())
}

fn resolve_user(user: Option<&str>) -> Result<String, TrustCmdError> {
    let name = match user {
        Some(name) => name.to_owned(),
        None => std::env::var("SUDO_USER").map_err(|_| TrustCmdError::NoUser)?,
    };
    match nix::unistd::User::from_name(&name) {
        Ok(Some(_)) => Ok(name),
        _ => Err(TrustCmdError::UnknownUser(name)),
    }
}

/// Add the bonded phone `opts.id` to the user's trust file.
///
/// # Errors
/// Any [`TrustCmdError`].
pub fn run_trust(opts: &TrustOpts, writer: &mut dyn Write) -> Result<(), TrustCmdError> {
    require_root(&opts.trust_dir, "trust")?;
    let user = resolve_user(opts.user.as_deref())?;
    let _lock = lock_trust_store(&opts.trust_dir)?;
    let store = BondStore::load(&bonds_path(&opts.bond_dir))?;
    let bond = store
        .list()
        .iter()
        .find(|b| b.peer_id == opts.id && matches!(b.status, BondStatus::Bonded))
        .ok_or_else(|| TrustCmdError::UnknownBond(opts.id.clone()))?;
    if let Some(expected) = &opts.pubkey
        && !expected.eq_ignore_ascii_case(&hex(&bond.pubkey))
    {
        return Err(TrustCmdError::KeyMismatch(opts.id.clone()));
    }
    let mut keys = load_trusted(&opts.trust_dir, &user, euid())?;
    if keys.iter().any(|k| k.pubkey == bond.pubkey) {
        writeln!(writer, "{} (id={}) is already trusted for {user}", bond.name, bond.peer_id)?;
        return Ok(());
    }
    keys.push(TrustedKey {
        pubkey: bond.pubkey,
        name: bond.name.clone(),
    });
    save_trusted(&opts.trust_dir, &user, &keys)?;
    writeln!(
        writer,
        "trusted {} (id={}) for {user}; PAM now accepts its signatures",
        bond.name, bond.peer_id
    )?;
    Ok(())
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Remove `opts.id` from the user's trust file. Idempotent.
///
/// # Errors
/// Any [`TrustCmdError`].
pub fn run_untrust(opts: &UntrustOpts, writer: &mut dyn Write) -> Result<(), TrustCmdError> {
    require_root(&opts.trust_dir, "untrust")?;
    let user = resolve_user(opts.user.as_deref())?;
    let _lock = lock_trust_store(&opts.trust_dir)?;
    let mut keys = load_trusted(&opts.trust_dir, &user, euid())?;
    let before = keys.len();
    keys.retain(|k| k.peer_id() != opts.id);
    if keys.len() == before {
        writeln!(writer, "id={} was not trusted for {user}", opts.id)?;
        return Ok(());
    }
    save_trusted(&opts.trust_dir, &user, &keys)?;
    writeln!(writer, "removed id={} from {user}'s trusted phones", opts.id)?;
    Ok(())
}

/// The desktop user whose trust file `pair` and `revoke` edit: the user who
/// ran `sudo` when running as root through it, otherwise the real user.
#[must_use]
pub fn desktop_user() -> Option<String> {
    if euid() == 0
        && let Ok(name) = std::env::var("SUDO_USER")
    {
        return Some(name);
    }
    nix::unistd::User::from_uid(nix::unistd::getuid()).ok().flatten().map(|u| u.name)
}

/// Run `syauth <args>` as root through `sudo` for the invoking user.
/// Returns whether the command succeeded.
pub fn run_privileged(args: &[&str]) -> bool {
    let Ok(exe) = std::env::current_exe() else {
        return false;
    };
    let Some(user) = desktop_user() else {
        return false;
    };
    let mut command = if euid() == 0 { Command::new(&exe) } else { Command::new("sudo") };
    if euid() != 0 {
        command.arg(&exe);
    }
    command.args(args).args(["--user", &user]);
    command.status().is_ok_and(|status| status.success())
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt as _;

    use syauth_core::{Bond, peer_id_from_pubkey};
    use time::macros::datetime;

    use super::*;

    const PUBKEY: [u8; 32] = [0x07; 32];

    fn me() -> String {
        nix::unistd::User::from_uid(nix::unistd::getuid())
            .expect("lookup")
            .expect("current user")
            .name
    }

    fn setup(status: BondStatus) -> (tempfile::TempDir, TrustOpts) {
        let tmp = tempfile::tempdir().expect("tempdir");
        std::fs::set_permissions(tmp.path(), std::fs::Permissions::from_mode(0o755)).expect("chmod");
        let bond_dir = tmp.path().join("bonds");
        let mut store = BondStore::empty();
        store
            .add(Bond {
                peer_id: peer_id_from_pubkey(&PUBKEY),
                pubkey: PUBKEY,
                name: "Pixel".into(),
                created_at: datetime!(2026-05-15 12:00:00 UTC),
                status,
            })
            .expect("add");
        store.save(&bonds_path(&bond_dir)).expect("save");
        let opts = TrustOpts {
            id: peer_id_from_pubkey(&PUBKEY),
            user: Some(me()),
            pubkey: None,
            bond_dir,
            trust_dir: tmp.path().join("trusted"),
        };
        (tmp, opts)
    }

    #[test]
    fn trust_then_untrust_round_trips() {
        let (_tmp, opts) = setup(BondStatus::Bonded);
        let mut out = Vec::new();
        run_trust(&opts, &mut out).expect("trust");
        run_trust(&opts, &mut out).expect("idempotent");
        let keys = load_trusted(&opts.trust_dir, &me(), euid()).expect("load");
        assert_eq!(keys.len(), 1);
        assert_eq!(keys[0].pubkey, PUBKEY);
        let untrust = UntrustOpts {
            id: opts.id.clone(),
            user: opts.user.clone(),
            trust_dir: opts.trust_dir.clone(),
        };
        run_untrust(&untrust, &mut out).expect("untrust");
        assert!(load_trusted(&opts.trust_dir, &me(), euid()).expect("load").is_empty());
        let text = String::from_utf8(out).expect("utf8");
        assert!(text.contains("already trusted"), "{text}");
    }

    #[test]
    fn a_bond_store_key_swapped_after_pairing_is_rejected() {
        let (_tmp, mut opts) = setup(BondStatus::Bonded);
        opts.pubkey = Some(hex(&[0x08; 32]));
        assert!(matches!(run_trust(&opts, &mut Vec::new()), Err(TrustCmdError::KeyMismatch(_))));
        assert!(load_trusted(&opts.trust_dir, &me(), euid()).expect("load").is_empty());
        opts.pubkey = Some(hex(&PUBKEY).to_uppercase());
        run_trust(&opts, &mut Vec::new()).expect("matching key");
    }

    #[test]
    fn edits_wait_for_the_trust_lock() {
        let (_tmp, opts) = setup(BondStatus::Bonded);
        let held = lock_trust_store(&opts.trust_dir).expect("lock");
        let worker = {
            let opts = opts.clone();
            std::thread::spawn(move || run_trust(&opts, &mut Vec::new()))
        };
        std::thread::sleep(std::time::Duration::from_millis(200));
        assert!(!worker.is_finished(), "trust must wait while another edit holds the lock");
        assert!(load_trusted(&opts.trust_dir, &me(), euid()).expect("load").is_empty());
        drop(held);
        worker.join().expect("join").expect("trust");
        assert_eq!(load_trusted(&opts.trust_dir, &me(), euid()).expect("load").len(), 1);
    }

    #[test]
    fn revoked_bonds_cannot_be_trusted() {
        let (_tmp, opts) = setup(BondStatus::Revoked { reason: "lost".into() });
        assert!(matches!(run_trust(&opts, &mut Vec::new()), Err(TrustCmdError::UnknownBond(_))));
    }

    #[test]
    fn unknown_users_are_rejected() {
        let (_tmp, mut opts) = setup(BondStatus::Bonded);
        opts.user = Some("no-such-user-syauth-test".into());
        assert!(matches!(run_trust(&opts, &mut Vec::new()), Err(TrustCmdError::UnknownUser(_))));
    }

    #[test]
    fn the_system_trust_dir_requires_root() {
        if euid() == 0 {
            return;
        }
        let (_tmp, mut opts) = setup(BondStatus::Bonded);
        opts.trust_dir = PathBuf::from(DEFAULT_TRUST_DIR);
        assert!(matches!(run_trust(&opts, &mut Vec::new()), Err(TrustCmdError::NotRoot("trust"))));
    }
}
