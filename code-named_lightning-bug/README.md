# lightning-bug

An X11 multi-monitor video wallpaper daemon. Spans one video
across multiple monitors with per-monitor crop, or plays
different videos on each monitor.

Part of the [Ultraspan](../) project

## Features
- Span one video across N monitors with per-monitor crop
- Independent video per monitor (--per-monitor)
- Video on selected monitors only (--on)
- Pause/resume via SIGUSR1/SIGUSR2
- D-Bus watchers for screensaver and suspend
- Cinnamon-safe: stays below windows, survives WM raises

## Build
Requires: libmpv-dev, libxcb1-dev, libdrm-dev, ffmpeg
    cargo build --release

## Usage
    lightning-bug --split video.mp4
    lightning-bug --per-monitor a.mp4 b.mp4 c.mp4
    lightning-bug --on 0:a.mp4 2:b.mp4
    lightning-bug --list-monitors

## Config
~/.config/ultraspan/video-daemon.conf

    vo=gpu-next
    hwdec=auto-safe
    tick_seconds=15
    click_relower=true
    screensaver_pause=true
    suspend_pause=true

## Signals
SIGUSR1  Pause (refcounted)
SIGUSR2  Resume (refcounted)
SIGTERM  Stop cleanly

## Security
When launched via Ultraspan, runs inside a systemd transient
unit with hardened properties (ProtectHome=read-only,
RestrictAddressFamilies=AF_UNIX, syscall filter, GPU-only
device access).

## License
MIT
