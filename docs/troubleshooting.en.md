# GG Remote troubleshooting

[简体中文](troubleshooting.md) · English

## Connected but no picture

A passing network test only means the connection works. After a GPU driver update or reset, the host may be unable to capture or encode, and the controller may be unable to decode or display.

- While waiting for the first frame or for the picture to recover, the window shows progress and pauses keyboard/mouse control. A Windows controller rebuilds the playback pipeline in the current window and, if needed, tries another available GPU for decoding.
- A Windows host first tries to recover capture and encoding. If recovery fails, or the GPU is confirmed changed while idle, the system service can restart the host agent; automatic restarts have a 120-second cooldown.
- After the agent restarts, paired connections whose identity can be verified retry automatically, up to 3 times. Temporary connections do not reconnect automatically; tap Retry with the same code; if the other side has approval turned on, it taps Allow again. You need a new code if the other side rotates the code after each connection or has approval turned off.
- Manual recovery: quit from the tray first, then open GG Remote as administrator and right-click the tray icon to choose "Restart host service…" (shown only when the system service is installed). Restarting interrupts inbound sessions and keeps pairing and settings.
- On Android, a paired session retries automatically up to 3 times after a drop; temporary codes, manually entered IPs, and sessions ended by the host do not reconnect automatically. On Mac with no picture, first check that a user is logged in and screen recording is allowed; see the [macOS notes](macos.en.md).

## Cannot connect

Open Network diagnostics on both ends and compare signaling, LAN address, public IPv6 and NAT type. If both sides are behind symmetric NAT with no public IPv6, the current version cannot establish a public direct connection, and there is no media relay fallback. Try moving one end to a network where hole punching works, or connect over the same LAN.

## Stuttering picture

Check the route, latency and packet loss in the session toolbar first, then try lowering resolution or frame rate, or switching codec. On a high-latency link with packet loss, switch the [latency mode](usage.en.md#latency-modes) to Smooth, at the cost of slightly slower response.

When reporting a problem, attach diagnostic logs and network diagnostics from both ends; do not include private data such as screen content, clipboard content or pairing codes.
