# Ultraspan — Technical Design Disclosure

**Author:** hisovereign
**Date:** 2027-01-01
**Project:** Ultraspan (multi-monitor wallpaper manager)
**Status:** Public disclosure. All mechanisms below were implemented and
released in prior tagged versions of this repository (see git history
and release notes for dates, starting 2026-04).

This document describes the mechanisms Ultraspan implements and the
specific problems they solve, so the behaviour is documented
independently of the source tree. It is written for a technically
competent reader who has not read the code.

### Component structure

The project ships four components. The mechanisms described below
live in the components noted:

- **`ultraspan`** — a Bash script, the CLI and orchestration layer.
  Implements: span/perp-monitor canvas composition (§8), Cinnamon
  background-schema detection and write (§7), video-daemon launch
  and signal plumbing (§4–§5), the GUI/applet coordination patterns
  in §10.
- **`ultraspan-gui`** — a Python GTK4/libadwaita settings GUI.
  Implements: the settings window, the Video tab, the right-click
  popup (§9, §10), the Sound dialog, and the focus-loss grace policy
  (§10).
- **`lightning-bug`** — a Rust daemon (crate
  `code-named_lightning-bug/`, libmpv via `libmpv-sys`). Implements:
  the X11 desktop-type video windows (§3), the per-monitor crop
  distribution (§2), the audio policy and volume-per-instance loops
  (§4, §5), the loop fallback (§6), and the `WM_PROTOCOLS` /
  `_NET_WM_*` property management (§3).
- **`ultraspan@hisovereign`** — a Cinnamon panel applet, JS.
  Implements the panel-side toggles and the launcher for the GUI.

When the text says "the daemon" it refers to `lightning-bug`. When
it says "the GUI" it refers to `ultraspan-gui`. "The script" is
`ultraspan`.

Companion project: **Fade-Monitors** (multi-monitor brightness dimming)
— https://github.com/hisovereign/Fade-Monitors. Shared coordination
patterns are described in §10.

---

## 1. The problem

A desktop with N monitors arranged in a rectangle of width `total_w`
and height `total_h` (the "span") should show one video as a
continuous image across the whole span. A naive implementation runs N
mpv instances, one per monitor, each playing the same file scaled to
its own display. That has two problems:

1. **N× decode cost.** Each instance decodes the whole file even
   though only 1/N of it is visible per monitor.
2. **Audible drift.** Each mpv instance locks to its own monitor's
   refresh rate (`video-sync=display-resample`), so if monitors run
   at different refresh rates (e.g. 60.000 Hz and 59.94 Hz) the
   instances' audio clocks diverge over minutes and the same track
   doubles audibly.

Ultraspan instead decodes **once** and distributes the frames across
N windows, each showing its own slice of the video.

---

## 2. Span mode — single decode, per-monitor crop

**Span rectangle.** From `xrandr --listmonitors`, the daemon computes a
bounding box: `min_x`, `min_y`, and
`total_w = max(mon.x + mon.w) - min_x`,
`total_h = max(mon.y + mon.h) - min_y`.

**Per-monitor crop.** For monitor `i` with rectangle
`(x_i, y_i, w_i, h_i)`, the slice of the video that should appear on
that monitor is:

    crop_x = (x_i - min_x) / total_w * video_w
    crop_y = (y_i - min_y) / total_h * video_h
    crop_w = w_i / total_w * video_w
    crop_h = h_i / total_h * video_h

Each value is clamped so the crop rectangle stays inside
`[0, video_w] × [0, video_h]` — if `crop_x + crop_w > video_w` then
`crop_x = video_w - crop_w`, and likewise for `y`/`h`. Without the
clamp, a monitor whose right edge sits at the span's right edge would
produce a crop whose right edge extends past the video, which mpv
clamps by scaling instead of cropping, distorting the picture.

**Per-window ffmpeg filter.** The crop is passed to mpv as a `vf`
string:

    crop=crop_w:crop_h:crop_x:crop_y,scale=w_i:h_i

so mpv crops the requested region and force-scales it to the
monitor's exact resolution. Because the crop rectangle is derived from
the same `total_w × total_h` frame that mpv decoded, a pixel at the
seam between monitors maps to the same source pixel in both windows —
the video is continuous.

This is distinct from per-monitor mode (`--per-monitor`), where each
monitor has its own file and no crop is computed.

---

## 3. Window placement on X11

Each video window is a normal X11 `InputOutput` window with properties
set at creation time, before map:

- `_NET_WM_WINDOW_TYPE = _NET_WM_WINDOW_TYPE_DESKTOP`
- `_NET_WM_STATE = { _NET_WM_STATE_BELOW, _NET_WM_STATE_STICKY,
  _NET_WM_STATE_SKIP_TASKBAR, _NET_WM_STATE_SKIP_PAGER }`
- `_MOTIF_WM_HINTS = { decorations: 0 }`
- `WM_CLASS = "lightning-bug"` (shared across all N windows so the
  panel groups them into one entry)
- `WM_NORMAL_HINTS` = position + size matching the monitor rectangle

After `map_window`, the daemon re-applies geometry via
`_NET_MOVERESIZE_WINDOW` and `configure_window`, then re-asserts
`_NET_WM_STATE`. Re-assertion is necessary because some WMs
(notably Cinnamon/Muffin) drop `SKIP_TASKBAR`/`SKIP_PAGER` when the
window type is changed after map; setting the type **before** map
avoids the transient-window state entirely.

mpv is embedded via `mpv_set_property_int64(mpv, "wid", wid)` before
`mpv_initialize`. mpv then renders directly into the X11 window.

---

## 4. Audio policy — first instance plays, rest are silent

By default only the first video window has audio enabled; the
remaining N−1 instances have `aid=no`. This eliminates the audible
drift described in §1 without touching the video pipeline.

- Startup: for each instance `i`, `aid = "auto"` if `i == 0` and
  `video_all_audio == false`, else `aid = "no"`.
- Live toggle: `SIGRTMIN+3` — the daemon re-reads `video_all_audio`
  from `~/.config/ultraspan/config` and re-applies the per-instance
  `aid`.

When `video_all_audio` is enabled and multiple instances share a file
at different monitor refresh rates, the instance-level `video-sync`
property is switched to `"audio"` (video follows audio) instead of
`"display-resample"`. `display-resample` is what produces the audible
divergence (video locked to display; audio resampled); `"audio"`
instead aligns each instance's audio clock to its audio device, and
over typical desktop lifetimes drift stays below audibility.

---

## 5. Volume applied to every instance

Volume changes arrive via `SIGRTMIN+2` from the GUI (or a manual
`kill -SIGRTMIN+2`). The handler reads `video_volume` from
`~/.config/ultraspan/config` and applies
`set_mpv_property_int64(v.mpv, "volume", vol)` to **every** instance,
not just the first. In span mode all instances play the same track
(if `video_all_audio=false`, only one has audio; the rest are no-ops),
and in per-monitor mode each instance has its own audio, so the
per-instance loop is the only correct behaviour.

---

## 6. Loop

`loop-file=inf` is set on every instance.

On GTK 4.18 / GStreamer (observed on Cinnamon 6.8 / Mint 27),
`Gtk.MediaFile.set_loop(True)` does not loop the GUI's background
media — `notify::ended` does not fire, and `get_timestamp()` stays at
the file duration after end-of-stream. The GUI therefore polls
`get_ended()` / `get_timestamp() >= get_duration()` every 100 ms and
restarts via `seek(0); set_playing(True)` only if a full video length
has elapsed since the previous restart (a `dur * 1.05` guard), to
avoid a stuck timestamp triggering a restart every tick.

---

## 7. Cinnamon 6.8 background schema

Cinnamon's `org.cinnamon.desktop.background` schema changed between
6.6 and 6.8: `picture-uri` + `picture-options` were replaced by
`background-mode` (enum: `independent` / `mirror` / `spanned`) and
`picture-uri-list` (an array of per-output entries). Writing the
legacy keys on Cinnamon 6.8 is treated as an import: the new schema
is populated, then `background-mode` is set to `mirror` — which
causes "the whole collage mirrored on every monitor" in per-monitor
mode and "same image on every monitor" in span mode.

Ultraspan detects the schema at runtime by:

    gsettings list-keys org.cinnamon.desktop.background \
        | grep -qx background-mode

and branches. On the new schema it writes `background-mode=spanned`
and a one-element `picture-uri-list` containing
`{ picture-uri: file://…, picture-options: 'zoom', … }`. On the old
schema it writes `picture-uri` and `picture-options=spanned` as
before. The same branch is applied to both the single-image and
per-monitor-canvas write paths.

---

## 8. Per-monitor and mixed-media canvas compositing

For per-monitor (N different images) and mixed (each monitor is an
image, a video, or `none`), the daemon builds one canvas of
`total_w × total_h` and composites each monitor's processed image
onto its rectangle, then sets the canvas as the spanned background.

**ImageMagick 7 grayscale inheritance.** The canvas starts as
`xc:#000000`. Under ImageMagick 7, `xc:#000000` is optimized to a
single-channel grayscale image; when subsequent colour images are
composited onto it, IM7 inherits the base image's grayscale colours
and the composite output loses colour. The pipeline forces the canvas
to 8-bit RGBA at every write using the `PNG32:` filename prefix
(`magick -size WxH xc:#000000 PNG32:canvas.png`), and likewise for
every `-composite` output. `PNG32:` forces 8-bit RGBA output
regardless of apparent content; `-type TrueColor` alone does not
(IM7 still optimizes to grayscale).

**Crop-to-area per monitor.** Each image is processed to the monitor
rectangle before compositing. In `zoom` mode the image is
`-resize WxH^ -gravity center -extent WxH`; in `fit` mode
`-resize WxH`; in `center` mode resized to a centred fraction of the
area. For `fit` and `center` with `bg_type=blur`, the canvas
background is a blurred, zoom-cropped copy of the same image; with
`bg_type=solid` it is the configured colour.

---

## 9. Popup positioning on X11

The right-click menu is a GTK window created at the mouse position.
GTK 4 has no client-side "place this window at (x, y) before mapping"
API on X11; the window is mapped at the WM's chosen position and then
moved with `xdotool windowmove`. On Cinnamon 6.8 / Muffin 6.x the gap
between map and move is visible as a flash at the default position,
and the WM briefly shows a taskbar entry for the menu.

Solution:

1. `win.realize()` — creates the X11 window without mapping.
2. `xdotool search --pid <self>`, retrying every 30 ms until the wid
   appears.
3. `xdotool windowmove <wid> x y` — moves the still-unmapped window.
4. `xprop -set _NET_WM_STATE SKIP_TASKBAR,SKIP_PAGER`.
5. `xprop -set _NET_WM_WINDOW_TYPE _NET_WM_WINDOW_TYPE_POPUP_MENU`.
6. `win.present()` — maps at the correct position with no flash.
7. `win.set_opacity(1)` in the idle loop — reveals.

If `realize` does not produce a wid within 20 attempts (older WMs
where the mapping order differs), it falls back to map-then-move.

---

## 10. Shared coordination patterns

The following patterns are common to Ultraspan and its companion
project Fade-Monitors. They are described in this project's context;
the companion project documents the same patterns for its own
mechanisms.

**Config as a flat KEY=VALUE file.** `~/.config/ultraspan/config` is
the source of truth. The GUI writes it; the daemon reads it. No IPC
except a single "reload" flag file whose mtime triggers a re-read.

**Reload via flag file.** GUI edits touch a flag file. The daemon
polls the flag; when present, it reads the config fresh. This avoids
the complexity of a socket API for the common "change one setting"
case.

**Status via JSON snapshot + periodic poll.** The daemon writes a
JSON status file (`~/.fade_mouse.status.json` in the companion; the
GUI reads status via logs in this project). The GUI reads it on a
`GLib.timeout_add(2000, ...)` tick.

**Toggle files.** Boolean state files (`~/.fade_mouse_enabled`,
`~/.idle_dim_enabled` in the companion). Presence means on or off;
exact polarity differs per file (historical). The GUI can create or
delete the file without involving the daemon; the daemon polls
existence.

**Transient popup via systemd-run.** The popup runs inside
`systemd-run --user --no-block`. Because the default
`KillMode=control-group` kills subprocess children when the popup's
main process exits, the popup never spawns long-lived children via
`subprocess.Popen`; instead it sends signals directly via `os.kill`
(synchronous syscall completes before the cgroup is torn down). This
project uses that for `stop-video` (SIGTERM to the daemon PID);
companion uses it for toggles (SIGRTMIN+N).

**Focus-loss-with-grace.** On Cinnamon/Muffin, a popup window of type
`_NET_WM_WINDOW_TYPE_POPUP_MENU` briefly loses focus after map and
may or may not regain it. A focus-loss handler waits 500 ms on
initial activation before treating focus loss as an off-click; after
500 ms of stable activation, focus loss quits immediately. A separate
`app._dialog_open` flag suppresses quit while a modal dialog is open
(dialog taking focus = popup losing focus, not a user off-click).

---

## 11. What is claimed

Prose summary of the mechanisms the author considers the specific
contributions of this project (not claim language):

1. **Per-monitor crop distribution of a single decoded frame** across
   N windows, computed from the monitor rectangle's position and
   extent inside the span bounding box, with edge clamping. (§2)
2. **Per-instance audio policy** in a multi-window single-video setup:
   first instance audio enabled, others `aid=no`, togglable live via
   a signal-driven re-application. (§4)
3. **Runtime schema detection** for the Cinnamon background settings:
   checking `gsettings list-keys` for `background-mode` to branch
   between legacy and new schema writes. (§7)
4. **A per-monitor canvas pipeline that forces 8-bit RGBA at every
   intermediate write** (`PNG32:`) to prevent ImageMagick 7 from
   optimizing `xc:#000000` to grayscale and inheriting grayscale into
   composites. (§8)
5. **Positioning a GTK 4 popup before mapping** by combining
   `realize()`, `xdotool search --pid`, `windowmove`, and
   `_NET_WM_WINDOW_TYPE_POPUP_MENU` before `present()`. (§9)
6. **A focus-loss-with-grace policy** for a transient popup: wait
   500 ms on initial activation before treating focus loss as an
   off-click, then quit immediately. (§10)
7. **Signal-based stop from a transient systemd unit**: sending
   `SIGTERM` via `os.kill` to bypass `KillMode=control-group` reaping
   of subprocess children. (§10)

---

*This document is maintained alongside the source code. The git log
for this file, the tagged release notes, and the public repository
provide the dated record of disclosure.*
