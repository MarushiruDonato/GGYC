# GG Remote on macOS

[简体中文](macos.md) · English

The Mac version has no official installer yet. This page is for people building and trying it from source. For build instructions see [Build from source](building.en.md). macOS 13 or later is required; self-built packages are unsigned and not notarized by default, and macOS may ask you to grant permissions again when the signature changes.

## Accepting connections

1. Go to "This device", turn on "Allow sharing this Mac's screen", and grant screen recording permission when prompted. The default capture screen only decides which display the controller sees first.
2. Keyboard/mouse control and system audio are off by default; enable each as needed. Keyboard/mouse control also requires allowing GG Remote under Accessibility in System Settings. Changing the authorization state, or toggling keyboard/mouse control while authorized, restarts sharing and disconnects existing sessions; reconnect from the controller.
3. Paired devices can connect directly (provided sharing is on, a slot is free, and the desktop is unlocked). Unpaired LAN requests and temporary connections require confirmation on this Mac by default.
4. Locking the screen, revoking screen recording permission, or quitting the app ends sharing. There is no pre-login service on Mac, so it cannot be unlocked remotely while logged out or locked.

## Everyday use

- The double-G menu bar icon can show the main window, toggle keyboard/mouse control and system audio, open permission settings, or disconnect. While the menu bar icon is available, closing the main window keeps the app running by default; change this in Settings → General.
- "Keep screen awake while sharing" in Settings → General is off by default and takes effect on the next sharing session. It only prevents idle sleep, not manual locking.
- After connecting to another computer, the toolbar supports switching monitors, toggling control/view-only, quality, audio, file transfer, full screen and disconnect. Shortcuts are in Settings → Keyboard. Each paired device remembers its own quality and other presets.

## Updating

On Mac, rebuild and manually install the new `.pkg`. Installation closes the running app first and replaces `/Applications/GG远程.app` as a whole, keeping paired devices and settings; keep the app name and install location unchanged. Updating disconnects existing sessions, so if GG Remote is your only way into this Mac, prepare another way in first.
