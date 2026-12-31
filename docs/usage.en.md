# GG Remote usage guide

[简体中文](usage.md) · English

Windows and Android are the released versions. The Mac version has no installer yet; the source is in this repository and can be built by hand, see the [macOS notes](macos.en.md).

## Installation

**Android (preview)**: download `GGYC-Android-<version>.apk` from [Releases](https://github.com/MarushiruDonato/GGYC/releases). Requires an ARM64 device running Android 8.0 or later. Android can pair, control remotely, view only, and transfer files, with one session at a time. New versions can be checked and downloaded in the app; installation asks for confirmation first. If you previously installed a self-built debug build, its signature differs: uninstall it first, then install and pair again. For touch gestures, see the [Android notes](../android/README.en.md).

**Windows**: download `GGYC-Setup-<version>.exe` from [Releases](https://github.com/MarushiruDonato/GGYC/releases). Requires Windows 10 / 11 (x64) and administrator rights. The installer adds firewall allow rules and registers a system service for unattended access. The host needs a working hardware encoder (an integrated GPU is fine). The installer is not code-signed, so SmartScreen may show a warning.

## Connecting

- **Pairing**: one device taps "Add device" to show an 8-digit pairing code, the other enters it. The code works only while that screen is open and stops working once you close it; if you switch to another app on Android or minimize the window on a computer, it stays valid for 1 minute. After pairing, as long as the other side has "Allow remote control" on, you can connect directly without per-session confirmation.
- **Temporary connection**: the host shares the temporary code from its "This device" page; the other side enters it under "Temporary connection". By default the host must tap Allow within 30 seconds. With the "temporary connections need my approval" setting turned off, anyone who has the code can connect directly; the code is then replaced after each connection and expires after 1 hour.
- **LAN**: the "LAN" page lists other computers on the same network that have "Allow remote control" on. You can also enter an IPv4 / IPv6 address manually (port optional).
- **Multiple sessions**: a Windows controller can connect to several devices at once, each in its own window. A host accepts up to 4 controllers simultaneously; reconnecting from the same device replaces its old session. The "This device" page shows who is controlling and can disconnect them individually. The network test needs exclusive access and cannot run while someone is controlling.
- **Cursor sync**: when both controller and host are recent versions, cursor shape and position sync separately and are drawn locally on the controller. With an older version or a CLI host, the cursor travels with the video.
- **Game mouse lock**: available when both controller and host run Windows with a version later than 0.2.0. When a 3D game hides the cursor, the local mouse is locked inside the picture automatically, so you can keep turning in one direction. It unlocks when the game shows the cursor again, for example in a menu. Press `Ctrl + Left Alt + M` to lock or unlock manually; the prefix can be changed under Settings → Keyboard (“设置 → 键盘”). Switching to another window unlocks it; click inside the picture after switching back to lock it again. It is not available in view-only mode.

## Latency modes

Choose a mode in the connection preset or in the session's quality menu (“画质”). Changes during a session take effect immediately.

| Mode | Effect | Best for |
| --- | --- | --- |
| Low latency (default) | Shows each frame as soon as it is complete | LAN, games, everyday work |
| Balanced | Buffers an extra 20–50 ms | Public networks with occasional jitter |
| Smooth | Buffers an extra 50–150 ms; steadier picture, slightly slower response | High-latency links with packet loss, watching video |

In versions later than 0.2.0, Smooth mode automatically buffers more when packets are lost, up to 450 ms, and slowly returns to normal once the link recovers.

## File transfer

Paired devices can transfer files and folders both ways without opening the remote screen. In the Windows file window, reading uses whatever permissions the current process has (network locations use the logon session's credentials); creating, deleting, renaming, pasting and receiving use ordinary user permissions only. Read-only folders can be opened and copied out of; ordinary hidden items are shown dimmed, protected system files are not shown. With UAC off or using the built-in administrator account, writing to network shares and mapped drives is not possible. Deletions do not go to the Recycle Bin.

## Device status and reconnecting

- Device status can be Connected, Online, Busy, Connecting, Checking, Needs re-pairing, or Offline, the same on desktop and Android; see the device page for the specific reason. Status is advisory only: a device shown as offline can still be connected to. "Last" shows the route and latency of the most recent successful session.
- If the other side unpairs, the next successful status check says so explicitly. This device keeps its record and presets, and can pair again from the details page. Updating both ends together is recommended: detailed status, cursor sync and file transfer all depend on both versions.
- Connecting to a paired device tries the LAN first and verifies identity; on failure it continues with signaling and hole punching. The last LAN address is reused only while this device is still on the same subnet as then.
- If the heartbeat stops for about 2 seconds, streaming pauses first; if it does not recover within 10 seconds, the session ends. On Android, returning to the device list keeps the session; tap "Disconnect" to end it deliberately.

## Ports and command line

LAN streaming uses UDP 50680 by default, discovery uses UDP 50681; public hole-punching ports are allocated temporarily. The Windows installer already adds per-program firewall allow rules.

`ggyc-cli.exe` in the install directory is the command-line entry point; see `ggyc-cli --help`. For example, `.\ggyc-cli.exe probe-encoders --static-only --seconds 10` checks each hardware encoder with a static 1440p60 test pattern, without capturing the desktop, and prints a report path at the end.

If you cannot connect or get no picture, see [Troubleshooting](troubleshooting.en.md).
