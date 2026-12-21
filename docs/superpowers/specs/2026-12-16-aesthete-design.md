> **Note:** this is the original design from 2026-12-16, kept for history. It may not match the current code.

# aesthete — design

## Intent

aesthete is a headless slideshow server. It runs in a Docker container (Linux base image),
plays a slideshow of pictures and videos from a media folder, and sends it as **one live
stream** that any number of screens on the local network watch: smart TVs, browsers,
Raspberry Pis, Fire TV and Google TV.

Why: the owner wants an always-on show on screens around the house, running on the home
server (Unraid) next to the media, without a Windows PC switched on. It is a separate project
from fehrust (a Windows image viewer); fehrust is not changed.

## Goals

- Standalone: one container, no Windows PC, no desktop, no UI.
- One shared show; every screen sees the same stream.
- Screens need nothing aesthete-specific: a browser, VLC or mpv.
- Pictures and videos (with their sound) in the same show.
- Hardware H.264 encoding on Intel and AMD integrated GPUs and NVIDIA GPUs, software fallback.
- Runs unattended for weeks; new files are picked up without a restart.

## Non-goals

- Any control from screens: no pause, skip, remote, or API that changes the show.
- Several channels or per-screen shows.
- Screens in exact sync, or low latency (5–10 s behind is fine).
- Running outside the local network, user accounts, TLS.
- Windows or macOS builds.

## Anti-goals

- A screen able to change what other screens see.
- Pulling GPL code into the image (it must stay LGPL-clean so it can be shared).
- A stream that silently freezes: a stuck show is worse than a skipped file.

## Constraints

- Linux base image; GPU access through Docker (`/dev/dri` for Intel/AMD VA-API,
  NVIDIA container runtime for NVENC).
- The whole image is LGPL-clean, mpv included: mpv built with `-Dgpl=false` and FFmpeg without
  `--enable-gpl` (no libx264/libx265). Distribution packages are GPL builds, so both are built
  from source in the image (the same approach fehrust uses for its Windows libmpv). *(Builder-check
  answer.)*
- Media folder mounted read-only.
- Must survive files that fail to decode, are deleted mid-show, or are huge.

## Approaches considered

1. **Linux server on mpv + FFmpeg (chosen).** One program renders each picture and video into
   a single frame sequence, encodes it on the GPU and writes HLS. Standalone and container-native.
   Costs a second codebase alongside fehrust; image decoding comes from Linux libraries, so a few
   formats (HEIC, some RAW) depend on what those libraries support.
2. fehrust on Windows renders and encodes, a container only serves the stream. Least work but
   needs a Windows PC on; rejected.
3. Port fehrust to Linux. One codebase, but effectively a rewrite of fehrust's core; rejected.

Protocol choices considered: **HLS over HTTP (chosen)** plays on every target screen;
UDP multicast (low latency, but no browsers and poor on Wi-Fi) and WebRTC (low latency in
browsers, poor on TVs and the Pi, much more code) were rejected.

## What was decided

**Output**
- Live HLS: `http://<host>:8080/live.m3u8`, H.264 video plus AAC audio, MPEG-TS or fMP4 segments
  of about 2 s, a rolling playlist of a few segments.
- `http://<host>:8080/` serves a small page that plays the stream full-screen (native HLS where
  available, otherwise bundled hls.js). No other routes change anything.
- Fixed output size, default 1920×1080 at 30 fps; pictures letterboxed on black.

**The show**
- Files from the media folder; optional recursive scan; sort by name or shuffle.
- Pictures shown for `DELAY` seconds (default 10); videos play to the end with sound.
- Silent audio between videos so the stream never has gaps.
- EXIF orientation honoured.
- Optional caption line, burned in, from a format string with fehrust's codes `%f` (path),
  `%n` (name), `%u` (position), `%l` (count), `%w`/`%h` (size), `%%`. It is not a command, so
  nothing runs per file. *(My call.)*
- When the list ends it starts again (reshuffled if shuffling).
- New, changed and deleted files are picked up on the next pass; files that fail to decode are
  logged and skipped.

**Encoding**
- Output profile: H.264 High, level 4.1, yuv420p, in MPEG-TS segments, so it plays on a
  Raspberry Pi 3 or newer, Fire TV Stick, Google TV and smart-TV browsers. Audio AAC 48 kHz
  stereo. Videos of other sizes or frame rates are scaled and padded to the output size and frame
  rate. *(My call.)*
- Software fallback is best-effort: OpenH264 built from source, at a lower bitrate. It must keep
  1080p30 running on a modern CPU but is not the target. *(My call.)*
- `ENCODER=auto|vaapi|nvenc|software`. Auto tries the hardware present and falls back to
  software; the choice is logged at start-up.
- Encoded once for all screens.
- Several GPUs: the image carries the drivers for all three vendors (Intel iHD, AMD Mesa VA-API,
  NVIDIA through the container runtime), so one image works on any of them. `GPU` picks the device:
  a render node such as `/dev/dri/renderD129` for VA-API, or an index such as `1` for NVIDIA.
  Unset, auto tries every device it can see, NVIDIA first, then VA-API in render-node order, and
  uses the first that passes the test encode. One GPU encodes at a time: the show is encoded once,
  so a second GPU would add nothing. Start-up logs every device found and the one chosen.
- "Hardware present" means a test encode succeeds at start-up; a device that is present but fails
  that test falls back to the next option, and the reason is logged. *(My call.)*

**Reliability** *(my call)*
- A watchdog checks that segments keep being written; if none for 30 s, the process exits and
  Docker's restart policy (`unless-stopped` in the example compose file) brings it back.
- The image has a `HEALTHCHECK` on the playlist's freshness.
- An empty or unreadable media folder shows a "No media found" slide and keeps the stream running,
  rescanning every minute.

**Formats** *(my call)*
- Pictures: JPEG, PNG, GIF (animated GIFs animate), WebP, AVIF, HEIC; RAW where the bundled
  libraries support it. Videos: whatever the bundled FFmpeg decodes (H.264, HEVC, VP9, AV1, MPEG-2
  and so on). The README lists them.

**Configuration**
- Environment variables (and matching command-line options): `MEDIA` (default `/media`),
  `DELAY`, `SHUFFLE`, `RECURSIVE`, `SORT`, `ENCODER`, `GPU`, `RESOLUTION`, `FPS`, `CAPTION`, `PORT`.
- Shipped with a `Dockerfile` and an example `docker-compose.yml` showing the `/dev/dri` and
  NVIDIA variants.

**Implementation language:** Rust, matching fehrust (owner's projects), linking libmpv and
FFmpeg's libraries.

## Left to the builder

- How frames get from mpv to the encoder (libmpv render API into a GPU or CPU buffer, or
  mpv's own encoding output), keeping the stream continuous across file changes.
- Segment format (TS vs fMP4), exact playlist length, and pacing so the stream stays real time.
- The base image (e.g. Debian slim) and how the LGPL FFmpeg and mpv are built or obtained.
- The exact set of supported image formats, documented in the README.
- Logging format and health reporting (a log line per file is enough).
