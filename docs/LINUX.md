# Midulive on Linux

Midulive runs on Linux with the same GPUI interface and the same scenes, sources,
destinations, RTMP stack and recorder as macOS. The platform layer is different:

| Piece | macOS | Linux |
| --- | --- | --- |
| Screen / window capture | ScreenCaptureKit | XDG Desktop Portal + PipeWire (Wayland) or X11 |
| Camera | AVFoundation | V4L2 (`nokhwa`) |
| Microphone | AVFoundation | ALSA / PipeWire (`cpal`) |
| System audio | ScreenCaptureKit | `parec` on the default monitor |
| Compositor | Metal | CPU (`tiny-skia`) |
| H.264 | VideoToolbox | libx264 through libavcodec |
| AAC | AudioToolbox | native FFmpeg AAC encoder |
| Video files | AVFoundation | libavformat / libavcodec |

## Requirements

Runtime libraries (Arch package names):

```sh
sudo pacman -S base-devel clang pkgconf cargo \
  ffmpeg pipewire pipewire-pulse libpipewire pipewire-alsa \
  vulkan-icd-loader vulkan-radeon libxkbcommon wayland \
  xdg-desktop-portal xdg-desktop-portal-hyprland  # or -gnome / -kde
```

A screen-sharing portal is required on Wayland. On Hyprland the
`xdg-desktop-portal-hyprland` package is what shows the source picker. On X11 the
portal is optional and capture uses XCB directly.

For system audio, `parec` (part of `pipewire-pulse`/`pulseaudio-utils`) and
`pactl` must be installed.

## Build and run

```sh
cargo run --release
# o instala el binario, el icono y una entrada de menú en ~/.local:
./scripts/install-linux.sh
```

The first time a display or window source starts, the desktop portal asks which
screen or window to share. Midulive remembers the source in the scene; the
portal may ask again after a restart, as required by the portal design.

Useful checks without the UI:

```sh
cargo run -- --selftest --list   # displays, windows, cameras, microphones
```

## Data and logs

- Settings: `$XDG_CONFIG_HOME/midulive` (normally `~/.config/midulive`).
- Logs: `$XDG_STATE_HOME/midulive/midulive.log` (normally
  `~/.local/state/midulive/midulive.log`).
- Recordings: the system Videos folder unless another one is configured.

`MIDULIVE_CONFIG_DIR`, `MIDULIVE_LOG_DIR`, `MIDULIVE_LOG`, `MIDULIVE_FAULTS` and
`MIDULIVE_FRAME_TIMINGS` work the same as on macOS.

## What works in this MVP

- Screen and window capture (Wayland portal / X11), camera, microphone and
  system audio.
- Scenes, sources, horizontal and vertical canvases, transitions, preview,
  multistream RTMP/RTMPS, recording to MP4/FLV, adaptive bitrate, reconnection.
- Text, image, colour and countdown sources. Chat overlays are rendered with
  the system fonts.
- H.264 at the configured bitrate/profile; HEVC settings fall back to H.264 so
  every RTMP destination works.
- Twitch and YouTube sign-in, API and chat work unchanged.

## Known limitations (MVP)

- **Browser sources** are not implemented yet (WebKitGTK). The source is
  ignored with a warning.
- **Background removal** is not implemented yet; the camera is shown uncropped.
- **Twitch Enhanced Broadcasting** falls back to a normal RTMP stream.
- **Extra mouse buttons** are not captured; keyboard shortcuts work.
- **HEVC** is encoded as H.264. The stream metadata says H.264.
- Per-destination 44.1 kHz audio is served at 48 kHz (RTMP accepts it).
- Screen capture asks the portal for the source; there is no silent capture.
- The CPU compositor is heavier than Metal. On 4K + 60 fps, lower the output
  resolution or fps if the CPU cannot keep up. Prefer 1080p30/60 for streaming.

## Troubleshooting

- **The source picker does not appear**: make sure a portal is installed and
  running (`systemctl --user status xdg-desktop-portal`). On Hyprland check
  `xdg-desktop-portal-hyprland`.
- **Black screen after picking a window**: some compositors do not share
  minimized or hardware-accelerated windows. Share the whole monitor instead.
- **No system audio**: check that a monitor source exists with
  `pactl list short sources | grep monitor`. Midulive picks the first one.
- **No microphone**: `pactl list short sources` and `arecord -l` should show it.
  PipeWire's ALSA plugin is required.
- **The preview is slow**: this MVP composites on the CPU. Lower the canvas
  resolution/fps or hide the preview while streaming.
