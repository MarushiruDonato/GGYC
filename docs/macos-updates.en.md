# Mac updates and remote recovery

[简体中文](macos-updates.md) · English

## Current installation and update behavior

Updates are manual, through the macOS installer, and can be done through a remote session. The package does not declare `must-close`, so the old version keeps running while you type the password and files are replaced. Once the new version is in place and its signature verifies, the install script ends the old process and reopens the app; the connection drops for a few seconds. The old process is ended directly without sending a "disconnected by host" notice, so paired controllers treat it as an unexpected drop and reconnect automatically (up to 3 times); temporary connections must be reconnected manually. Keeping an independent way to reach the Mac is still recommended.

By default, closing the main window keeps the menu bar icon and the sharing listener. To quit manually, choose Quit GG Remote in the double-G menu. After upgrading, that menu shows screen sharing status and keyboard/mouse permission. If it says "View only · grant Accessibility", open Accessibility settings from the menu, grant it again, and reconnect from the controller.

- Each architecture produces one fixed-name `.pkg`; apps used for build and unpack verification are cleaned up automatically. The package identifier is fixed as `com.github.marushirudonato.ggyc.pkg` and the app identifier as `com.github.marushirudonato.ggyc`.
- It installs only to `/Applications/GG远程.app` on the startup disk. The system installer checks the app identifier and version and replaces the old app as a whole, without merging old plugins. `~/Library/Application Support/ggyc` in the user directory is outside the installation scope. Old copies in other locations are not moved or deleted.
- After first installation, open the app manually. On an in-place upgrade, the install script compares the logged-in user before and after, and checks as that user whether the app is running and `settings.mac_allow_host`. Only if the app was running or screen sharing was explicitly enabled does it try, after the app signature verifies, to reopen the app in that user's graphical session. If the signature does not verify, the old process is kept. If the new version does not satisfy the old one's designated requirement (always the case with ad-hoc signing), authorization cannot carry over, so the old process is also kept and a notice appears on the Mac; reopen the app when you are there. The script writes no user settings and creates no login items or background services.
- After reopening, the app checks screen recording permission, then tries to restore listening. If the new version fails to start or permission is no longer valid, automatic reconnection is not possible. Verify identity, first frame, keyboard/mouse, and disconnect/reconnect from another device.

## Local development signing

Ad-hoc signing usually identifies the app by the code hash of this build. After code changes, macOS may ask for permissions again even with the same app name and install path. A fixed app identifier, install location and signing identity help preserve authorization. Apple explains in [TN3127](https://developer.apple.com/documentation/technotes/tn3127-inside-code-signing-requirements) how designated requirements decide whether two versions are compatible.

1. On the development machine, run `security find-identity -v -p codesigning` and pick your valid Apple Development certificate.
2. In the project root, run `git config --local ggyc.macSigningIdentity <certificate-fingerprint>`, replacing the placeholder with the 40-digit hex fingerprint. The setting is written only to the local repository; the private key stays in the keychain. A fresh clone needs the identity chosen again.
3. Run `bash scripts/build-mac.sh`. Local signing requests no external timestamp. If the certificate is unavailable, the fingerprint is invalid, or the old and new apps' designated requirements do not satisfy each other, the locally signed build fails and keeps the previous package. Migrating from ad-hoc signing for the first time allows the identity to change.
4. After first switching signatures, confirm GG Remote under Screen & System Audio Recording and Accessibility (shown as Device Control and Data Access on some systems) in System Settings → Privacy & Security. If an old entry shows as enabled but does not take effect, remove it, add `/Applications/GG远程.app` again, and quit and reopen as prompted. Back in "This device", confirm the sharing switch is on and check "Waiting for connections" and "Accessibility authorized".

Explicitly setting `GGYC_SIGN_IDENTITY` overrides the local choice, for separate release builds. Clear the local choice with `git config --local --unset ggyc.macSigningIdentity`. Switching signing channels, changing certificates, system privacy prompts, or revoking permission may require confirming again. Packaging and update scripts never modify system privacy authorization.

## Lock screen and remote access

The host currently runs in the graphical session of a logged-in user. The lock screen belongs to that session, so sharing continues after locking, and paired devices can also connect while it is locked and type the password to unlock it. Unpaired devices are always refused while it is locked, and those already connected are disconnected when it locks. Clipboard sync pauses while locked. File transfer only requires pairing and is not affected by the lock screen. A display that is asleep is turned on when a device connects, and stays on while a session is active on the lock screen.

The login window after startup, logging out, and switching to another user are outside this session and cannot be reached.

If you need an independent way in, consider macOS's built-in [Screen Sharing](https://support.apple.com/en-us/guide/mac-help/mh11848/mac) or Remote Management: restrict which accounts may access it, and verify on a trusted LAN or VPN that the client can show the login screen and accept normal account authentication. Test recovery after locking, logging out, and restarting separately; the three system states differ. The GG Remote installer does not enable these services.
