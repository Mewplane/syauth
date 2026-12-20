# Pair or revoke a phone

Pairing records the phone's public signing key and the application bond material, then adds the key to the root-owned trust file PAM reads. A Bluetooth system bond alone does not authorize syauth unlocks.

## Pair a phone

You need the [installed daemon and companion app](install.md), Bluetooth enabled on both devices, and permission to write the desktop bond store. Use your desktop account's terminal so the CLI can reach its daemon socket.

`syauth pair` is the only way to pair. It makes the adapter pairable, answers the Bluetooth pairing request, advertises the pairing service, and asks you to confirm both codes. The presence daemon never pairs: it registers no Bluetooth agent, leaves the adapter's pairable and discoverable settings alone, and advertises only phones that are already bonded. It can keep running while you pair, and it picks up the new bond once `syauth pair` writes it. Starting pairing from the phone alone does not work. If `syauth pair` cannot register its advertisement because the controller has no free advertising instance, stop the daemon with `systemctl --user stop syauth-presenced` while pairing and start it again afterwards.

1. Start the desktop pairing window:

    ```sh
    syauth pair
    ```

    This uses BlueZ's default adapter. To choose one of several controllers, pass its name, for example `--adapter hci1`.

2. On Android, turn on Location, choose **Pair with computer**, and select the intended desktop in the system device picker. The picker finds nothing while Location is off, so the app asks you to turn it on first. You can turn Location off again after pairing. Unlocking works without it.
3. Compare the **six-digit Bluetooth code** on both devices. Confirm on both. In terminal mode, type `y` and press Enter at the desktop prompt. If the codes differ, cancel.
4. Compare the **four-word application code** displayed by syauth on both devices. This is a separate confirmation. Accept it only if it matches.
5. Enter your password when `sudo` asks. The CLI runs `sudo syauth trust` to add the phone to `/etc/syauth/trusted/$USER`. PAM accepts signatures only from phones in that file, because the bond store under `/var/lib/syauth` is writable by your account and by anything running as you.
6. Finish the companion-device and background setup prompts, then return to the home screen.

Verify the result:

```sh
syauth list
syauth status --json
```

The desktop should contain an active bond, and `syauth doctor` should not print an `untrusted_phone_` line. If `sudo` failed during pairing, run `syauth pair --force` again. `sudo syauth trust --id <peer_id>` also works right after pairing, but it copies the key from the bond store your account can write.

For connection readiness, look for the phone's successful notification descriptor write and the desktop's `phone subscribed` log; a bond record by itself does not establish a live connection.

If your desktop uses the sy Waybar applet, `syauth pair --waybar` moves the Bluetooth numeric-confirmation decision to the bar. The four-word confirmation still belongs to the application pairing flow. Avoid `--yes` for interactive pairing because it skips confirmation prompts.

## Re-pair an existing record

If the CLI reports that the phone is already bonded, decide whether to retain or replace that record. `syauth pair --force` permits replacing the desktop application record for that peer; it does not clear the OS Bluetooth bond. Re-pair after a phone reset or lost Keystore key, rather than copying private key material between phones.

If every pairing fails right after the phone accepts it, BlueZ may still hold the phone's old key; see [re-pairing fails after removing the phone](troubleshoot.md#re-pairing-fails-after-removing-the-phone).

Returning into Bluetooth range normally uses the existing bond. Do not re-pair to repair a temporary disconnect; follow [connection troubleshooting](troubleshoot.md#the-phone-is-bonded-but-does-not-receive-requests).

## Revoke a phone

Find the peer ID, then revoke the application bond:

```sh
syauth list
syauth revoke --id <peer_id> --reason "phone replaced"
```

Replace `<peer_id>` with the ID printed by `list`. If the phone is in your trust file, `revoke` also runs `sudo syauth untrust --id <peer_id>`, and it fails if PAM may still trust the phone. Revocation is idempotent and retains the record for history. Check that `list` reports it as revoked and `status --json` no longer lists it as an active daemon peer after reload.

Remove the companion association and Bluetooth system bond on the phone if you are retiring it. Those OS records are distinct from the application bond. Confirm your desktop's alternative authentication method works before removing your only phone.

See [the pairing mechanics](../explanation/mechanics.md#pairing-establish-the-phone-identity) for the key exchange order and the two confirmations.

<!-- Structure: Diátaxis how-to; original prose for syauth. -->
