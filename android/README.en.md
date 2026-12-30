# GG Remote Android controller

[简体中文](README.md) · English

Phones, tablets and foldables can connect to a computer with GG Remote. This is a preview release; the package name is `io.ggyc.android` and the minimum version is Android 8.0 (API 26). The package in [Releases](../../../releases) contains `arm64-v8a` only; self-built packages include `arm64-v8a` and `x86_64` by default. The main interface follows the system light/dark mode.

## Connecting to a computer

1. Open a compatible version of GG Remote on Windows and allow it to be controlled. Only give pairing or temporary codes to devices you trust.
2. On the phone, go to Devices → Pair. Either have the computer enter the short code shown on the phone, or tap "Enter the other device's pairing code" and fill in the 8-digit code shown on the computer. If you switch to another app to share your code, background listening is kept for up to 60 seconds; the code itself still expires on its countdown. An unsubmitted code from the other side is kept in memory while you switch apps. After pairing, the device appears in the list.
3. Open the device details and choose Remote control or View only. On first connection, Android 13 and later asks whether to allow notifications; if allowed, you can return to the session or disconnect from the notification shade.
4. On the same LAN, use Connect → LAN for automatic discovery, or expand manual IP entry. IPv4, IPv6 and addresses with ports are supported, for example `192.0.2.10:50680` and `[2001:db8::1]:50680`. A manually entered IP cannot be checked against the expected device ID in advance, so confirm the target before connecting.
5. For one-off help, use Connect → Temporary connection and enter the other side's temporary code. Temporary connections are not saved as paired devices. Unpaired requests follow the Windows side's confirmation policy.

Only one session is kept at a time. LAN discovery uses UDP 50681; the default port for manual addresses is UDP 50680. Public connections use the existing signaling and UDP hole punching to connect directly; there is no media relay. If you run into trouble, Diagnostics can check signaling, NAT and IPv6. The speed test in device details runs in four stages, uses bandwidth, cannot run alongside streaming, and keeps no results after closing.

## Device status

The device page rechecks automatically in the foreground and supports pull-to-refresh. A computer that is busy or running a speed test is still online. "Temporarily unreachable" means no reply was received recently; you can still tap to connect. "Needs re-pairing" means this device is not in the other side's pairing list. The "Last" route and latency come from the most recent successful session.

Connecting to a paired computer tries LAN mutual authentication first; if it is not found or verification fails, hole punching is attempted with the original device ID. Detailed status and automatic slot release after a lost connection also require the Windows host to be updated. Returning to the device list alone keeps the current session.

The LAN list filters out this device. When both sides run recent versions, if the other side unpairs, the next successful status check shows "The other device unpaired"; the local device record and presets are kept, and you can pair again from device details. The phone only answers pairing-status queries while its signaling endpoint is reachable; it cannot be controlled and has no offline push.

## Gestures and sessions

Sessions start in landscape by default; hold the phone sideways either way. The toolbar rotate button switches to portrait, and a manual choice is kept when the current session resumes from the background or reconnects automatically. The next new connection starts in landscape again.

| Action | How |
| --- | --- |
| Move and click | Trackpad by default. One finger moves relatively, tap for left click, two-finger tap for right click |
| Direct touch | Operate the picture like a tablet. Tap to click; one-finger swipe scrolls the content under your finger, with inertia after release; touch again to stop. Press and hold 400 ms then release for right click; hold and move to drag or select text. A two-finger tap right-clicks at the first finger's landing point. No cursor is shown on the picture; a translucent white disc marks where your finger holds, and its ring turns cyan once the long press takes effect. The cursor appears when using an external mouse or the trackpad below the picture in portrait |
| Double-click and drag | Works in both modes. Double-tap and lift for a Windows double-click. To drag a file, keep the second tap held, move to the target, then lift |
| Scroll wheel | Two fingers sliding together vertically or horizontally; still scrolls while zoomed in. One gesture controls one wheel direction only and never turns into zoom before you lift |
| Zoom and pan | Spread or pinch two fingers clearly to zoom between 1x and 4x. While zoomed in, let two fingers rest about 0.36 s, then drag to pan. In direct touch and view-only, two-finger sliding pans directly |
| Three fingers | Three-finger tap for middle click; three-finger double-tap resets zoom and pan |
| Back | In landscape, swipe inward from the left or right edge outside the handle. An open panel or keyboard closes first; a captured external mouse is released first. In full-screen playback the first back shows a hint; back again within 2 seconds returns to the device list, keeping the background session |
| Toolbar | Tap the cyan-violet handle at the edge to expand; drag to dock it left, right or top. Switch monitor, control mode, keyboard, key combos, audio, quality, badge, picture-in-picture and orientation |
| Phone IME | Tap a text field on the computer first, then Keyboard in the toolbar. Direct input by default: text confirmed by the phone IME goes straight to the computer's cursor. The keyboard icon at the far left of the bottom bar collapses or reopens the IME; the × on the right closes the whole bar. Double-tapping the picture does not pop up the keyboard |
| Continuous backspace | In direct input, tap the IME's ⌫ to delete once, hold to keep deleting, release to stop. While composing, it deletes local candidates first; in draft mode it only edits the text on the phone. Del in the bottom bar still deletes to the right |
| Voice dictation and rewriting | With an IME such as Doubao, tap Draft in the bottom bar first, then use the IME's own voice key. When the rewritten sentence is done, tap Send to type the draft into the computer. No extra Enter is added. Tap Direct to return to direct input |
| Shortcuts | In the extended bar, tapping a modifier applies it to the next key, double-tapping locks it, tapping again releases it. "Release all keys" is available manually |
| Performance badge | Tap to toggle; long-press and drag to a corner. Once hidden, show it again from the toolbar gauge icon or the quality panel |
| Resume and disconnect | On the background session card in Devices or Connect, tap Return to session to keep controlling, or Disconnect to end the session at once. You can also confirm disconnect from the toolbar in-session, and the notification has a disconnect action |

- While kept connected in the background, video is no longer decoded or displayed, but the computer may keep sending video and audio. The card shows the video receive rate over the last second, including video error-correction data but not audio or protocol overhead. Tap Disconnect to stop streaming. Picture-in-picture keeps showing video.
- Settings → Control & gestures → Two-finger zoom is on by default. Turning it off immediately resets pinch zoom and offset, keeping the current fit / fill / original scale mode. While controlling, two-finger sliding sends only the scroll wheel; two-finger tap right-click still works.
- Virtual key vibration feedback is on by default. On-screen mouse buttons, virtual keys and key combos each give one feedback; multiple keys in a combo do not vibrate separately. Vibration strength and availability depend on system haptic settings; the phone IME controls its own key feedback. Both switches are remembered and take effect when you return to the current session.
- The Quality & session control panel does not close automatically after changes, and stays while switching resolution or anything else that rebuilds the picture. Close it with the × at top right, tapping outside, or the back button.
- Pointer sensitivity, natural scrolling, long-press vibration, volume keys, external keyboard/mouse passthrough and keep-screen-on can also be adjusted during a session. Portrait separates the picture from a one-handed trackpad. Opening the keyboard in landscape keeps text size and moves content near the pointer above the IME.
- Video prefers Android MediaCodec hardware decoding and requests the lowest latency by default, falling back to normal parameters on models that do not support it. H.264 / HEVC can be selected. Available formats, resolutions and frame rates depend on both devices. Audio is Opus decoded by MediaCodec and played through AudioTrack. On packet loss it first waits for the computer's repeated audio packets, and if they do not arrive, the decoder fills in an approximation. The computer side also needs a version that supports repeated sending for the full effect.
- Paired devices remember resolution, follow mode, frame rate, quality, audio offset and the performance badge. Temporarily switching codec, latency mode or audio during a session does not rewrite the connection preset.
- Simulate network (test), in Settings → Video & audio and in Quality & session control, can simulate a poor network on the phone: network type, added latency, packet loss rate, bandwidth limit. It takes effect immediately in-session and the performance badge marks that simulation is active. File transfer on the same route may be affected too. It lasts for one session and then returns to no simulation; automatic reconnects keep it.
- When switching networks, the existing direct connection is kept first. If the connection truly drops, only paired, identity-verified sessions that have shown a picture retry automatically: up to 3 retries per drop, counted again after the picture recovers. Temporary codes, manually entered IPs and sessions ended by the host do not reconnect automatically.
- Direct IME input requires both the Android controller and the Windows host to be updated. Pinyin composition stays on the phone, and backspace edits the composing content first. After choosing a candidate, Unicode text travels over the ordered input stream and Windows types it with `SendInput`, without using the clipboard. The foreground text field is decided by Windows; some apps that only accept physical keys may not support direct text input.
- IMEs such as Doubao decide whether continuous backspace is possible from the text before the cursor. When the direct-input box has no composing content, the app provides a few zero-width placeholders and updates the cursor as you delete. The placeholders are not typed into the computer, and the phone does not read the computer's text field. Deletion speed is controlled by the IME.
- Drafts live only in the current bottom bar's memory. Collapsing the IME or switching to direct input keeps them; a dot on the button marks unsent content. They clear after successful sending or closing the bar. At most 1024 UTF-16 code units at a time; send longer text in parts. Newlines in multi-line text become Enter. Speech recognition is the chosen phone IME's job; GG Remote does not request microphone permission.
- Shortcuts, external keyboards, and keys such as Enter and Backspace still use USB HID key codes. Connecting to an older computer keeps the original English keyboard mode, where an English keyboard can be paired with the remote Windows IME. Clipboard sync and remote Ctrl+Alt+Del are not supported yet. The QR entry point awaits desktop QR support.

## File transfer

When a paired computer that supports file transfer is online, File transfer appears in device details and the session toolbar. It is a separate connection from the remote screen, does not take a control slot, and yields automatically while video is streaming.

- **Browsing**: on a phone, switch between Remote / This device; at 600dp width or more they sit side by side. Landscape phones are side by side too, with tools collapsed into one row, the queue summary in the top bar, and album picking, new folder, sorting and more under "···". The address bar supports tapping path segments, typing a path, and favoriting folders. Each side keeps its own favorites.
- **Sending and receiving**: tap Download or Send beside a file, or select several and transfer together. The target is the folder currently open on the other side. Name conflicts can skip, keep both, or overwrite. Folders can be selected too and transfer with their contents.
- **Managing files**: long-press a file or folder for copy, paste, rename and delete, on both the phone and computer sides. Select several items first, then long-press one of them to apply to all selected. Long-press empty space to paste, create a folder, or refresh. Pasting on the same side creates a copy; pasting to the other side sends or downloads. Deletion asks first and cannot be undone. Files on the phone can also be opened with a default app or shared to other apps, up to 200 at once; folders cannot be shared. Files on the computer must be downloaded first. Read-only folders and phone system folders (such as Download) cannot be renamed or deleted.
- **Storage permission**: on Android 11 and later, files can be received into the download directory without permission, and sent via album photo/video picking or the system file picker. The local pane then lists only files GG Remote saved itself; browsing the whole phone storage requires "Allow access to all files". On Android 10 and earlier, receiving files requires storage permission first.
- **Album file names**: the system album picker does not provide original file names, so sent files get numeric names. Use the system file picker when the original name matters.
- **Background**: switching apps or locking the screen keeps transfers going in a foreground service, with progress in the notification and pause-all available. From Android 15, the system limits such services to at most 6 hours in the background per day; transfers pause automatically at the limit.
- **Pause and resume**: leaving the page warns first; unfinished transfers pause and are saved. After a dropped connection or the app being closed, reopen and tap Resume to continue.

## In-app updates

- After opening, the app checks GitHub releases, once a day by default; change it to weekly or manual-only in Settings → About & logs. It only checks while the main interface is open and never wakes the phone in the background. Failed automatic checks stay silent and retry after an hour.
- A new version prompts first and never downloads automatically. Later reminds at the next check; Skip this version stops automatic reminders for that version, though manual checks still show it.
- Downloads can move to the background with progress in the notification, continuing after switching away or locking the screen. The app verifies the release's SHA-256, package name, build number and signature before opening the system installer. On the first update, the system asks to allow GG Remote to install unknown apps.
- Installing ends the app; open it manually afterwards. If you are controlling remotely or transferring files, the prompt warns you.
- Debug and release packages have different signatures and cannot overwrite each other. Switching from a debug package to a release package requires uninstalling first, then pairing again.

## Building

Open `android/` from the full GGYC repository as an Android Studio project, or use the bundled Gradle Wrapper. The Android build only needs the shared Rust protocol libraries and does not depend on the Windows desktop's GStreamer or its plugins.

| Component | Version or requirement |
| --- | --- |
| JDK | 17 or later, a version supported by Gradle 9.3.1 |
| Android | SDK Platform 36, Build Tools 36.0.0, Platform Tools, NDK 30.0.16248370 |
| Gradle | Wrapper 9.3.1, Android Gradle Plugin 9.1.0, Compose compiler plugin 2.2.10 |
| Rust | stable; on Windows use the MSVC host toolchain; cargo-ndk 4.1.2 |
| Rust targets | `aarch64-linux-android`, `x86_64-linux-android` |

Install the components above with the Android Studio SDK Manager. Point the SDK directory to the `ANDROID_HOME` environment variable or to `android/local.properties`, which is ignored by version control. If you build from the IDE, make sure its PATH can find cargo and cargo-ndk. The first build needs access to Google Maven, Maven Central, Gradle, Rust dependency sources, and the official Maven archive of the rustls platform certificate verifier.

Run these PowerShell commands from the repository root. Skip components that are already installed.

```powershell
rustup target add aarch64-linux-android x86_64-linux-android
cargo install cargo-ndk --version 4.1.2 --locked
Set-Location android
.\gradlew.bat :app:assembleDebug
```

- The debug package is generated at `android/app/build/outputs/apk/debug/app-debug.apk`. From `android/`, install it to a specific test device with `adb -s <device-serial> install -r app/build/outputs/apk/debug/app-debug.apk`.
- To build a single architecture, append `"-Pggyc.abis=arm64-v8a"` or `"-Pggyc.abis=x86_64"`. On macOS / Linux, replace `.\gradlew.bat` with `sh ./gradlew`.
- `:app:assembleRelease` builds the release package. Signing is read from the `GGYC_KEYSTORE` (keystore path) and `GGYC_KEYSTORE_PASSWORD` environment variables, or from `storeFile` and `storePassword` in `android/keystore.properties`; with neither, an unsigned package is generated. Paths in the file use forward slashes. The keystore is PKCS12 with the fixed key alias `ggyc`. Do not put keys, passwords or local SDK paths into the repository.
- Pushing a version tag makes the release workflow put the signed `GGYC-Android-X.Y.Z.apk` (`arm64-v8a` only) and its `.sha256` into a draft Release together with the Windows installer. In-app updates only recognize official releases carrying both files.
- Gradle reads the version from the repository workspace and derives the build number from it; 0.2.0 corresponds to 200. Native libraries are built with `cargo ndk -P 26` and the locked Cargo dependencies, reading the Android system certificate verifier version from Cargo.lock. No manual copying of shared libraries is needed.

## Code and security boundaries

| Directory or file | Responsibility |
| --- | --- |
| `app/src/main/java/io/ggyc/android/MainActivity.kt`, `MainModel.kt` | Devices, connection, diagnostics, settings. Sidebar and two-pane device layout from 600dp |
| `SessionActivity.kt`, `SessionController.kt`, `SessionService.kt` | Session state, foreground service, notifications, picture-in-picture, network switching and failure recovery |
| `RemotePad.kt`, `TwoFingerGesture.kt`, `SideBackGesture.kt` | Touch events, scroll wheel and pinch detection, immersive-mode edge-swipe back |
| `Input.kt`, `RemoteKeyboard.kt`, `RemoteEditor.kt` | Coordinate and picture transforms, phone IME, external keyboard/mouse, virtual keys and combos, vibration feedback |
| `VideoDecoder.kt`, `AnnexB.kt`, `OpusAudio.kt` | Video parameter sets, color marking, low-latency decoding, Surface output, audio playback and audio focus. Audio and video are consumed on separate threads. How long to wait for lost audio and how to fill it lives in the native `audio.rs` |
| `Updates.kt`, `UpdateService.kt`, `UpdateDialog.kt` | In-app update checking, downloading and verification, background keep-alive while downloading, update dialog and settings |
| `NetworkSim.kt` | Network simulation options and UI; the simulation itself is done by the shared `netsim` library |
| `FilesActivity.kt`, `FilesPage.kt`, `FilesBrowser.kt`, `FilesQueue.kt` | File transfer pages, system pickers and authorization, file lists, queue drawer |
| `FilesController.kt`, `FilesService.kt`, `FileModels.kt`, `Storage.kt` | File transfer state, background keep-alive, path and queue display rules, phone storage access |
| `native/src/bridge.rs`, `lib.rs` | JNI commands, task lifecycle and direct byte buffers |
| `native/src/network.rs`, `media.rs`, `report.rs` | Reuse peerlink, stream-client and stream-proto for authentication, direct connection, bounded media queues and diagnostics |
| `native/src/files.rs` | File transfer commands and state. Sessions, reconnects and the queue share `file-session` and `file-transfer` with the desktop |

Android is controller-only. The app uses network, network state, media playback and data sync foreground services, wake lock and notification permissions. Storage permission is only used when the user grants it deliberately. The "install unknown apps" permission serves in-app updates and opening received installer packages with a default app, both confirmed by the system installer. There are no phone screen recording, accessibility service, camera or microphone permissions. Identity files live in the app-private `noBackupFilesDir`; uninstalling requires pairing again. Discovered devices must pass expected-identity verification; a wrong identity never falls back to a manually entered address.

Keys are released when entering the background, losing focus, closing the keyboard, or rebuilding the picture. Input in view-only mode and before the first frame is blocked on both the Kotlin and Rust sides. The diagnostics page hides part of addresses by default; "Copy full diagnostics" includes network addresses. Logs contain status summaries only and are exported by the user through the system share sheet. Temporary codes, keystrokes and screen content are not written to shared logs.

This module follows the repository's [GPL-3.0-or-later](../LICENSE) license.
