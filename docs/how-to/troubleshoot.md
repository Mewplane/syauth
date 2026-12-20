# Troubleshoot an approval

Start with the failing boundary: PAM request, daemon, BLE subscription, phone approval, or signature verification. Keep an existing administrator session open while investigating authentication problems.

## Collect the desktop state

```sh
syauth doctor
syauth list
syauth status --json
systemctl --user status syauth-presenced --no-pager
journalctl --user -u syauth-presenced -n 80 --no-pager
```

Run these in the desktop user's session. A root or SSH session can resolve a different runtime directory and socket. Logs may contain peer identifiers and challenge nonces; review them before sharing. Never share bond-key files.

## No phone request appears after sudo

Expire the sudo authorization cache with `sudo -k`, then try `sudo -v`. Check that the service file actually includes `pam_syauth.so`, that the module is in the distribution's module directory, and that the daemon socket exists at the configured path.

If the caller cannot resolve the desktop user's runtime directory, use an explicit `socket=/run/user/<desktop-uid>/syauth/auth.sock` PAM argument after checking the actual UID and path. Do not change directory permissions to make an incorrect socket path accessible.

## The phone is paired but sudo never asks it

PAM contacts the phone only if `/etc/syauth/trusted/<user>` lists it. Without an entry, PAM logs `reason=untrusted-phone` and falls through to the next method, and `syauth doctor` prints an `untrusted_phone_<peer_id>` line. Phones paired before PAM started checking the trust file have no entry. Pair the phone again:

```sh
syauth pair --force
```

Pairing hands the key negotiated with the phone to `sudo syauth trust`. `sudo syauth trust --id <peer_id>` also adds an entry, but it copies the key from `/var/lib/syauth/bonds.toml`, which your account can write. Use it only if nothing else could have changed that file since you paired.

If a long command makes PAM log `reason=context-too-long`, it fell back because the phone could not show the whole command. A `trust_store=error` line from `syauth doctor` or `reason=trust-store-error` in the journal means PAM rejected the trust file; `syauth doctor` prints the reason.

- If it names a line, that line is not `<64 hex digits> <name>`. Fix or delete the line with `sudoedit /etc/syauth/trusted/$USER`.
- If it says a path must be owned by uid 0 and not be writable by group or others, someone other than root could have changed any trust file in that directory, including other users' files, and added keys. Fixing the ownership would keep such keys. Move the whole tree out of `/etc` in one step, then enroll each phone again with `syauth pair --force`:

    ```sh
    sudo mv /etc/syauth /root/syauth-untrusted
    syauth pair --force
    ```

    While the tree is missing, PAM trusts no phone and falls back for every user. Re-pairing creates a fresh root-owned tree and passes the key negotiated with the phone to `sudo syauth trust`. Don't use `sudo syauth trust --id` here: it copies the key from `/var/lib/syauth/bonds.toml`, which your account can write and which may have been changed too. Every other user with a phone pairs it again the same way. Delete `/root/syauth-untrusted` afterwards.

## The phone is bonded but does not receive requests

An active bond and `STATE_CONNECTED` are not sufficient. Notification setup must complete:

```sh
adb logcat -s syauth.bg.persistent
```

Look for `descriptor write status=0` for CCCD UUID `00002902-0000-1000-8000-00805f9b34fb` on Android and `phone subscribed` on the desktop. The daemon's `last_connect_ms_ago` is based on challenge activity and does not prove that CCCD is ready.

Check Android notification permission, companion association, battery-optimization exclusion, Bluetooth state, and manufacturer background restrictions. The home screen warns while battery optimization applies to syauth; tap **Allow background use** to turn it off. Allow the stored client to reconnect after a radio cycle. A temporary disconnect should not require new pairing.

The current desktop keeps its GATT application registered when a notification session closes; `notification session closed; awaiting re-subscribe` is the expected recovery message. A build that repeatedly logs `rebuilding GATT application` is using the older recovery path. Update both sides before comparing behavior.

## Pairing reports a missing adapter

`syauth pair` and `syauth status` use BlueZ's default adapter unless you pass `--adapter`. The kernel can rename a controller after a reset or suspend, for example from `hci0` to `hci1`. An explicit `--adapter` that names the old controller then fails:

```text
error: bluetooth adapter 'hci0' not found; available adapters: hci1; omit --adapter to use BlueZ's default
```

Drop the option, or pass one of the listed names. `ls /sys/class/bluetooth` and `busctl tree org.bluez` show the current names.

`no bluetooth adapter found` means BlueZ has no adapter at all. Check that `bluetooth.service` is running and that `rfkill list` shows the controller as unblocked.

## The device picker stays empty

Android's companion-device picker finds the desktop only while Location is on. The scan starts, but returns nothing with Location off. Turn Location on, keep the desktop pairing window open, and tap **Pair with computer** again. The app warns about this before it opens the picker. You can turn Location off after pairing.

## Pairing fails while reading the host key

If Android reports `host-pubkey read failed status=1`, check that it is running the current companion. The exchange reads the host key **before** sending the phone key; sending the phone key allows the desktop to replace the transient pair service. Reusing those handles afterward can fail. Both pairing and persistent connections explicitly request LE transport; enabling a Bluetooth audio profile is not required.

If codes differ, cancel. If a picker shows stale entries, inspect the phone's companion-device associations before removing any, then retry with the desktop pairing window open.

## Re-pairing fails after removing the phone

`bluetoothctl remove <phone>` can leave the phone's old identity resolving key (IRK) in BlueZ's storage. The controller then still resolves the phone's private address to its old identity, which `btmon` shows as `Resolved Public` with the old address. Every new pairing fails right after the phone accepts it, with `SMP_DHKEY_CHK_FAIL` in the phone's log.

Remove the stale pairing on both sides:

1. On the phone, open Bluetooth settings and forget the computer.
2. On the computer, find the adapter address and the phone's identity address:

    ```sh
    bluetoothctl list
    bluetoothctl devices
    ```

3. With BlueZ stopped, delete only that phone's stored pairing and cache entry, then start BlueZ again:

    ```sh
    sudo systemctl stop bluetooth
    sudo rm -r /var/lib/bluetooth/<adapter-address>/<phone-address>
    sudo rm -f /var/lib/bluetooth/<adapter-address>/cache/<phone-address>
    sudo systemctl start bluetooth
    ```

4. Pair again with `syauth pair`.

Leave the other entries under `/var/lib/bluetooth` alone. They hold the pairings of your other Bluetooth devices.

## The biometric prompt fails

The active approval path requires `BIOMETRIC_STRONG`, with no device-PIN fallback. Confirm Android API 33 or later, a supported Ed25519 Keystore, and an enrolled strong biometric. Re-enrollment or changes to secure device settings can invalidate a key; re-pair if the stored alias no longer works. Restoring the app's data from a backup restores the bond file but not its Keystore key. The home screen warns when the key is gone. Pair again, then [revoke](pair-and-revoke.md) the old bond on the computer.

StrongBox support for Ed25519 varies. The app retries using Android Keystore without StrongBox when that request is unsupported. This does not make every Android device compatible.

## Approval expires or fails verification

The current response budget is eight seconds. Approve a request you initiated while it is active. A desktop timeout does not send authenticated cancellation to dismiss the phone's screen; a lingering prompt can be stale. Initiate a new request and dismiss the old screen rather than repeatedly approving it.

`bad-signature` or `replay` cannot grant access through syauth. PAM also reports `bad-signature` when the daemon answers `ok` without a signature that verifies over PAM's own request, for example when a daemon from an older release is still running after an upgrade; restart it with `systemctl --user restart syauth-presenced`. A phone-side Cancel currently sends 64 zero bytes, which the daemon classifies as `bad-signature`. The caller's PAM policy determines whether another module can authenticate afterward; consult [the result table](../reference/protocol.md#results-returned-to-pam).

## The phone's key changed

The phone signs approvals with a key in Android Keystore. Keystore keys are not part of app backups. Restoring the app's data from a backup brings back the pairing but not the key, and changing the phone's biometrics can invalidate the key. Every approval then fails with `bad-signature`.

After three `bad-signature` results in a row with no verified approval in between, `syauth status` prints a warning naming the phone, and `syauth doctor` prints a `phone_key_changed_<peer_id>` line and reports `doctor=warn`. Declining three requests in a row on the phone triggers the same warning, because a Cancel also arrives as `bad-signature`. The count starts again when the daemon restarts.

To recover, revoke the old bond and pair again:

```sh
syauth list
syauth revoke --id <peer_id> --reason "phone key lost"
syauth pair
```

Copying key material between phones is not supported.

## Undo a PAM installation

From the administrator session you retained:

```sh
sudo syauth uninstall-pam --service sudo
```

Use the actual service name. This restores its `.bak` snapshot, including the snapshot's older contents. Restore any intentional later edits separately.

## Report a reproducible problem

Include the CLI and APK versions, distribution, BlueZ version, phone model and Android version, the action that triggered the problem, and sanitized logs from both sides. Distinguish a radio-off/on test from physical range loss or Doze: success in one does not establish recovery in the others.

The [repository Bluetooth guide](https://github.com/Mewplane/syauth/blob/master/docs/bluetooth.md) includes the emulator harness and its qualifications. Arch Linux KDE users can also consult the optional [package update checker](https://github.com/Mewplane/syauth/blob/master/docs/arch-update-check.md).

<!-- Structure: Diátaxis troubleshooting how-to; original prose for syauth. -->

## Controller reset leaves authentication unavailable

Check `syauth status --json` and the service journal. `daemon.state: up` means
that RPC works. `daemon.transport_ready: true` means the last transport check
found a powered controller and, while a phone is bonded, an active
advertisement. With no active bond the daemon advertises nothing and only needs
a powered controller. Neither confirms that the phone is nearby.

The daemon checks transport every two seconds. Controller removal, missing
advertising, and advertisement update failures cause a failure exit. The managed
service retries every two seconds, rebuilding GATT and advertising on the
available default controller. Existing bonds stay on disk. An absent controller
does not exhaust the service restart limit.

An unanswered phone approval does not trigger transport recovery. Bring the phone
back and retry authentication. Each successful request still needs phone approval.
