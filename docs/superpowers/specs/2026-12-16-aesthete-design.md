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
- FFmpeg built LGPL only: no libx264/libx265; H.264 via VA-API, NVENC, or an LGPL software
  encoder (OpenH264 or FFmpeg's built-in options).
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
- Optional caption line (file name and/or a format string like fehrust's `--info`), burned in.
- When the list ends it starts again (reshuffled if shuffling).
- New, changed and deleted files are picked up on the next pass; files that fail to decode are
  logged and skipped.

**Encoding**
- `ENCODER=auto|vaapi|nvenc|software`. Auto tries the hardware present and falls back to
  software; the choice is logged at start-up.
- Encoded once for all screens.

**Configuration**
- Environment variables (and matching command-line options): `MEDIA` (default `/media`),
  `DELAY`, `SHUFFLE`, `RECURSIVE`, `SORT`, `ENCODER`, `RESOLUTION`, `FPS`, `CAPTION`, `PORT`.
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
