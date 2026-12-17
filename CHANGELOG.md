# Changelog

## [Unreleased]

- `MUTE=1` replaces all sound with silence; the stream keeps a silent audio track.

## [0.2.0] - 2026-12-17

- GPU order: integrated graphics are tried first, then dedicated cards (NVIDIA, then other
  Intel/AMD cards), then software. Previously NVIDIA came first. The log labels each GPU
  found as integrated or dedicated.
- Live segments are kept in RAM by default (`/dev/shm/hls`), so the `--tmpfs` extra parameter
  is no longer needed. `HLS_DIR` moves them, for example `HLS_DIR=/tmp/hls` to use disk. The
  log says where they are and warns when there is too little room.

## [0.1.0] - 2026-12-17

First release.

- Live HLS slideshow of pictures and videos from a mounted folder: H.264 High / AAC-LC,
  2-second MPEG-TS segments, served with a player page (hls.js bundled).
- Encoders: VA-API (Intel, AMD), NVENC (NVIDIA), OpenH264 software fallback; automatic
  selection with a test encode per device, `GPU` to pin one.
- Settings via environment variables or options: `MEDIA`, `DELAY`, `SHUFFLE`, `RECURSIVE`,
  `SORT`, `ENCODER`, `GPU`, `RESOLUTION`, `FPS`, `CAPTION`, `PORT`.
- Captions with `%f %n %u %l %w %h %%`; EXIF orientation; animated GIFs.
- Skips undecodable files, picks up new files on the next pass, "No media found" slide.
- Watchdog (exit after 30 s without a segment), Docker `HEALTHCHECK` (`--healthcheck`).
- CI (format, clippy, tests, image smoke test) and a tag-driven release that publishes
  `ghcr.io/rgathub/aesthete`.
- Docker image (Debian bookworm-slim, non-root, LGPL FFmpeg 7.1.1), compose files for
  Intel/AMD and NVIDIA.
