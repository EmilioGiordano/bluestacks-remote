# BlueStacks Remote

Play whatever is running in BlueStacks on your PC from your phone's browser. It is a single Windows executable: nothing to install.

## Usage

1. Open BlueStacks with your game. ADB must be enabled in its settings.
2. Run `bluestacks-remote.exe`. Its window shows the address and the password, which is stored in `token.txt` next to the executable.
3. On your phone, open that address in Chrome or Brave and connect.

A plain `http://` address on the local network has to be allowed once in `chrome://flags/#unsafely-treat-insecure-origin-as-secure` (or `brave://flags/...`). Away from home, use Tailscale: `tailscale serve --bg 8765`. **Do not open the port on your router**: the agent controls the PC.

- Change the password from ⚙. If you forget it, edit `token.txt` and start the program again.
- The BlueStacks window can be covered, but not minimized.
- One client at a time: the last one to connect replaces the previous one.
- `bluestacks-remote.exe --help` lists the options.

## From a PC browser

When it detects a mouse, the page uses the native resolution and up to 80 Mbps. Sharpness depends on the size of the BlueStacks window: keep it maximized, even if it is covered. Each device keeps its own quality settings.

On a wide-gamut monitor the browser converts colors and BlueStacks does not, so the video would look duller than the original window. The **Vivid colors** option compensates for it and turns itself on for those monitors.

Use WASD for movement and the left mouse button to touch.

## How it works

```
BlueStacks window ─ capture ─ conversion ─ H.264 ─ WebSocket ─ phone
                    └─────────── GPU ───────────┘
phone touches ─ WebSocket ─ scrcpy-server (control only) ─ Android
```

- **Video:** Windows Graphics Capture, the Direct3D 11 video processor and the hardware encoder (Media Foundation). Frames never go through the CPU.
- **Bounded latency:** the phone acknowledges every frame. If the network or the decoder falls behind, the agent skips frames *before* encoding them, so delay does not build up and no keyframes are needed to recover.
- **Automatic quality:** the bitrate changes on the fly, without restarting the video. On AMD, the maximum, the buffer and the mean have to change together: if only the mean changes, the driver reports success and ignores it.
- **Audio:** only what BlueStacks plays (process loopback), as Opus in 10 ms frames.
- **Phone:** `web/stream.js` receives, decodes and draws on a separate thread; `web/app.js` handles touch, audio and the interface.

scrcpy's video is not used because on BlueStacks Desktop 16, capturing the screen from inside Android hangs the compositor.

## Requirements

Windows 11 or Windows 10 2004+, and a GPU with a hardware H.264 encoder. Tested with a Radeon RX 7800 XT and BlueStacks Desktop 16.0.3.

## Building

```
cargo test
cargo build --release
```

The page is embedded in the executable: rebuild after changing anything in `web/`. The log (in the console and in `agent.log`, next to the executable) shows the PC's timings (`[pc]`) and the ones reported by the phone (`[client]`) every 10 seconds.

`assets/scrcpy-server-v5.1` is an unmodified part of [scrcpy](https://github.com/Genymobile/scrcpy) (Apache 2.0 license). SHA-256: `7adb82c9634e015df3b34d7eef44a2a0fde4cd2a5d302a886e438e47f15c1739`.

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or [MIT license](LICENSE-MIT), at your option.

Unless you explicitly state otherwise, any contribution you submit for inclusion in this project, as defined in the Apache-2.0 license, is dual licensed as above, without any additional terms or conditions.

The executable embeds scrcpy-server (Apache 2.0) and the Libre Caslon Condensed font (SIL Open Font License 1.1). See [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md).
