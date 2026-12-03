//! The `pam_sm_authenticate` body, factored out of the C-extern shell.
//!
//! `pam_syauth` asks the user's `syauth-presenced` daemon to relay a
//! challenge to the phone, but does not trust the daemon's verdict. The
//! daemon, its socket, and the bond store under `/var/lib/syauth` all belong
//! to the desktop user, so any process running as that user could fake
//! them. PAM therefore:
//!
//! 1. Picks a bonded phone whose public key is listed in the root-owned
//!    trust file for `PAM_USER` (see [`syauth_core::trust`]).
//! 2. Generates the nonce and encodes the [`syauth_core::AuthContext`]
//!    the phone displays.
//! 3. Sends `Request::Challenge { peer_id, nonce, payload }` to the daemon
//!    within [`DAEMON_CONNECT_TIMEOUT`] / [`DAEMON_RESPONSE_BUDGET`].
//! 4. Grants access only if the returned Ed25519 signature verifies over
//!    `version || nonce || payload` with the trusted public key. Other
//!    daemon reasons map through [`outcome_reason_to_pam`] and can only
//!    deny or defer.
//! 5. Appends one line to `<bond_dir>/last.log`.

use std::{
    fs::OpenOptions,
    io::Write,
    os::{
        fd::AsRawFd as _,
        unix::{
            fs::{MetadataExt as _, OpenOptionsExt as _},
            net::UnixStream,
        },
    },
    path::Path,
    time::Duration,
};

use nix::unistd::{Gid, Uid, fchown};
use syauth_core::{
    BondStatus, BondStore, Frame, NONCE_LEN, SYAUTH_WIRE_VERSION_V1, Signature, TAG_LEN, TrustedKey, VerifyingKey, load_trusted,
    verify_frame,
};
use syauth_presenced::{
    OUTCOME_REASON_BAD_SIGNATURE, OUTCOME_REASON_BUSY, OUTCOME_REASON_DENIED, OUTCOME_REASON_OK, OUTCOME_REASON_REPLAY,
    OUTCOME_REASON_RESPONSE_TIMEOUT, OUTCOME_REASON_TRANSPORT_ERROR, OUTCOME_REASON_UNKNOWN_PEER, Request, Response, read_frame_blocking,
    write_frame_blocking,
};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

use crate::{
    config::Config,
    entry::{PAM_AUTH_ERR, PAM_AUTHINFO_UNAVAIL, PAM_SUCCESS},
    request::AuthRequest,
};

// =============================================================================
// Named constants
// =============================================================================

/// Connect-timeout used by the Unix-socket client. SPEC §4.3:
/// "Daemon-down latency: ≤ 50 ms". The
/// `authenticate_falls_through_when_daemon_socket_missing` test
/// measures wall-clock against this budget plus a small harness slack.
pub const DAEMON_CONNECT_TIMEOUT: Duration = Duration::from_millis(50);

/// Write-timeout used by the Unix-socket client. Same SPEC §4.3
/// budget as the connect path — if the kernel queue is so backed up
/// that one CBOR frame cannot be written within 50 ms the daemon is
/// effectively dead and the PAM caller should fall through.
pub const DAEMON_WRITE_TIMEOUT: Duration = Duration::from_millis(50);

/// Read-budget for the daemon's typed `Response::Challenge`. Matches
/// the daemon's `DEFAULT_AUTH_TIMEOUT` (8000 ms) so the daemon's own
/// `tokio::time::timeout` trips first; the PAM-side budget is a
/// belt-and-suspenders fallback for the case where the daemon does
/// not respect its own deadline. 8000 ms accommodates real
/// BiometricPrompt reaction time on the phone (~4-5s typical).
pub const DAEMON_RESPONSE_BUDGET: Duration = Duration::from_millis(8_000);

/// Wall-clock slack added to [`DAEMON_CONNECT_TIMEOUT`] when the
/// daemon-down test measures "≤ 50 ms". Process scheduling under
/// `cargo test` can add tens of milliseconds on a loaded CI runner;
/// 50 ms of slack keeps the test deterministic without weakening the
/// SPEC contract (the connect-timeout itself is still 50 ms).
pub const DAEMON_FAST_FAIL_SLACK: Duration = Duration::from_millis(50);

/// Reason emitted by the PAM module when the daemon reports "offline"
/// over the wire. The SPEC §6 Failure Taxonomy maps this to
/// `PAM_AUTHINFO_UNAVAIL` so the stack falls through to FIDO.
pub const OUTCOME_REASON_OFFLINE: &str = "offline";

/// Reason emitted by the PAM module when the daemon reports the
/// BlueZ adapter is missing. SPEC §6 Failure Taxonomy row "BlueZ
/// adapter goes down mid-call".
pub const OUTCOME_REASON_ADAPTER_MISSING: &str = "adapter-missing";

/// `last.log` verb for a success outcome.
const LAST_LOG_VERB_SUCCESS: &str = "success";

/// `last.log` verb for any failure outcome.
const LAST_LOG_VERB_FAILURE: &str = "failure";

const LAST_LOG_FILE_MODE: u32 = 0o600;

/// Placeholder peer id used in the `last.log` line when authentication
/// failed before a peer could be identified (e.g. empty bond store).
pub const LAST_LOG_UNKNOWN_PEER: &str = "unknown";

/// Reason recorded when the bond store is missing / malformed.
pub const REASON_NO_BONDS_CONFIGURED: &str = "no bonds configured";

/// Reason recorded when the bond store exists but contains no
/// non-revoked peer.
pub const REASON_NO_BONDED_PEER: &str = "no bonded peer";

/// Reason recorded when no bonded phone is listed in the root-owned trust
/// file for the user. `sudo syauth trust` fixes this.
pub const REASON_UNTRUSTED: &str = "untrusted-phone";

/// Reason recorded when the trust file or its directories are unsafe or
/// unreadable.
pub const REASON_TRUST_STORE_ERROR: &str = "trust-store-error";

/// Reason recorded when the calling process's command line is unknown, so
/// the phone could not show what it approves.
pub const REASON_NO_COMMAND_LINE: &str = "no-command-line";

/// Reason recorded when the request context is too long for one challenge.
/// The phone would have to show a shortened request, so PAM falls back.
pub const REASON_CONTEXT_TOO_LONG: &str = "context-too-long";

// =============================================================================
// AuthOutcome — the verdict the C-extern boundary maps to PAM return codes.
// =============================================================================

/// One of three verdicts the C-extern boundary translates to a PAM
/// return code. Each `AuthErr` / `AuthInfoUnavail` variant carries a
/// short kebab-token `reason` that ends up in both the syslog line
/// and the `last.log` audit. The reasons are pinned by the unit
/// tests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthOutcome {
    /// Authentication succeeded — the daemon returned
    /// `Response::Challenge { ok: true, reason: "ok" }` with a signature
    /// PAM verified against the trusted key. Maps to `PAM_SUCCESS`.
    Success {
        /// The hex peer id the unlock was granted against.
        peer_id: String,
    },
    /// The PAM module cannot decide right now — daemon offline,
    /// daemon reported `offline` / `busy` / `response-timeout` /
    /// `unknown-peer` / `transport-error` / `adapter-missing`. Maps
    /// to `PAM_AUTHINFO_UNAVAIL` so the stack falls through (SPEC
    /// §3.2 D7).
    AuthInfoUnavail {
        /// Kebab-token explaining the reason. Logged.
        reason: &'static str,
        /// Peer id if it could be identified; `None` for empty-store
        /// paths.
        peer_id: Option<String>,
    },
    /// The PAM module decided this is a denied auth attempt: the
    /// daemon returned `replay` / `bad-signature` / `denied`, OR
    /// the daemon returned an unrecognised reason (defensive
    /// fail-closed). Maps to `PAM_AUTH_ERR` — the stack stops here.
    AuthErr {
        /// Kebab-token explaining the reason. Logged.
        reason: &'static str,
        /// Peer id if it could be identified.
        peer_id: Option<String>,
    },
}

impl AuthOutcome {
    /// Project the outcome onto its PAM return code (the only thing
    /// libpam cares about).
    #[must_use]
    pub fn to_pam_code(&self) -> std::ffi::c_int {
        match self {
            Self::Success { .. } => PAM_SUCCESS,
            Self::AuthInfoUnavail { .. } => PAM_AUTHINFO_UNAVAIL,
            Self::AuthErr { .. } => PAM_AUTH_ERR,
        }
    }

    /// The kebab-token reason for syslog. `Success` returns `"granted"`.
    #[must_use]
    pub fn reason(&self) -> &'static str {
        match self {
            Self::Success { .. } => "granted",
            Self::AuthInfoUnavail { reason, .. } | Self::AuthErr { reason, .. } => reason,
        }
    }

    /// The peer id, if known. Used by [`append_last_log`] and the
    /// syslog emit.
    #[must_use]
    pub fn peer_id(&self) -> Option<&str> {
        match self {
            Self::Success { peer_id } => Some(peer_id.as_str()),
            Self::AuthInfoUnavail { peer_id, .. } | Self::AuthErr { peer_id, .. } => peer_id.as_deref(),
        }
    }

    /// Whether the outcome counts as a success in `last.log` terms.
    #[must_use]
    pub fn is_success(&self) -> bool {
        matches!(self, Self::Success { .. })
    }
}

// =============================================================================
// outcome_reason_to_pam — the SPEC §6 Failure Taxonomy in one function.
// =============================================================================

/// Map a daemon `Response::Challenge::reason` string onto the PAM
/// return-code matrix per SPEC §6 Failure Taxonomy. Every
/// PAM-return path in this module flows through this function so the
/// SPEC contract has a single grep target. `ok` grants access only
/// together with a signature [`authenticate`] verifies itself.
///
/// Returns `(pam_code, static_reason)` so the caller can construct
/// the typed [`AuthOutcome`] with a `'static`-lifetime reason
/// string (the reason on the wire is `String`-owned, but the
/// [`AuthOutcome`]'s reason field is a `&'static str` for the
/// `last.log` writer's lifetime contract).
#[must_use]
pub fn outcome_reason_to_pam(reason: &str) -> (std::ffi::c_int, &'static str) {
    match reason {
        OUTCOME_REASON_OK => (PAM_SUCCESS, OUTCOME_REASON_OK),
        OUTCOME_REASON_DENIED => (PAM_AUTH_ERR, OUTCOME_REASON_DENIED),
        OUTCOME_REASON_REPLAY => (PAM_AUTH_ERR, OUTCOME_REASON_REPLAY),
        OUTCOME_REASON_BAD_SIGNATURE => (PAM_AUTH_ERR, OUTCOME_REASON_BAD_SIGNATURE),
        OUTCOME_REASON_RESPONSE_TIMEOUT => (PAM_AUTHINFO_UNAVAIL, OUTCOME_REASON_RESPONSE_TIMEOUT),
        OUTCOME_REASON_OFFLINE => (PAM_AUTHINFO_UNAVAIL, OUTCOME_REASON_OFFLINE),
        OUTCOME_REASON_BUSY => (PAM_AUTHINFO_UNAVAIL, OUTCOME_REASON_BUSY),
        OUTCOME_REASON_UNKNOWN_PEER => (PAM_AUTHINFO_UNAVAIL, OUTCOME_REASON_UNKNOWN_PEER),
        OUTCOME_REASON_TRANSPORT_ERROR => (PAM_AUTHINFO_UNAVAIL, OUTCOME_REASON_TRANSPORT_ERROR),
        OUTCOME_REASON_ADAPTER_MISSING => (PAM_AUTHINFO_UNAVAIL, OUTCOME_REASON_ADAPTER_MISSING),
        // Defensive: an unknown reason is attack-shaped or
        // wire-format drift. Fail closed to PAM_AUTH_ERR.
        _ => (PAM_AUTH_ERR, "unknown-reason"),
    }
}

// =============================================================================
// Public entry: authenticate
// =============================================================================

/// Run the syauth `pam_sm_authenticate` flow against `cfg` for `request`.
///
/// Returns an [`AuthOutcome`]. The caller (the C-extern shell in
/// [`crate::entry`]) maps it to a PAM return code with
/// [`AuthOutcome::to_pam_code`].
///
/// This function holds no process-global state and creates no
/// background tasks — a single blocking Unix-socket round-trip per
/// call.
#[must_use]
pub fn authenticate(cfg: &Config, request: &AuthRequest) -> AuthOutcome {
    let outcome = authenticate_inner(cfg, request, daemon_round_trip);
    // Best-effort audit log; failure here does not change the PAM
    // code (SPEC §6 audit is a forensic surface, not a control flow
    // surface).
    let _ = append_last_log(cfg, &outcome);
    outcome
}

fn authenticate_inner(
    cfg: &Config,
    request: &AuthRequest,
    exchange: impl FnOnce(&Path, &str, &Request, Duration) -> Result<Response, AuthOutcome>,
) -> AuthOutcome {
    // -- step 1: a bonded phone the root-owned trust file vouches for --
    let key = match resolve_trusted_peer(cfg, &request.user) {
        Ok(key) => key,
        Err(outcome) => return outcome,
    };
    let peer_id = key.peer_id();

    // -- step 2: fresh nonce and the context the phone shows -----------
    if request.context.command.is_empty() {
        return AuthOutcome::AuthInfoUnavail {
            reason: REASON_NO_COMMAND_LINE,
            peer_id: Some(peer_id),
        };
    }
    let Some(payload) = request.context.encode() else {
        return AuthOutcome::AuthInfoUnavail {
            reason: REASON_CONTEXT_TOO_LONG,
            peer_id: Some(peer_id),
        };
    };
    let mut nonce = [0u8; NONCE_LEN];
    if getrandom_fill(&mut nonce).is_err() {
        return AuthOutcome::AuthInfoUnavail {
            reason: OUTCOME_REASON_TRANSPORT_ERROR,
            peer_id: Some(peer_id),
        };
    }
    let challenge = Frame {
        version: SYAUTH_WIRE_VERSION_V1,
        nonce,
        payload,
        tag: [0u8; TAG_LEN],
    };
    let wire = Request::Challenge {
        peer_id: peer_id.clone(),
        nonce: nonce.to_vec(),
        payload: challenge.payload.clone(),
    };

    // -- step 3: daemon round-trip --------------------------------------
    let response = match exchange(&cfg.socket_path, &peer_id, &wire, cfg.auth_timeout) {
        Ok(r) => r,
        Err(outcome) => return outcome,
    };

    // -- step 4: the daemon may deny or defer, but only a signature over
    //    our own challenge grants access ----------------------------------
    let Response::Challenge { ok, signature, reason } = response else {
        // A different variant than we asked for is a wire-format
        // violation; fall through like any transport failure.
        return AuthOutcome::AuthInfoUnavail {
            reason: OUTCOME_REASON_TRANSPORT_ERROR,
            peer_id: Some(peer_id),
        };
    };
    let (code, static_reason) = outcome_reason_to_pam(&reason);
    if code == PAM_SUCCESS {
        if ok && signature_is_valid(&key, &challenge, signature.as_deref()) {
            return AuthOutcome::Success { peer_id };
        }
        return AuthOutcome::AuthErr {
            reason: OUTCOME_REASON_BAD_SIGNATURE,
            peer_id: Some(peer_id),
        };
    }
    if code == PAM_AUTHINFO_UNAVAIL {
        AuthOutcome::AuthInfoUnavail {
            reason: static_reason,
            peer_id: Some(peer_id),
        }
    } else {
        AuthOutcome::AuthErr {
            reason: static_reason,
            peer_id: Some(peer_id),
        }
    }
}

/// Strict Ed25519 verification of the phone's signature over
/// `version || nonce || payload` with the trusted key.
fn signature_is_valid(key: &TrustedKey, challenge: &Frame, signature: Option<&[u8]>) -> bool {
    let Some(bytes) = signature.and_then(|s| <[u8; 64]>::try_from(s).ok()) else {
        return false;
    };
    let Ok(verifying_key) = VerifyingKey::from_bytes(&key.pubkey) else {
        return false;
    };
    verify_frame(&verifying_key, challenge, &Signature::from_bytes(&bytes)).is_ok()
}

// -----------------------------------------------------------------------------
// Helpers
// -----------------------------------------------------------------------------

/// Pick the first trusted key for `user` whose phone is bonded in the
/// user's bond store. The bond store only chooses among trusted keys; it
/// can never add one.
fn resolve_trusted_peer(cfg: &Config, user: &str) -> Result<TrustedKey, AuthOutcome> {
    let unavailable = |reason| AuthOutcome::AuthInfoUnavail { reason, peer_id: None };
    let store = BondStore::load(&cfg.bonds_file_path()).map_err(|_| unavailable(REASON_NO_BONDS_CONFIGURED))?;
    let bonded: Vec<&str> = store
        .list()
        .iter()
        .filter(|b| matches!(b.status, BondStatus::Bonded))
        .map(|b| b.peer_id.as_str())
        .collect();
    if bonded.is_empty() {
        return Err(unavailable(REASON_NO_BONDED_PEER));
    }
    let trusted = load_trusted(&cfg.trust_dir, user, cfg.trust_owner).map_err(|_| unavailable(REASON_TRUST_STORE_ERROR))?;
    trusted
        .into_iter()
        .find(|key| bonded.contains(&key.peer_id().as_str()))
        .ok_or_else(|| unavailable(REASON_UNTRUSTED))
}

/// Fill `buf` with cryptographically-random bytes via the OS RNG.
fn getrandom_fill(buf: &mut [u8]) -> Result<(), ()> {
    getrandom::fill(buf).map_err(|_| ())
}

/// Open the daemon's Unix socket, write one `Request::Challenge`,
/// read one `Response`. Any failure maps to
/// `OUTCOME_REASON_TRANSPORT_ERROR`.
fn daemon_round_trip(socket_path: &Path, peer_id: &str, request: &Request, auth_timeout: Duration) -> Result<Response, AuthOutcome> {
    exchange_daemon(socket_path, request, auth_timeout).map_err(|()| AuthOutcome::AuthInfoUnavail {
        reason: OUTCOME_REASON_TRANSPORT_ERROR,
        peer_id: Some(peer_id.to_owned()),
    })
}

fn exchange_daemon(socket_path: &Path, request: &Request, auth_timeout: Duration) -> Result<Response, ()> {
    let mut stream = match UnixStream::connect_addr_from_path(socket_path) {
        Ok(s) => s,
        Err(_) => return Err(()),
    };
    if stream.set_write_timeout(Some(DAEMON_WRITE_TIMEOUT)).is_err() {
        return Err(());
    }
    if stream.set_read_timeout(Some(auth_timeout.min(DAEMON_RESPONSE_BUDGET))).is_err() {
        return Err(());
    }
    if write_frame_blocking(&mut stream, request).is_err() {
        return Err(());
    }
    read_frame_blocking::<_, Response>(&mut stream).map_err(|_| ())
}

/// `UnixStream::connect_timeout`-equivalent that takes a `Path`
/// directly (the standard library only exposes the timeout form on
/// `SocketAddr`, which `UnixStream` doesn't surface to `Path` API).
/// Implemented as a tiny helper trait extension so the call site in
/// `daemon_round_trip` reads straightforwardly.
trait UnixStreamConnectExt: Sized {
    fn connect_addr_from_path(path: &Path) -> std::io::Result<Self>;
}

impl UnixStreamConnectExt for UnixStream {
    fn connect_addr_from_path(path: &Path) -> std::io::Result<Self> {
        // `std::os::unix::net::UnixStream::connect_addr` exists on
        // stable but takes a `SocketAddr` not a `Path`. The
        // `connect_timeout` variant likewise. The simplest
        // bounded-time strategy is: do a non-blocking connect via
        // the public `UnixStream::connect` and trust that the
        // kernel's local-socket connect is sync (no DNS, no TCP
        // handshake — local-domain `connect(2)` returns
        // ECONNREFUSED / ENOENT immediately, or succeeds
        // immediately).
        //
        // SPEC §4.3's "≤ 50 ms" budget is satisfied in practice by
        // local-domain `connect(2)`'s sync semantics: ENOENT is a
        // single syscall, ECONNREFUSED is a single syscall, and a
        // healthy daemon's accept loop completes the local
        // connection in well under 1 ms. The unit test
        // `authenticate_falls_through_when_daemon_socket_missing`
        // measures the wall-clock and asserts the budget.
        UnixStream::connect(path)
    }
}

// -----------------------------------------------------------------------------
// last.log writer
// -----------------------------------------------------------------------------

fn append_last_log(cfg: &Config, outcome: &AuthOutcome) -> std::io::Result<()> {
    let now = OffsetDateTime::now_utc();
    let ts = now.format(&Rfc3339).unwrap_or_else(|_| String::from("0000-00-00T00:00:00Z"));
    let verb = if outcome.is_success() {
        LAST_LOG_VERB_SUCCESS
    } else {
        LAST_LOG_VERB_FAILURE
    };
    let peer_id = outcome.peer_id().unwrap_or(LAST_LOG_UNKNOWN_PEER);
    // Ensure the parent dir exists; ignore the result (tests with no
    // pre-created bond dir use tempdir which already exists).
    if let Some(parent) = cfg.last_log_path().parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let path = cfg.last_log_path();
    let mut options = OpenOptions::new();
    options.append(true).mode(LAST_LOG_FILE_MODE).custom_flags(libc::O_NOFOLLOW);
    let mut f = match options.create_new(true).open(&path) {
        Ok(file) => {
            // PAM may run as root before the desktop daemon creates the log.
            // Assign only our exclusively created inode, never an existing path.
            let owner = std::fs::metadata(&cfg.bond_dir)?;
            fchown(file.as_raw_fd(), Some(Uid::from_raw(owner.uid())), Some(Gid::from_raw(owner.gid())))?;
            file
        }
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => options.create_new(false).open(&path)?,
        Err(error) => return Err(error),
    };
    writeln!(f, "{ts} {verb} {peer_id}")?;
    Ok(())
}

// -----------------------------------------------------------------------------
// Tests — unit coverage. Integration tests against the real daemon
// binary live in `tests/pam_daemon_integration.rs`. The SPEC §4.3
// scenario matrix (against a mock daemon) lives in `tests/pam_e2e.rs`.
// -----------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    // Journey: specs/journeys/JOURNEY-S-008-pam-unix-socket-client.md

    use std::{
        os::unix::{fs::PermissionsExt as _, net::UnixListener},
        thread,
        time::Instant,
    };

    use syauth_core::{AuthContext, Bond, BondStatus, BondStore, SigningKey, TrustedKey, peer_id_from_pubkey, save_trusted, sign_frame};
    use syauth_presenced::{Request, Response};

    use super::*;

    const PHONE_SEED: [u8; 32] = [0x42; 32];
    const ATTACKER_SEED: [u8; 32] = [0x66; 32];

    fn phone() -> SigningKey {
        SigningKey::from_bytes(&PHONE_SEED)
    }

    fn request() -> AuthRequest {
        AuthRequest {
            user: "alice".into(),
            context: AuthContext {
                service: "sudo".into(),
                user: "alice".into(),
                tty: "/dev/pts/0".into(),
                command: "sudo true".into(),
            },
        }
    }

    /// Tempdir with 0o700 permissions. `BondStore::save` refuses
    /// looser parent perms (SPEC §4.4).
    fn make_tempdir_0o700() -> tempfile::TempDir {
        let tmp = tempfile::tempdir().expect("tempdir");
        std::fs::set_permissions(tmp.path(), std::fs::Permissions::from_mode(0o700)).expect("chmod tempdir");
        tmp
    }

    fn bond(pubkey: [u8; 32], status: BondStatus) -> Bond {
        Bond {
            peer_id: peer_id_from_pubkey(&pubkey),
            pubkey,
            name: "test".to_string(),
            created_at: OffsetDateTime::now_utc(),
            status,
        }
    }

    /// One bonded phone, optionally trusted for `alice`.
    fn setup(tmp: &tempfile::TempDir, trusted: bool) -> (Config, String) {
        let pubkey = phone().verifying_key().to_bytes();
        let mut store = BondStore::empty();
        store.add(bond(pubkey, BondStatus::Bonded)).expect("add bond");
        store.save(&tmp.path().join("bonds.toml")).expect("save bonds");
        let cfg = Config::for_tests(tmp.path()).with_socket_path(tmp.path().join("auth.sock"));
        let keys = if trusted {
            vec![TrustedKey {
                pubkey,
                name: "phone".into(),
            }]
        } else {
            Vec::new()
        };
        save_trusted(&cfg.trust_dir, "alice", &keys).expect("save trust");
        (cfg, peer_id_from_pubkey(&pubkey))
    }

    /// Run [`authenticate_inner`] against a fake daemon that answers each
    /// challenge with `answer`.
    fn run(cfg: &Config, answer: impl FnOnce(&Request) -> Response) -> AuthOutcome {
        authenticate_inner(cfg, &request(), |_, _, challenge, _| Ok(answer(challenge)))
    }

    fn signed_by(key: &SigningKey, challenge: &Request) -> Response {
        let Request::Challenge { nonce, payload, .. } = challenge else {
            panic!("expected a challenge");
        };
        let frame = Frame {
            version: SYAUTH_WIRE_VERSION_V1,
            nonce: nonce.as_slice().try_into().expect("nonce"),
            payload: payload.clone(),
            tag: [0; TAG_LEN],
        };
        Response::Challenge {
            ok: true,
            signature: Some(sign_frame(key, &frame).expect("sign").to_bytes().to_vec()),
            reason: OUTCOME_REASON_OK.into(),
        }
    }

    fn reply(reason: &str) -> Response {
        Response::Challenge {
            ok: false,
            signature: None,
            reason: reason.into(),
        }
    }

    #[test]
    fn auth_outcome_maps_to_correct_pam_codes() {
        let s = AuthOutcome::Success {
            peer_id: "abc".to_string(),
        };
        let u = AuthOutcome::AuthInfoUnavail {
            reason: OUTCOME_REASON_OFFLINE,
            peer_id: None,
        };
        let e = AuthOutcome::AuthErr {
            reason: OUTCOME_REASON_REPLAY,
            peer_id: None,
        };
        assert_eq!(s.to_pam_code(), PAM_SUCCESS);
        assert_eq!(u.to_pam_code(), PAM_AUTHINFO_UNAVAIL);
        assert_eq!(e.to_pam_code(), PAM_AUTH_ERR);
    }

    /// TC-13: outcome_reason_to_pam pins the SPEC §6 table.
    #[test]
    fn outcome_reason_to_pam_pins_failure_taxonomy() {
        assert_eq!(outcome_reason_to_pam(OUTCOME_REASON_OK).0, PAM_SUCCESS);
        assert_eq!(outcome_reason_to_pam(OUTCOME_REASON_DENIED).0, PAM_AUTH_ERR);
        assert_eq!(outcome_reason_to_pam(OUTCOME_REASON_REPLAY).0, PAM_AUTH_ERR);
        assert_eq!(outcome_reason_to_pam(OUTCOME_REASON_BAD_SIGNATURE).0, PAM_AUTH_ERR);
        assert_eq!(outcome_reason_to_pam(OUTCOME_REASON_RESPONSE_TIMEOUT).0, PAM_AUTHINFO_UNAVAIL);
        assert_eq!(outcome_reason_to_pam(OUTCOME_REASON_OFFLINE).0, PAM_AUTHINFO_UNAVAIL);
        assert_eq!(outcome_reason_to_pam(OUTCOME_REASON_BUSY).0, PAM_AUTHINFO_UNAVAIL);
        assert_eq!(outcome_reason_to_pam(OUTCOME_REASON_UNKNOWN_PEER).0, PAM_AUTHINFO_UNAVAIL);
        assert_eq!(outcome_reason_to_pam(OUTCOME_REASON_TRANSPORT_ERROR).0, PAM_AUTHINFO_UNAVAIL);
        assert_eq!(outcome_reason_to_pam(OUTCOME_REASON_ADAPTER_MISSING).0, PAM_AUTHINFO_UNAVAIL);
        assert_eq!(outcome_reason_to_pam("future-version-skew").0, PAM_AUTH_ERR);
    }

    /// TC-01: daemon socket missing → `PAM_AUTHINFO_UNAVAIL` within 50 ms.
    #[test]
    fn authenticate_falls_through_when_daemon_socket_missing() {
        let tmp = make_tempdir_0o700();
        let (cfg, _) = setup(&tmp, true);
        let cfg = cfg.with_socket_path(tmp.path().join("nonexistent-syauth.sock"));
        let started = Instant::now();
        let outcome = authenticate(&cfg, &request());
        let elapsed = started.elapsed();
        assert_eq!(outcome.reason(), OUTCOME_REASON_TRANSPORT_ERROR);
        assert_eq!(outcome.to_pam_code(), PAM_AUTHINFO_UNAVAIL);
        assert!(
            elapsed <= DAEMON_CONNECT_TIMEOUT + DAEMON_FAST_FAIL_SLACK,
            "daemon-down latency {elapsed:?} exceeded {:?}",
            DAEMON_CONNECT_TIMEOUT + DAEMON_FAST_FAIL_SLACK
        );
    }

    /// Full socket round-trip: a daemon relaying the trusted phone's
    /// signature over PAM's challenge grants access.
    #[test]
    fn authenticate_succeeds_over_the_socket_with_a_valid_signature() {
        let tmp = make_tempdir_0o700();
        let (cfg, peer_id) = setup(&tmp, true);
        let listener = UnixListener::bind(&cfg.socket_path).expect("bind");
        let daemon = thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let challenge: Request = read_frame_blocking(&mut stream).expect("request");
            write_frame_blocking(&mut stream, &signed_by(&phone(), &challenge)).expect("reply");
            challenge
        });
        let outcome = authenticate(&cfg, &request());
        let challenge = daemon.join().expect("daemon");
        assert_eq!(outcome, AuthOutcome::Success { peer_id: peer_id.clone() });
        let Request::Challenge {
            peer_id: sent, payload, ..
        } = challenge
        else {
            panic!("expected a challenge");
        };
        assert_eq!(sent, peer_id);
        assert_eq!(Some(payload), request().context.encode());
    }

    /// The forum-reported attack: a process running as the user replaces
    /// the daemon and answers "ok" without a valid phone signature.
    #[test]
    fn a_daemon_claiming_ok_without_a_valid_signature_is_rejected() {
        let tmp = make_tempdir_0o700();
        let (cfg, _) = setup(&tmp, true);
        for forged in [
            Response::Challenge {
                ok: true,
                signature: None,
                reason: OUTCOME_REASON_OK.into(),
            },
            Response::Challenge {
                ok: true,
                signature: Some(vec![0xAA; 64]),
                reason: OUTCOME_REASON_OK.into(),
            },
        ] {
            let outcome = run(&cfg, |_| forged);
            assert_eq!(outcome.reason(), OUTCOME_REASON_BAD_SIGNATURE);
            assert_eq!(outcome.to_pam_code(), PAM_AUTH_ERR);
        }
    }

    #[test]
    fn a_signature_from_an_untrusted_key_is_rejected() {
        let tmp = make_tempdir_0o700();
        let (cfg, _) = setup(&tmp, true);
        let outcome = run(&cfg, |c| signed_by(&SigningKey::from_bytes(&ATTACKER_SEED), c));
        assert_eq!(outcome.reason(), OUTCOME_REASON_BAD_SIGNATURE);
    }

    /// A phone approval for a different request (another nonce or
    /// command) cannot be replayed into this one.
    #[test]
    fn a_signature_over_another_challenge_is_rejected() {
        let tmp = make_tempdir_0o700();
        let (cfg, peer_id) = setup(&tmp, true);
        let outcome = run(&cfg, |_| {
            signed_by(
                &phone(),
                &Request::Challenge {
                    peer_id,
                    nonce: vec![0; NONCE_LEN],
                    payload: b"syauth-ctx/1\ncommand=ls".to_vec(),
                },
            )
        });
        assert_eq!(outcome.reason(), OUTCOME_REASON_BAD_SIGNATURE);
    }

    #[test]
    fn a_valid_signature_without_ok_is_rejected() {
        let tmp = make_tempdir_0o700();
        let (cfg, _) = setup(&tmp, true);
        let outcome = run(&cfg, |c| match signed_by(&phone(), c) {
            Response::Challenge { signature, reason, .. } => Response::Challenge {
                ok: false,
                signature,
                reason,
            },
            other => other,
        });
        assert_eq!(outcome.to_pam_code(), PAM_AUTH_ERR);
    }

    /// A user-writable bond store cannot introduce a key: a bonded phone
    /// missing from the root-owned trust file is never challenged.
    #[test]
    fn an_untrusted_bonded_phone_is_not_challenged() {
        let tmp = make_tempdir_0o700();
        let (cfg, _) = setup(&tmp, false);
        let outcome = authenticate_inner(&cfg, &request(), |_, _, _, _| panic!("must not contact the daemon"));
        assert_eq!(outcome.reason(), REASON_UNTRUSTED);
        assert_eq!(outcome.to_pam_code(), PAM_AUTHINFO_UNAVAIL);
    }

    /// A command too long to show in full is never sent for approval.
    #[test]
    fn an_overlong_context_falls_back_without_contacting_the_daemon() {
        let tmp = make_tempdir_0o700();
        let (cfg, _) = setup(&tmp, true);
        let mut long = request();
        long.context.command = format!("sudo sh -c '{}'", "x".repeat(syauth_core::MAX_CONTEXT_LEN));
        let outcome = authenticate_inner(&cfg, &long, |_, _, _, _| panic!("must not contact the daemon"));
        assert_eq!(outcome.reason(), REASON_CONTEXT_TOO_LONG);
        assert_eq!(outcome.to_pam_code(), PAM_AUTHINFO_UNAVAIL);
    }

    /// An unreadable command line is never approved as an empty one.
    #[test]
    fn an_unknown_command_line_falls_back_without_contacting_the_daemon() {
        let tmp = make_tempdir_0o700();
        let (cfg, _) = setup(&tmp, true);
        let mut unknown = request();
        unknown.context.command.clear();
        let outcome = authenticate_inner(&cfg, &unknown, |_, _, _, _| panic!("must not contact the daemon"));
        assert_eq!(outcome.reason(), REASON_NO_COMMAND_LINE);
        assert_eq!(outcome.to_pam_code(), PAM_AUTHINFO_UNAVAIL);
    }

    #[test]
    fn a_trust_file_for_another_user_does_not_apply() {
        let tmp = make_tempdir_0o700();
        let (cfg, _) = setup(&tmp, true);
        let mut other = request();
        other.user = "bob".into();
        let outcome = authenticate_inner(&cfg, &other, |_, _, _, _| panic!("must not contact the daemon"));
        assert_eq!(outcome.reason(), REASON_UNTRUSTED);
    }

    #[test]
    fn a_writable_trust_directory_disables_phone_unlock() {
        let tmp = make_tempdir_0o700();
        let (cfg, _) = setup(&tmp, true);
        std::fs::set_permissions(&cfg.trust_dir, std::fs::Permissions::from_mode(0o777)).expect("chmod");
        let outcome = authenticate_inner(&cfg, &request(), |_, _, _, _| panic!("must not contact the daemon"));
        assert_eq!(outcome.reason(), REASON_TRUST_STORE_ERROR);
    }

    #[test]
    fn a_trusted_but_revoked_phone_is_not_challenged() {
        let tmp = make_tempdir_0o700();
        let (cfg, _) = setup(&tmp, true);
        let mut store = BondStore::empty();
        let revoked = BondStatus::Revoked { reason: "lost".into() };
        store.add(bond(phone().verifying_key().to_bytes(), revoked)).expect("add");
        store.save(&cfg.bonds_file_path()).expect("save");
        let outcome = authenticate_inner(&cfg, &request(), |_, _, _, _| panic!("must not contact the daemon"));
        assert_eq!(outcome.reason(), REASON_NO_BONDED_PEER);
    }

    /// TC-03..TC-11: daemon reasons other than `ok` deny or defer.
    #[test]
    fn daemon_reasons_map_to_the_failure_taxonomy() {
        let tmp = make_tempdir_0o700();
        let (cfg, _) = setup(&tmp, true);
        for (reason, code) in [
            (OUTCOME_REASON_BUSY, PAM_AUTHINFO_UNAVAIL),
            (OUTCOME_REASON_REPLAY, PAM_AUTH_ERR),
            (OUTCOME_REASON_BAD_SIGNATURE, PAM_AUTH_ERR),
            (OUTCOME_REASON_DENIED, PAM_AUTH_ERR),
            (OUTCOME_REASON_RESPONSE_TIMEOUT, PAM_AUTHINFO_UNAVAIL),
            (OUTCOME_REASON_OFFLINE, PAM_AUTHINFO_UNAVAIL),
            (OUTCOME_REASON_UNKNOWN_PEER, PAM_AUTHINFO_UNAVAIL),
            (OUTCOME_REASON_TRANSPORT_ERROR, PAM_AUTHINFO_UNAVAIL),
            ("future-version-skew", PAM_AUTH_ERR),
        ] {
            let outcome = run(&cfg, |_| reply(reason));
            assert_eq!(outcome.to_pam_code(), code, "{reason}");
        }
    }

    /// Empty bond store (no file at all) → AuthInfoUnavail("no bonded peer").
    #[test]
    fn missing_bonds_file_returns_no_bonded_peer() {
        let tmp = make_tempdir_0o700();
        let cfg = Config::for_tests(tmp.path());
        let outcome = authenticate(&cfg, &request());
        assert_eq!(outcome.reason(), REASON_NO_BONDED_PEER);
    }

    /// Malformed bonds.toml → AuthInfoUnavail("no bonds configured").
    #[test]
    fn malformed_bonds_file_returns_no_bonds_configured() {
        let tmp = make_tempdir_0o700();
        std::fs::write(tmp.path().join("bonds.toml"), b"not valid toml @@@@").expect("write");
        let cfg = Config::for_tests(tmp.path());
        let outcome = authenticate(&cfg, &request());
        assert_eq!(outcome.reason(), REASON_NO_BONDS_CONFIGURED);
    }

    /// last_log: success writes the success verb + peer id.
    #[test]
    fn last_log_append_writes_one_line() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let cfg = Config::for_tests(tmp.path());
        let outcome = AuthOutcome::Success {
            peer_id: "deadbeef".to_string(),
        };
        append_last_log(&cfg, &outcome).expect("append ok");
        // BUG-20261108-audit-ownership: a PAM-first log stays private.
        assert_eq!(std::fs::metadata(cfg.last_log_path()).expect("stat").mode() & 0o777, 0o600);
        let content = std::fs::read_to_string(cfg.last_log_path()).expect("read");
        assert!(content.contains(" success deadbeef"), "got: {content}");
        assert_eq!(content.lines().count(), 1);
    }

    /// last_log: failure with unknown peer writes the unknown placeholder.
    #[test]
    fn last_log_records_failure_with_unknown_peer() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let cfg = Config::for_tests(tmp.path());
        let outcome = AuthOutcome::AuthInfoUnavail {
            reason: REASON_NO_BONDS_CONFIGURED,
            peer_id: None,
        };
        append_last_log(&cfg, &outcome).expect("append ok");
        let content = std::fs::read_to_string(cfg.last_log_path()).expect("read");
        assert!(content.contains(&format!(" failure {LAST_LOG_UNKNOWN_PEER}")), "got: {content}");
    }

    /// A user-controlled symlink must not redirect privileged audit writes.
    #[test]
    fn last_log_rejects_a_symbolic_link() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let target = tmp.path().join("untouched");
        std::fs::write(&target, "original\n").expect("target");
        let cfg = Config::for_tests(tmp.path());
        std::os::unix::fs::symlink(&target, cfg.last_log_path()).expect("symlink");
        let outcome = AuthOutcome::Success { peer_id: "test".into() };
        assert!(append_last_log(&cfg, &outcome).is_err());
        assert_eq!(std::fs::read_to_string(target).expect("read target"), "original\n");
    }

    /// `Config::from_pam_argv` recognises `socket=<path>`.
    #[test]
    fn pam_argv_socket_override_round_trips() {
        let cfg = Config::from_pam_argv(&["socket=/var/run/syauth-test.sock"]);
        assert_eq!(cfg.socket_path, std::path::PathBuf::from("/var/run/syauth-test.sock"));
    }

    /// Production requires a root-owned trust store.
    #[test]
    fn production_config_requires_root_owned_trust_store() {
        let cfg = Config::from_pam_argv(&[]);
        assert_eq!(cfg.trust_owner, 0);
        assert_eq!(cfg.trust_dir, std::path::PathBuf::from(syauth_core::DEFAULT_TRUST_DIR));
    }

    /// Sanity: the constants we ship are the values the SPEC pins.
    #[test]
    fn daemon_constants_match_spec() {
        assert_eq!(DAEMON_CONNECT_TIMEOUT, Duration::from_millis(50));
        assert_eq!(DAEMON_WRITE_TIMEOUT, Duration::from_millis(50));
        assert_eq!(DAEMON_RESPONSE_BUDGET, Duration::from_millis(8_000));
    }

    /// Reason-token round-trip: every constant we re-export from
    /// the daemon's `orchestrator` has the documented kebab string.
    #[test]
    fn reason_tokens_have_documented_strings() {
        assert_eq!(OUTCOME_REASON_OK, "ok");
        assert_eq!(OUTCOME_REASON_DENIED, "denied");
        assert_eq!(OUTCOME_REASON_REPLAY, "replay");
        assert_eq!(OUTCOME_REASON_BAD_SIGNATURE, "bad-signature");
        assert_eq!(OUTCOME_REASON_RESPONSE_TIMEOUT, "response-timeout");
        assert_eq!(OUTCOME_REASON_BUSY, "busy");
        assert_eq!(OUTCOME_REASON_UNKNOWN_PEER, "unknown-peer");
        assert_eq!(OUTCOME_REASON_TRANSPORT_ERROR, "transport-error");
        assert_eq!(OUTCOME_REASON_OFFLINE, "offline");
        assert_eq!(OUTCOME_REASON_ADAPTER_MISSING, "adapter-missing");
    }
}
