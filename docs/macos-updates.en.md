# Mac updates and remote recovery

[简体中文](macos-updates.md) · English

## Installing and updating

Updates are manual, through the macOS installer, and can be done through a remote session:

1. Open the new `.pkg` and enter your password when asked. The old version keeps running while files are replaced; you do not need to quit it first.
2. Once the new version is in place, the app reopens automatically and the connection drops for a few seconds. Paired controllers reconnect automatically (up to 3 times); temporary connections must be reconnected manually.
3. Check the picture, keyboard and mouse from the controller. The double-G menu in the menu bar shows the sharing status. If it says "View only · grant Accessibility", open Accessibility settings from the menu, grant it again, and reconnect.

- **First installation**: open the app manually afterwards.
- **When the app does not reopen by itself**: it was not running and screen sharing was off before the update, or the new version's signature does not match the old one (ad-hoc signatures differ every time). If the signatures do not match, the old version keeps running and a notice appears on the Mac; reopen the app and grant permissions when you are there.
- **Install location**: only `/Applications/GG远程.app`. Pairing and settings are in `~/Library/Application Support/ggyc` and are not changed by updates.
- Sharing keeps running after the main window is closed. To quit, choose Quit GG Remote in the double-G menu.

An update can fail, so keep another way to reach the Mac.

## Local development signing

Ad-hoc signatures differ on every build, so macOS asks for screen recording and Accessibility permission again after each update. If you build often on your own Mac, signing with your own development certificate preserves the authorization.

1. On the development machine, run `security find-identity -v -p codesigning` and pick your valid Apple Development certificate.
2. In the project root, run `git config --local ggyc.macSigningIdentity <certificate-fingerprint>`, replacing the placeholder with the 40-digit hex fingerprint. The setting is written only to the local repository; the private key stays in the keychain. A fresh clone needs the identity chosen again.
3. Run `bash scripts/build-mac.sh`. Local signing requests no external timestamp. If the certificate is unavailable, the fingerprint is invalid, or the signature does not match the old version, the build fails and keeps the previous package. Switching from ad-hoc signing for the first time is not affected.
4. After first switching signatures, confirm GG Remote under Screen & System Audio Recording and Accessibility (shown as Device Control and Data Access on some systems) in System Settings → Privacy & Security. If an old entry shows as enabled but does not take effect, remove it, add `/Applications/GG远程.app` again, and quit and reopen as prompted. Back in "This device", confirm the sharing switch is on and check "Waiting for connections" and "Accessibility authorized".

Explicitly setting `GGYC_SIGN_IDENTITY` overrides the local choice, for separate release builds. Clear the local choice with `git config --local --unset ggyc.macSigningIdentity`. Switching signing channels, changing certificates, system privacy prompts, or revoking permission may require confirming again. Packaging and update scripts never modify system privacy authorization.

## Lock screen and remote access

The host currently runs in the graphical session of a logged-in user. The lock screen belongs to that session, so sharing continues after locking, and paired devices can also connect while it is locked and type the password to unlock it. Unpaired devices are always refused while it is locked, and those already connected are disconnected when it locks. Clipboard sync pauses while locked. File transfer only requires pairing and is not affected by the lock screen. A display that is asleep is turned on when a device connects, and stays on while a session is active on the lock screen.

The login window after startup, logging out, and switching to another user are outside this session and cannot be reached.

If you need an independent way in, consider macOS's built-in [Screen Sharing](https://support.apple.com/en-us/guide/mac-help/mh11848/mac) or Remote Management: restrict which accounts may access it, and verify on a trusted LAN or VPN that the client can show the login screen and accept normal account authentication. Test recovery after locking, logging out, and restarting separately; the three system states differ. The GG Remote installer does not enable these services.
