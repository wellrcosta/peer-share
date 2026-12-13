# PeerShare

Lightweight peer-to-peer screen sharing for small groups (up to ~5 people), with no server of its own.

- Pick a nickname and a room name (or roll a random one); everyone who types the same room name meets there.
- Add an optional password: it is mixed into the room's encryption key, so without it the room cannot even be found. **Copy invite** puts the room and password on the clipboard.
- Several people can share at the same time; every share shows up as a tile. Click a tile, or a live person in **People**, to watch that share alone.
- Share your computer's sound along with the screen, or untick **Share audio** to share the picture only. On Windows, sharing a single window sends only that app's sound; sharing a whole screen (or anything on Linux) sends every app's sound. PeerShare's own playback is never captured, so nobody hears themselves echoed.
- Mute anyone's shared sound from **People**, or set its volume (up to 200%) above their share. Watch at fit size or 1:1 pixels; the footer shows RTT, jitter and packet loss.
- On Windows, pick a screen or a single window from PeerShare's own list. While sharing, your stream shows what you send; **Hide preview** saves GPU/CPU without stopping the share.
- Remembers your nickname, last room and quality. Tick **Save this room** to keep a room (and its password, stored unencrypted in PeerShare's data folder) in a list you can join with one click.
- Checks for new releases on start; installed Windows copies update with one click.
- F11 (or the fullscreen button) shows only the stage; Esc leaves.
- Video goes directly between computers (WebRTC via [str0m](https://github.com/algesten/str0m), DTLS/SRTP encrypted).
- Rooms are found through a small signaling server, [peer-share-signal](https://github.com/wellrcosta/peer-share-signal). It only sees a hash of the room name and password; signaling messages are encrypted end to end with a key derived from both.
- The screen is encoded once (H.264, screen-content mode) and the same packets go to every viewer.

## Download

Grab the binary for your system from the [latest release](../../releases/latest):

- **Windows**: `peer-share-setup-windows-x86_64.exe` installs it with a Start menu entry and a firewall rule. Or run the portable `peer-share-windows-x86_64.exe` directly.
- **Linux**: `peer-share-linux-x86_64` — `chmod +x` and run. Needs PipeWire and a desktop with the XDG ScreenCast portal (GNOME, KDE, …).

## Quality presets

| Preset | Max size | FPS | Bitrate cap |
|---|---|---|---|
| 720p 30fps · text | 1280x720 | 30 | 1.5 Mbps |
| 1080p 30fps · text | 1920x1080 | 30 | 3 Mbps |
| 720p 60fps · motion | 1280x720 | 60 | 4 Mbps |

Each sharer uploads one stream per viewer, so 1080p30 to 4 viewers needs roughly 12 Mbps of upload.

## Known limitations

- No TURN relay: two peers that both lack IPv6 and sit behind a strict NAT (some mobile or corporate networks) cannot connect. The toolbar shows your network type (`IPv4: strict NAT`, `IPv6: no`) to help tell.
- Bitrate does not adapt to network conditions yet.
- Sharing computer sound needs Windows 10 version 2004 or newer.
- Software H.264 encoding: 1080p60 is not offered until hardware encoding lands.
- Camera on Linux tops out around 640x480 at 30 fps: most webcams send HD at that rate only as MJPEG, which is not decoded yet.

## Roadmap

- Camera and screen at the same time: a second video track per person, so friends see both (today it is one or the other).
- HD camera on Linux: decode MJPEG webcam modes.

## Building

```sh
# Fedora: sudo dnf install pipewire-devel clang-devel cmake
# Ubuntu: sudo apt install libpipewire-0.3-dev libclang-dev pkg-config cmake
cargo build --release
```

Windows builds with the stable MSVC toolchain, no extra dependencies.

The network end-to-end tests talk to the public signaling server and STUN, so they are opt-in:

```sh
cargo test --release -- --ignored
```
