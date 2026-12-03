# Security boundaries

syauth requires active phone approval and a fresh strong biometric for signing. That limits what a nearby device or a stolen unlocked phone can do without your cooperation. It does not prove physical distance or eliminate risks in the surrounding PAM policy.

This page describes source revision `648375e`. The original design specification and some repository guides describe stronger properties than the active path implements. Treat the following distinctions as implementation facts, not changes to the approved specification.

## What verifies an unlock

The PAM module verifies the phone's Ed25519 signature itself. It generates a random nonce for every request, describes the request in the challenge payload, and grants access only if the returned signature covers exactly that nonce and payload. It checks the signature against a public key from `/etc/syauth/trusted/<user>`, a file that only root can write. PAM refuses to read the file if it, `/etc/syauth/trusted`, or `/etc/syauth` is owned by another account or writable by group or others.

The daemon, its socket, and the bond store under `/var/lib/syauth` belong to the desktop user. Malware running as that user could replace any of them. With the checks above, such malware can block phone authentication but cannot complete it. A fake daemon that answers `ok` gets `bad-signature`, and a public key added to `bonds.toml` is ignored because PAM never reads keys from there. Adding a phone to the trust file requires root. `syauth pair` runs `sudo syauth trust` for you.

The payload names the PAM service, user, terminal, and command line of the requesting process, for example `sudo pacman -Syu`. The phone shows it on the approval screen and in the biometric prompt before signing. If malware starts its own `sudo`, the prompt shows that command, and you can decline it. The daemon cannot show you one request and get another signed, because PAM verifies the signature over the payload it created. PAM never shortens the request. If it does not fit in 200 bytes, PAM skips the phone and falls back to the password. The prompt requires a tap after face authentication, so a glance cannot approve a request you have not read.

sudo caches a successful authentication per terminal for its timestamp timeout, 5 minutes by default. Later `sudo` commands in that terminal run without reaching PAM or the phone, just as they would after a password. Run `sudo -k` to end the cached session, or set `timestamp_timeout=0` in sudoers to authenticate every command.

The daemon also verifies the signature and keeps a per-peer cache of the last 64 accepted nonces. Those checks support diagnostics and status reporting. Access control does not depend on them.

The phone requests a Keystore signing key with per-use strong biometric authentication and asks BiometricPrompt to authorize the signing operation. The active prompt has no PIN or device-credential fallback. StrongBox is requested; unsupported StrongBox configurations fall back to Android Keystore without that requirement. The actual device's key backing must not be inferred from the request alone.

## Implementation and design

| Boundary | Active implementation | Consequence |
| --- | --- | --- |
| Bond exchange, SPEC D4 | HKDF-SHA256 over the exchanged host and phone **public keys** | Public inputs do not establish a confidential shared secret; do not claim the specified X25519 + ML-KEM exchange |
| Message protection, SPEC D4 | Challenge body plus a truncated keyed-BLAKE3 tag; no application ChaCha20-Poly1305 on this path | Do not claim application AEAD; link protection and identity pinning remain distinct concerns |
| Incoming challenge | MainActivity and companion-service callbacks remove the trailing tag and launch approval without calling the core MAC verifier | The core verification helper does not establish that incoming prompts are authenticated in the active path; PAM's signature check over its own request does not depend on it |
| Desktop storage, SPEC D6 | Application bond material is read from `/var/lib/syauth/keys/<peer_id>.bin` | File permissions matter; this daemon path does not use the specified kernel-keyring/libsecret storage |
| Android storage | Private Ed25519 key behind a Keystore alias; application bond material in app-private storage | Keystore protection of the signing key does not automatically protect every stored field in the same way |
| PAM policy, SPEC D7 | Installer defaults to `sufficient`; specification says `required` | Full-stack authentication and fallback differ; an administrator must review the selected policy |
| Local RPC | PAM verifies the signature over its own nonce and payload against the root-owned trust file | A compromised daemon or socket can deny or delay authentication, not grant it |
| Socket peer check | Socket mode `0600` inside the user's runtime directory; unexpected peer credentials are warned about but accepted | The socket protects availability, not authentication |
| Expiry and cancellation | Desktop deadline without authenticated phone cancellation | A stale prompt may remain after the caller has stopped waiting |

These are existing mismatches and limitations; the documentation work does not approve a SPEC deviation or change any production behavior. The historical [known-gaps ledger](https://github.com/Mewplane/syauth/blob/master/docs/known-gaps.md) and [design specification](https://github.com/Mewplane/syauth/blob/master/specs/syauth/SPEC.md) provide design context, not proof that every property is present in the runtime path.

## Relay and unwanted approval

A BLE connection and an RSSI reading are not distance proofs. An attacker can attempt to relay traffic or provoke an approval while you are elsewhere. A relay cannot create your phone's signature by itself, but an unexpected request that you approve can still authorize authentication. Approve only a request you initiated, after checking the computer name, service, terminal, and command in the prompt. For services such as a screen locker, the command is the program that asked PAM, not an action inside it.

Pairing's Bluetooth numeric comparison and separate application-code comparison require your attention. Do not accept mismatched codes or use noninteractive confirmation as a normal setup shortcut. The application code is derived from the exchanged public keys; it does not repair every possible failure of the Bluetooth link or local endpoints.

## Local compromise and availability

A process running as your desktop user cannot grant itself phone authentication, but it can still trick you. It can start a request and hope you approve it without reading the prompt. With password authentication it could also wrap `sudo` in your shell and record the password you type. Neither phone nor password authentication protects an account that malware already controls. A compromised root account can change PAM, its libraries, and the trust file.

Radio loss, a depleted phone battery, missing permissions, background restrictions, and daemon failure can prevent phone authentication. Whether the user can then authenticate another way depends on the service's complete PAM stack. A phone-side denial returns an error through syauth; with a `sufficient` control flag, other methods can still run. See [PAM policy](../reference/configuration.md#pam-policy).

## Storage and diagnostics

Keep desktop key files private and do not copy them into logs or issue reports. The current daemon audit records include peer identifiers and nonce values; review logs before sharing them. A rotating advertised UUID does not hide all Bluetooth metadata, and anyone with its derivation inputs can calculate it.

If you lose a phone, [revoke its application bond](../how-to/pair-and-revoke.md#revoke-a-phone) and remove the OS association when possible. Revoked records are retained for history and excluded from active daemon peers.

Source: [public-input bond derivation](https://github.com/Mewplane/syauth/blob/648375e/crates/syauth-core/src/bond.rs), [challenge verification](https://github.com/Mewplane/syauth/blob/648375e/crates/syauth-presenced/src/orchestrator.rs), [socket admission](https://github.com/Mewplane/syauth/blob/648375e/crates/syauth-presenced/src/server.rs), [PAM handler](https://github.com/Mewplane/syauth/blob/648375e/crates/syauth-pam/src/auth.rs), [Android challenge callback](https://github.com/Mewplane/syauth/blob/648375e/syauth-android/app/src/main/kotlin/com/sy/syauth/android/bg/SyauthCompanionService.kt).

<!-- Structure: Diátaxis explanation; original prose for syauth. -->
