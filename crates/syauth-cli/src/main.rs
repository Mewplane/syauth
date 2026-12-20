//! `syauth` — top-level CLI dispatcher.
//!
//! Roadmap items S-011 (`pair`, `list`), S-012 (`revoke`, `status`),
//! S-013 (`install-pam`, `uninstall-pam`).
//! This binary delegates all subcommand logic to `syauth_cli::*` library
//! modules so tests and future callers can drive them in-process.
//!
//! Journeys:
//! - specs/journeys/JOURNEY-S-011-pairing-desktop.md
//! - specs/journeys/JOURNEY-S-012-day2-cli.md
//! - specs/journeys/JOURNEY-S-013-pam-install-helper.md

use std::{
    io::{self, Write as _},
    process::ExitCode,
};

use anyhow::Result;
use clap::{Parser, Subcommand};
use syauth_cli::{
    doctor::{DoctorOpts, run_doctor},
    install_pam::{self, InstallOpts, InstallOutcome},
    install_presenced::{self, InstallPresencedOpts, InstallPresencedOutcome},
    list::run_list,
    pair::{ListOpts, PairOpts, PairingPhase, run_pair},
    pair_backend::BluerPairBackend,
    revoke::{RevokeOpts, run_revoke},
    status::{StatusOpts, run_status},
    trust::{TrustOpts, UntrustOpts, desktop_user, run_privileged, run_trust, run_untrust},
    uninstall_pam::{self, UninstallOpts, UninstallOutcome},
};
use syauth_core::SigningKey;

#[derive(Debug, Parser)]
#[command(
    name = "syauth",
    version,
    about = "Phone-as-key unlock for Linux PAM",
    long_about = None,
)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

/// Length of the Ed25519 secret seed behind the per-invocation host pair
/// key (`syauth_core::SigningKey::from_bytes`).
const SIGNING_KEY_SECRET_BYTES: usize = 32;

#[derive(Debug, Subcommand)]
enum Cmd {
    /// Pair a phone with this desktop. Runs LE Secure Connections numeric
    /// comparison followed by the app-level OOB confirmation, writes the
    /// bond on `[y/N]` = Y, then runs `sudo syauth trust` for it.
    Pair(PairOpts),
    /// Print the bonds file as TSV: id\tname\tstatus\tcreated_at.
    List(ListOpts),
    /// Mark a bond as revoked (idempotent). The bond record itself is
    /// preserved so the audit trail survives; the PAM module refuses
    /// unlock attempts from revoked peers.
    Revoke(RevokeOpts),
    /// Allow PAM to accept a bonded phone's signatures for a user. Writes
    /// the root-owned `/etc/syauth/trusted/<user>`; run with sudo.
    Trust(TrustOpts),
    /// Remove a phone from a user's root-owned trust file; run with sudo.
    Untrust(UntrustOpts),
    /// Print adapter state, advertising state, bond count, and the most
    /// recent unlock outcome. Read-only — never writes to the host.
    Status(StatusOpts),
    /// Wire `pam_syauth.so` into a PAM service file, atomically and with a
    /// `.bak` snapshot of the original.
    InstallPam(InstallOpts),
    /// Restore a PAM service file from its `.bak` and remove the bak.
    UninstallPam(UninstallOpts),
    /// Install the `syauth-presenced` systemd user unit and (live mode)
    /// reload + enable + start it.
    InstallPresenced(InstallPresencedOpts),
    /// Inspect the unlock chain: daemon liveness, bonds file, keys file
    /// modes, BlueZ adapter, systemd user unit state, audit-log tail,
    /// and the `XDG_RUNTIME_DIR` SSH-session caveat. Emits one
    /// greppable `key=value` line per probe plus a final
    /// `doctor=ok|warn|fail` summary. `--json` emits the same data as
    /// a typed JSON object for tooling.
    Doctor(DoctorOpts),
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let runtime = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
        Ok(rt) => rt,
        Err(err) => {
            let mut stderr = io::stderr().lock();
            let _ = writeln!(stderr, "error: failed to start tokio runtime: {err}");
            return ExitCode::FAILURE;
        }
    };
    let res = runtime.block_on(async { dispatch(cli).await });
    match res {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            let mut stderr = io::stderr().lock();
            let _ = writeln!(stderr, "error: {err}");
            let mut src = err.source();
            while let Some(s) = src {
                let _ = writeln!(stderr, "  caused by: {s}");
                src = s.source();
            }
            ExitCode::FAILURE
        }
    }
}

async fn dispatch(cli: Cli) -> Result<()> {
    match cli.cmd {
        Cmd::Pair(opts) => run_pair_cli(&opts).await,
        Cmd::List(opts) => run_list_cli(&opts),
        Cmd::Revoke(opts) => run_revoke_cli(&opts),
        Cmd::Status(opts) => run_status_cli(&opts).await,
        Cmd::Trust(opts) => Ok(run_trust(&opts, &mut io::stdout().lock())?),
        Cmd::Untrust(opts) => Ok(run_untrust(&opts, &mut io::stdout().lock())?),
        Cmd::InstallPam(opts) => run_install(&opts),
        Cmd::UninstallPam(opts) => run_uninstall(&opts),
        Cmd::InstallPresenced(opts) => run_install_presenced(&opts),
        Cmd::Doctor(opts) => run_doctor_cli(&opts).await,
    }
}

/// Drive the pair flow against the real adapter.
///
/// The host's pair-time key is generated per invocation and never
/// persisted: the phone uses it only as HKDF input, and the derived
/// `bond_key` is committed to disk once at pair time. `syauth pair` is
/// the only pairing path; `syauth-presenced` serves bonded phones only.
async fn run_pair_cli(opts: &PairOpts) -> Result<()> {
    let mut secret = [0u8; SIGNING_KEY_SECRET_BYTES];
    rand::RngCore::fill_bytes(&mut rand::rngs::OsRng, &mut secret);
    let signing_key = SigningKey::from_bytes(&secret);
    let backend = BluerPairBackend::new(opts.adapter.as_deref(), &signing_key);
    // `run_pair` stops its stdin reader before it returns, so `sudo` below
    // reads the password itself.
    if let PairingPhase::Bonded { peer_id, pubkey } = run_pair(opts, &backend).await? {
        let bond_dir = opts.bond_dir.to_string_lossy();
        let pubkey: String = pubkey.iter().map(|b| format!("{b:02x}")).collect();
        println!("authorizing the phone for PAM; sudo may ask for your password");
        if !run_privileged(&["trust", "--id", &peer_id, "--pubkey", &pubkey, "--bond-dir", &bond_dir]) {
            eprintln!("warning: phone {peer_id} is paired but PAM does not trust it yet; pair again with `syauth pair --force`");
        }
    }
    Ok(())
}

async fn run_doctor_cli(opts: &DoctorOpts) -> Result<()> {
    run_doctor(opts).await.map_err(Into::into)
}

/// Whether the invoking user's root-owned trust file may list `peer_id`. The
/// file is normally world-readable, so this usually needs no privileges.
fn may_be_trusted(peer_id: &str) -> bool {
    let Some(user) = desktop_user() else {
        return true;
    };
    // Only a readable file without the key proves PAM won't accept it.
    syauth_core::load_trusted(std::path::Path::new(syauth_core::DEFAULT_TRUST_DIR), &user, 0)
        .map_or(true, |keys| keys.iter().any(|k| k.peer_id() == peer_id))
}

fn run_revoke_cli(opts: &RevokeOpts) -> Result<()> {
    run_revoke(opts)?;
    if may_be_trusted(&opts.id) && !run_privileged(&["untrust", "--id", &opts.id]) {
        anyhow::bail!(
            "the bond is revoked, but PAM still trusts the phone; run `sudo syauth untrust --id {}`",
            opts.id
        );
    }
    Ok(())
}

async fn run_status_cli(opts: &StatusOpts) -> Result<()> {
    run_status(opts).await.map_err(Into::into)
}

fn run_list_cli(opts: &ListOpts) -> Result<()> {
    run_list(opts).map_err(Into::into)
}

fn run_install(opts: &InstallOpts) -> Result<()> {
    let outcome = install_pam::install(opts)?;
    let mut stdout = io::stdout().lock();
    match outcome {
        InstallOutcome::AlreadyInstalled { path } => {
            writeln!(stdout, "syauth line already present in {}; no changes", path.display())?;
        }
        InstallOutcome::Installed { service, backup } => {
            writeln!(
                stdout,
                "wrote backup to {}; inserted syauth at top of auth block in {}",
                backup.display(),
                service.display()
            )?;
        }
    }
    if opts.with_presenced {
        let presenced_opts = InstallPresencedOpts {
            from: opts.presenced_from.clone(),
            unit_dir: opts.presenced_unit_dir.clone(),
            dry_run: opts.presenced_dry_run,
        };
        let presenced_outcome = install_presenced::install_presenced(&presenced_opts, &mut stdout)?;
        report_install_presenced(&mut stdout, &presenced_outcome)?;
    }
    Ok(())
}

fn run_install_presenced(opts: &InstallPresencedOpts) -> Result<()> {
    let mut stdout = io::stdout().lock();
    let outcome = install_presenced::install_presenced(opts, &mut stdout)?;
    report_install_presenced(&mut stdout, &outcome)?;
    Ok(())
}

fn report_install_presenced(stdout: &mut io::StdoutLock<'_>, outcome: &InstallPresencedOutcome) -> Result<()> {
    match outcome {
        InstallPresencedOutcome::Installed { unit_path, binary_path } => {
            writeln!(
                stdout,
                "installed syauth-presenced: wrote unit {}, copied binary to {}",
                unit_path.display(),
                binary_path.display()
            )?;
        }
        InstallPresencedOutcome::DryRun { unit_path, source_binary } => {
            writeln!(
                stdout,
                "dry-run: wrote unit {} pointing at {}",
                unit_path.display(),
                source_binary.display()
            )?;
        }
    }
    Ok(())
}

fn run_uninstall(opts: &UninstallOpts) -> Result<()> {
    let outcome = uninstall_pam::uninstall(opts)?;
    match outcome {
        UninstallOutcome::NotInstalled { path } => {
            let mut stderr = io::stderr().lock();
            writeln!(stderr, "warning: no syauth line found in {}; nothing to uninstall", path.display())?;
        }
        UninstallOutcome::Restored { service, backup } => {
            let mut stdout = io::stdout().lock();
            writeln!(stdout, "restored {} from backup; removed {}", service.display(), backup.display())?;
        }
    }
    Ok(())
}
