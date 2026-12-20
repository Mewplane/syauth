//! S-011 integration test: `syauth pair` flow against an injected mock
//! [`PairBackend`].
//!
//! Per the DoD, this test drives the public surface of the `syauth_cli::pair`
//! module against a `MockPairBackend` that emits LESC simulation events. It
//! NEVER touches a real Bluetooth adapter — the integration is purely
//! in-process tokio + library calls.
//!
//! Coverage matrix:
//!
//! | TC  | DoD line                                  | Scenario                                                                    |
//! |-----|-------------------------------------------|-----------------------------------------------------------------------------|
//! | 01  | "syauth pair ... writes the bond"          | Golden: golden LESC, OOB accepted, `BondStore` gains exactly one entry.    |
//! | 02  | "Refuses ... without LE Secure Connections" | Adapter capability flag false → typed `LescUnsupported` error.             |
//! | 03  | "On timeout (default 60 s) ... no partial bond" | Mock LESC never resolves; `--timeout-secs 1` → `Revoked { Timeout }`, file byte-equal. |
//! | 04  | "non-interactive when `--yes` is passed" / operator-rejects path | Mock supplies `N`; result is `Revoked { OperatorReject }`, file byte-equal. |
//! | 05  | "syauth list shows the new peer immediately" | TC-01 store passed to `render_list_to` ⇒ output contains the peer name.    |
//! | 06  | "ambiguous --peer with --yes"               | Two candidates match `--peer pixel` + `--yes` → `AmbiguousPeer { ... }`.   |
//! | 07  | "--yes does not skip the LESC check"         | `LescUnsupported` is returned even when `--yes` is set.                    |
//! | 08  | BUG-20261018-0120 (SPEC §3.2 D5)             | Default flags install the stdio numeric-comparison answer before scanning. |
//! | 09  | BUG-20261018-0120                            | `--yes` installs the auto-accept answer.                                  |
//! | 10  | BUG-20261018-0120                            | `--waybar` installs the waybar answer.                                    |
//! | 11  | BUG-20261018-0120                            | The flow's prompt is servable from the operator-keystroke queue.          |
//!
//! All seven cases collectively satisfy the brief's "at least 4 cases" floor
//! (golden, LESC-unsupported, timeout, rejected-Y/N) plus three additional
//! coverage rows.

#![allow(clippy::expect_used)] // tests are allowed to expect()

use std::{
    fs,
    io::Cursor,
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};

use async_trait::async_trait;
use syauth_cli::{
    list::render_list_to,
    pair::{
        AdapterInfo, ConfirmSource, LescOutcome, ListOpts, PairBackend, PairCandidate, PairError, PairOpts, PairingPhase, RevokeReason,
        bonds_path, run_pair_with_io,
    },
};
use syauth_core::{BondStore, peer_id_from_pubkey};
use tempfile::TempDir;
use tokio::{
    sync::Notify,
    time::{Duration as TokioDuration, sleep},
};

// ---------------------------------------------------------------------------
// Test fixtures.
// ---------------------------------------------------------------------------

const TEST_ADAPTER: &str = "hci0";
/// Adapter the mock reports as BlueZ's default when no `--adapter` is given.
const MOCK_DEFAULT_ADAPTER: &str = "hci1";
const TEST_PEER_NAME: &str = "alex-pixel";
const TEST_PEER_ADDR: &str = "AA:BB:CC:DD:EE:01";
const TEST_PEER_NAME_SPARE: &str = "alex-pixel-spare";
const TEST_PEER_ADDR_SPARE: &str = "AA:BB:CC:DD:EE:02";
const GOLDEN_PUBKEY: [u8; 32] = [0x21; 32];
const GOLDEN_BOND_KEY: [u8; 32] = [0x42; 32];
const GOLDEN_NUMERIC_CODE: u32 = 482_615;
const TIMEOUT_SECS_TIGHT: u64 = 1;
const TIMEOUT_SECS_LOOSE: u64 = 60;
const TIMEOUT_GRACE: TokioDuration = TokioDuration::from_millis(500);
/// Delay before a simulated operator keystroke lands on the queue, so a
/// prompt that blocks waiting for input is provably waiting (TC-11).
const OPERATOR_LINE_DELAY_MS: u64 = 100;

fn temp_bond_dir() -> TempDir {
    TempDir::new().expect("tempdir")
}

/// `--bond-dir` resolved against `td`. Mirrors S-005's
/// `temp_bonds_path(td).parent()` convention so the parent directory mode
/// is 0o700 after `BondStore::save` runs (which `tempfile::TempDir` itself
/// does NOT guarantee — on most Linux setups `/tmp` is 0o755 and so is a
/// fresh `TempDir`).
fn bond_dir_path(td: &TempDir) -> std::path::PathBuf {
    td.path().join("syauth")
}

fn pair_opts(td: &TempDir, peer_filter: Option<&str>, timeout_secs: u64, yes: bool) -> PairOpts {
    PairOpts {
        adapter: Some(TEST_ADAPTER.to_owned()),
        peer: peer_filter.map(str::to_owned),
        timeout_secs,
        bond_dir: bond_dir_path(td),
        yes,
        waybar: false,
        // S-019 added the hidden `--scripted-oob` flag; the S-011 cases
        // never set it (they exercise the interactive path or `--yes`).
        scripted_oob: None,
        // `--force` was added with the typed `PeerAlreadyBonded` error;
        // tests that exercise the `--force` path set this explicitly.
        force: false,
    }
}

fn list_opts(td: &TempDir) -> ListOpts {
    ListOpts {
        bond_dir: bond_dir_path(td),
    }
}

// ---------------------------------------------------------------------------
// Mock backend.
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LescBehavior {
    /// Resolve immediately with the golden outcome.
    Golden,
    /// Block forever; the caller's `--timeout-secs` must fire.
    HangForever,
}

#[derive(Debug, Clone)]
struct MockConfig {
    supports_lesc: bool,
    candidates: Vec<PairCandidate>,
    lesc_behavior: LescBehavior,
}

impl MockConfig {
    fn golden() -> Self {
        Self {
            supports_lesc: true,
            candidates: vec![PairCandidate {
                name: TEST_PEER_NAME.to_owned(),
                address: TEST_PEER_ADDR.to_owned(),
            }],
            lesc_behavior: LescBehavior::Golden,
        }
    }
}

struct MockPairBackend {
    cfg: Mutex<MockConfig>,
    /// Signaled if `initiate_lesc_with_peer` is ever entered. Useful for the
    /// timeout test to assert the backend was actually reached.
    entered_lesc: Arc<Notify>,
    /// How many times the flow installed an OS numeric-comparison answer
    /// surface (BUG-20261018-0120).
    confirm_installs: Arc<AtomicUsize>,
    /// Which surface it installed, in install order.
    confirm_sources: Arc<Mutex<Vec<ConfirmSource>>>,
    /// Set by `scan_peers` when it ran with zero installs behind it — the
    /// radio was touched before any answer path existed.
    scanned_without_confirm: Arc<AtomicBool>,
}

impl MockPairBackend {
    fn new(cfg: MockConfig) -> Self {
        Self {
            cfg: Mutex::new(cfg),
            entered_lesc: Arc::new(Notify::new()),
            confirm_installs: Arc::new(AtomicUsize::new(0)),
            confirm_sources: Arc::new(Mutex::new(Vec::new())),
            scanned_without_confirm: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Surfaces installed so far, in call order.
    fn sources(&self) -> Vec<ConfirmSource> {
        self.confirm_sources.lock().expect("sources lock").clone()
    }
}

#[async_trait]
impl PairBackend for MockPairBackend {
    async fn adapter_info(&self, adapter_id: Option<&str>) -> Result<AdapterInfo, PairError> {
        let supports_lesc = self.cfg.lock().expect("cfg lock").supports_lesc;
        Ok(AdapterInfo {
            name: adapter_id.unwrap_or(MOCK_DEFAULT_ADAPTER).to_owned(),
            supports_lesc,
        })
    }

    async fn scan_peers(&self) -> Result<Vec<PairCandidate>, PairError> {
        if self.confirm_installs.load(Ordering::SeqCst) == 0 {
            self.scanned_without_confirm.store(true, Ordering::SeqCst);
        }
        Ok(self.cfg.lock().expect("cfg lock").candidates.clone())
    }

    async fn initiate_lesc_with_peer(&self, _peer: &PairCandidate) -> Result<LescOutcome, PairError> {
        self.entered_lesc.notify_one();
        let behavior = self.cfg.lock().expect("cfg lock").lesc_behavior;
        match behavior {
            LescBehavior::Golden => Ok(LescOutcome {
                peer_pubkey: GOLDEN_PUBKEY,
                bond_key: GOLDEN_BOND_KEY,
                numeric_code: GOLDEN_NUMERIC_CODE,
            }),
            LescBehavior::HangForever => {
                // Sleep well past anything the test would set as
                // `--timeout-secs`. The caller's `tokio::time::timeout`
                // wrapper is what should fire here.
                sleep(TokioDuration::from_secs(3600)).await;
                unreachable!("hang-forever future must be canceled by timeout");
            }
        }
    }

    fn install_os_confirm(&self, source: ConfirmSource) {
        self.confirm_installs.fetch_add(1, Ordering::SeqCst);
        self.confirm_sources.lock().expect("sources lock").push(source);
    }
}

// ---------------------------------------------------------------------------
// Tiny stdio fakes.
// ---------------------------------------------------------------------------

async fn drive_pair(opts: &PairOpts, backend: &dyn PairBackend, stdin: &str) -> Result<(PairingPhase, String), PairError> {
    let mut reader = Cursor::new(stdin.as_bytes().to_vec());
    let mut writer: Vec<u8> = Vec::new();
    let phase = run_pair_with_io(opts, backend, &mut reader, &mut writer).await?;
    let out = String::from_utf8_lossy(&writer).into_owned();
    Ok((phase, out))
}

// ---------------------------------------------------------------------------
// TC-01: Golden — pair writes the bond, list shows it.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn pair_golden_flow_writes_bond_and_list_shows_it() {
    let td = temp_bond_dir();
    let backend = MockPairBackend::new(MockConfig::golden());
    let opts = pair_opts(&td, None, TIMEOUT_SECS_LOOSE, true);

    let (phase, out) = drive_pair(&opts, &backend, "").await.expect("golden pair must succeed");

    assert!(matches!(phase, PairingPhase::Bonded { .. }));
    assert!(out.contains("LE Secure Connections: yes"), "adapter banner: {out}");
    assert!(out.contains(&format!("{GOLDEN_NUMERIC_CODE:06}")), "BT numeric code: {out}");
    assert!(out.contains("bonded"), "bonded banner: {out}");

    // Bond file landed and the peer is in it.
    let path = bonds_path(&bond_dir_path(&td));
    let store = BondStore::load(&path).expect("load");
    assert_eq!(store.list().len(), 1);
    let bond = &store.list()[0];
    assert_eq!(bond.name, TEST_PEER_NAME);
    assert_eq!(bond.peer_id, peer_id_from_pubkey(&GOLDEN_PUBKEY));

    // TC-05 piggy-back: `render_list_to` includes the new peer.
    let mut buf: Vec<u8> = Vec::new();
    let mut cur = Cursor::new(&mut buf);
    render_list_to(&mut cur, &store).expect("render");
    let listed = String::from_utf8(buf).expect("utf8");
    assert!(listed.contains(TEST_PEER_NAME), "list output must include peer name: {listed}");
    assert!(listed.contains(&bond.peer_id), "list output must include peer id: {listed}");

    // `run_list` would print the same content; we exercise it indirectly via
    // the library helper above to keep the test in-process.
    let _ = list_opts(&td);
}

// Without `--adapter` the flow asks the backend for BlueZ's default adapter
// instead of assuming `hci0`, which vanishes when the kernel renames it.
#[tokio::test]
async fn pair_without_adapter_flag_uses_backend_default_adapter() {
    let td = temp_bond_dir();
    let backend = MockPairBackend::new(MockConfig::golden());
    let opts = PairOpts {
        adapter: None,
        ..pair_opts(&td, None, TIMEOUT_SECS_LOOSE, true)
    };

    let (phase, out) = drive_pair(&opts, &backend, "").await.expect("default-adapter pair must succeed");

    assert!(matches!(phase, PairingPhase::Bonded { .. }));
    assert!(
        out.contains(&format!("adapter {MOCK_DEFAULT_ADAPTER} ready")),
        "banner must name the resolved default adapter: {out}"
    );
}

// ---------------------------------------------------------------------------
// TC-02: Adapter without LE Secure Connections — refused.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn pair_rejects_when_adapter_lacks_lesc() {
    let td = temp_bond_dir();
    let mut cfg = MockConfig::golden();
    cfg.supports_lesc = false;
    let backend = MockPairBackend::new(cfg);
    let opts = pair_opts(&td, None, TIMEOUT_SECS_LOOSE, false);

    let err = drive_pair(&opts, &backend, "").await.expect_err("must refuse without LESC");
    match err {
        PairError::LescUnsupported { adapter, hint } => {
            assert_eq!(adapter, TEST_ADAPTER);
            assert!(hint.contains("LE Secure Connections"), "hint names the issue: {hint}");
        }
        other => panic!("unexpected error: {other:?}"),
    }
    assert!(!bonds_path(&bond_dir_path(&td)).exists(), "no bond file written");
}

// TC-07: --yes does NOT bypass the LESC safety gate. Same as TC-02 but with
// `--yes` set — DoD: "--yes controls only the operator-facing y/N OOB
// prompt".
#[tokio::test]
async fn pair_rejects_when_adapter_lacks_lesc_even_with_yes() {
    let td = temp_bond_dir();
    let mut cfg = MockConfig::golden();
    cfg.supports_lesc = false;
    let backend = MockPairBackend::new(cfg);
    let opts = pair_opts(&td, None, TIMEOUT_SECS_LOOSE, true);

    let err = drive_pair(&opts, &backend, "")
        .await
        .expect_err("must refuse without LESC even with --yes");
    assert!(matches!(err, PairError::LescUnsupported { .. }));
    assert!(!bonds_path(&bond_dir_path(&td)).exists());
}

// ---------------------------------------------------------------------------
// TC-03: Timeout — state machine transitions to Revoked, no bond on disk.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn pair_timeout_writes_no_bond_to_disk() {
    let td = temp_bond_dir();
    let mut cfg = MockConfig::golden();
    cfg.lesc_behavior = LescBehavior::HangForever;
    let backend = MockPairBackend::new(cfg);
    let opts = pair_opts(&td, None, TIMEOUT_SECS_TIGHT, true);

    let path = bonds_path(&bond_dir_path(&td));
    // Pre-pair snapshot: file does not exist.
    let pre_existed = path.exists();

    let start = std::time::Instant::now();
    let err = drive_pair(&opts, &backend, "")
        .await
        .expect_err("timeout must surface as PairError::Revoked");
    let elapsed = start.elapsed();

    match err {
        PairError::Revoked { reason } => assert_eq!(reason, RevokeReason::Timeout),
        other => panic!("unexpected error: {other:?}"),
    }
    // Timing sanity: the timeout must have actually fired, not returned
    // immediately. Some tolerance for CI noise.
    assert!(
        elapsed >= Duration::from_millis(800),
        "timeout must wait at least most of the deadline, got {elapsed:?}"
    );
    assert!(elapsed < Duration::from_secs(TIMEOUT_SECS_TIGHT) + TIMEOUT_GRACE);

    // Bond file unchanged: still does not exist.
    assert_eq!(path.exists(), pre_existed, "bond file presence unchanged after timeout");
}

// Variant: pre-existing bond file is byte-equal after a timeout.
#[tokio::test]
async fn pair_timeout_leaves_pre_existing_bonds_file_byte_equal() {
    let td = temp_bond_dir();
    // Pre-seed the bonds file with a non-trivial body so the byte-equality
    // assertion has real bytes to compare.
    let path = bonds_path(&bond_dir_path(&td));
    let parent = path.parent().expect("parent");
    fs::create_dir_all(parent).expect("mkdir");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(parent, fs::Permissions::from_mode(0o700)).expect("chmod");
    }
    let seed_body = b"schema_version = 1\n";
    fs::write(&path, seed_body).expect("seed");
    let pre = fs::read(&path).expect("pre");

    let mut cfg = MockConfig::golden();
    cfg.lesc_behavior = LescBehavior::HangForever;
    let backend = MockPairBackend::new(cfg);
    let opts = pair_opts(&td, None, TIMEOUT_SECS_TIGHT, true);

    let _ = drive_pair(&opts, &backend, "").await.expect_err("timeout expected");
    let post = fs::read(&path).expect("post");
    assert_eq!(post, pre, "pre-existing bond file must be byte-equal after timeout");
}

// ---------------------------------------------------------------------------
// TC-04: Operator rejects on Y/N — no bond.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn pair_operator_reject_writes_no_bond() {
    let td = temp_bond_dir();
    let backend = MockPairBackend::new(MockConfig::golden());
    // `yes = false` ⇒ prompt is genuinely interactive; mock stdin supplies "n".
    let opts = pair_opts(&td, None, TIMEOUT_SECS_LOOSE, false);

    let err = drive_pair(&opts, &backend, "n\n").await.expect_err("operator N must abort");
    match err {
        PairError::Revoked { reason } => assert_eq!(reason, RevokeReason::OperatorReject),
        other => panic!("unexpected error: {other:?}"),
    }
    assert!(!bonds_path(&bond_dir_path(&td)).exists(), "no bond file written on N");
}

// ---------------------------------------------------------------------------
// TC-06: ambiguous --peer with --yes — AmbiguousPeer error.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn pair_ambiguous_peer_with_yes_errors_with_match_list() {
    let td = temp_bond_dir();
    let mut cfg = MockConfig::golden();
    cfg.candidates = vec![
        PairCandidate {
            name: TEST_PEER_NAME.to_owned(),
            address: TEST_PEER_ADDR.to_owned(),
        },
        PairCandidate {
            name: TEST_PEER_NAME_SPARE.to_owned(),
            address: TEST_PEER_ADDR_SPARE.to_owned(),
        },
    ];
    let backend = MockPairBackend::new(cfg);
    let opts = pair_opts(&td, Some("alex-pixel"), TIMEOUT_SECS_LOOSE, true);

    let err = drive_pair(&opts, &backend, "").await.expect_err("ambiguous must error");
    match err {
        PairError::AmbiguousPeer { matches } => {
            assert_eq!(matches.len(), 2);
            assert!(matches.iter().any(|m| m == TEST_PEER_NAME));
            assert!(matches.iter().any(|m| m == TEST_PEER_NAME_SPARE));
        }
        other => panic!("unexpected error: {other:?}"),
    }
    assert!(!bonds_path(&bond_dir_path(&td)).exists());
}

// ---------------------------------------------------------------------------
// TC-05 (extra angle): empty `syauth list` prints the documented hint.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn list_on_empty_store_prints_documented_hint() {
    let td = temp_bond_dir();
    let path = bonds_path(&bond_dir_path(&td));
    assert!(!path.exists(), "tempdir starts empty");

    // Library-level render so we exercise the same code path the binary
    // would call after `BondStore::load(path)` succeeds with zero bonds.
    let store = BondStore::load(&path).expect("empty load");
    let mut buf: Vec<u8> = Vec::new();
    let mut cur = Cursor::new(&mut buf);
    render_list_to(&mut cur, &store).expect("render");
    let s = String::from_utf8(buf).expect("utf8");
    assert!(s.contains("no bonds"), "hint must contain 'no bonds': {s}");
    // Path on disk is still untouched.
    assert!(!path.exists());

    // Smoke: ListOpts construct cleanly.
    let _ = list_opts(&td);
}

// ---------------------------------------------------------------------------
// Compile-time guard: the bond_dir / adapter / peer-filter / timeout / --yes
// flag plumbing is intact. Tests above exercise behavior; this is a sanity
// scan that prevents a future refactor from silently dropping a field.
// ---------------------------------------------------------------------------

#[test]
fn pair_opts_round_trip_via_struct_default_paths() {
    let td = temp_bond_dir();
    let opts = pair_opts(&td, Some(TEST_PEER_NAME), TIMEOUT_SECS_LOOSE, true);
    let path: &Path = &opts.bond_dir;
    assert!(path.starts_with(td.path()));
    assert_eq!(opts.adapter.as_deref(), Some(TEST_ADAPTER));
    assert_eq!(opts.timeout_secs, TIMEOUT_SECS_LOOSE);
    assert!(opts.yes);
    assert_eq!(opts.peer.as_deref(), Some(TEST_PEER_NAME));
}

// ---------------------------------------------------------------------------
// TC-08..10 (BUG-20261018-0120): the pair flow must install the surface that
// answers BlueZ's LESC numeric comparison, and it must do so before it
// touches the radio. The agent's no-handler fallback is a silent reject, so
// a missing install looks to the operator like "the phone refuses to pair".
// ---------------------------------------------------------------------------

#[tokio::test]
async fn pair_flow_installs_os_confirm_source_before_touching_the_radio() {
    let td = temp_bond_dir();
    let backend = MockPairBackend::new(MockConfig::golden());
    let opts = pair_opts(&td, None, TIMEOUT_SECS_LOOSE, false);

    let _ = drive_pair(&opts, &backend, "y\n").await.expect("pair must succeed");

    assert_eq!(
        backend.sources(),
        vec![ConfirmSource::Stdio],
        "default flags must answer the numeric comparison on the operator's terminal"
    );
    assert!(
        !backend.scanned_without_confirm.load(Ordering::SeqCst),
        "scan_peers ran before any OS answer surface existed"
    );
}

#[tokio::test]
async fn yes_flag_installs_auto_accept_os_confirm_source() {
    let td = temp_bond_dir();
    let backend = MockPairBackend::new(MockConfig::golden());
    let opts = pair_opts(&td, None, TIMEOUT_SECS_LOOSE, true);

    let _ = drive_pair(&opts, &backend, "").await.expect("pair must succeed");

    assert_eq!(
        backend.sources(),
        vec![ConfirmSource::AutoAccept],
        "`--yes` must answer the numeric comparison without waiting on a keystroke"
    );
}

#[tokio::test]
async fn waybar_flag_installs_waybar_os_confirm_source() {
    let td = temp_bond_dir();
    let backend = MockPairBackend::new(MockConfig::golden());
    let mut opts = pair_opts(&td, None, TIMEOUT_SECS_LOOSE, false);
    opts.waybar = true;

    let _ = drive_pair(&opts, &backend, "y\n").await.expect("pair must succeed");

    assert_eq!(
        backend.sources(),
        vec![ConfirmSource::Waybar],
        "`--waybar` must answer the numeric comparison through the bar applet"
    );
}

// ---------------------------------------------------------------------------
// TC-11 (BUG-20261018-0120): the production entry point feeds the flow's
// prompt from the shared operator-keystroke queue instead of holding
// `io::stdin()` for the whole run. This test pins that the queue satisfies
// the flow's prompt contract — a keystroke delivered from another thread
// while the flow is awaiting must resolve the OOB prompt.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn pair_flow_prompt_is_served_by_the_operator_line_queue() {
    let td = temp_bond_dir();
    let backend = MockPairBackend::new(MockConfig::golden());
    let opts = pair_opts(&td, None, TIMEOUT_SECS_LOOSE, false);
    let lines = backend.operator_lines();
    let operator = lines.clone();
    tokio::task::spawn_blocking(move || {
        std::thread::sleep(Duration::from_millis(OPERATOR_LINE_DELAY_MS));
        operator.push("y");
    });

    let mut reader = std::io::BufReader::new(lines.reader());
    let mut writer: Vec<u8> = Vec::new();
    let phase = run_pair_with_io(&opts, &backend, &mut reader, &mut writer)
        .await
        .expect("a keystroke delivered mid-run must resolve the prompt");

    assert!(matches!(phase, PairingPhase::Bonded { .. }));
    let out = String::from_utf8_lossy(&writer).into_owned();
    assert!(out.contains("bonded"), "bonded banner must land: {out}");
}
