# GG Remote on macOS

[简体中文](macos.md) · English

The Mac version has no official installer yet. This page is for people building and trying it from source. For build instructions see [Build from source](building.en.md). macOS 13 or later is required; self-built packages are unsigned and not notarized by default, and macOS may ask you to grant permissions again when the signature changes.

## Accepting connections

1. Go to "This device", turn on "Allow sharing this Mac's screen", and grant screen recording permission when prompted. The default capture screen only decides which display the controller sees first.
2. Keyboard/mouse control and system audio are off by default; enable each as needed. Keyboard/mouse control also requires allowing GG Remote under Accessibility in System Settings. Changing the authorization state, or toggling keyboard/mouse control while authorized, restarts sharing and disconnects existing sessions; reconnect from the controller.
3. Paired devices can connect directly (provided sharing is on and a slot is free). Unpaired LAN requests and temporary connections require confirmation on this Mac by default.
4. Sharing continues after the screen locks. Paired devices can also connect while it is locked and type the password to unlock it (keyboard/mouse control must be on). Unpaired devices cannot connect while it is locked, and those already connected are disconnected. Revoking screen recording permission or quitting the app ends sharing. There is no pre-login service on Mac, so it cannot be reached before login, after logout, or while another user is active.

## Everyday use

- The double-G menu bar icon can show the main window, toggle keyboard/mouse control and system audio, open permission settings, or disconnect. While the menu bar icon is available, closing the main window keeps the app running by default; change this in Settings → General.
- "Keep screen awake while sharing" in Settings → General is off by default and takes effect on the next sharing session. It only prevents idle sleep, not manual locking. While the screen is locked, it always stays on as long as a device is connected, so you can type the password.
- After connecting to another computer, the toolbar supports switching monitors, toggling control/view-only, quality, audio, file transfer, full screen and disconnect. Shortcuts are in Settings → Keyboard. Each paired device remembers its own quality and other presets.

## Updating

On Mac, rebuild and manually install the new `.pkg`. You do not need to quit GG Remote first, and you can do it through a remote session: once the files are replaced the app restarts by itself, the connection drops for a few seconds, and paired devices reconnect automatically. Installation replaces `/Applications/GG远程.app` as a whole, keeping paired devices and settings; keep the app name and install location unchanged. If the old and new versions have different signing identities (ad-hoc signing, for example), the app does not restart by itself; reopen it and grant permissions at the Mac. See [Mac updates and remote recovery](macos-updates.en.md). If GG Remote is your only way into this Mac, prepare another way in first.
