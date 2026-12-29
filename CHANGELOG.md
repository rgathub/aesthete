# Changelog

## [Unreleased]

- The release workflow uses `action-gh-release` 3.1.1.
- Docs: the README shows the OpenSSF Best Practices badge.

## [0.7.0] - 2026-12-27

- New `PASSWORD` setting: the show is served only under `/<password>/`, which works in
  browsers, VLC, mpv and TV players alike. Every other address is a plain 404.

## [0.6.3] - 2026-12-24

- `docker stop` and `docker restart` take effect at once. Before, the server ignored the
  stop signal, so Docker waited out its timeout and then killed it.
- Docs: the README's settings for adding the container by hand on Unraid include the
  restart policy.

## [0.6.2] - 2026-12-24

- A slow or stuck disk no longer stops the stream. Each file is read and decoded on
  its own thread; while its data is late, the picture on screen is held. A file that
  delivers nothing for 60 s is skipped. Before, a read blocked for 30 s made the
  watchdog stop the server.
- Fuzz targets for the HTTP server and the EXIF orientation reader, run by GitHub
  Actions with ClusterFuzzLite.
- Docs: the README's Unraid section covers choosing CPU only, Intel/AMD or NVIDIA
  when installing from Community Applications, and removing the old *GPU device*
  field.

## [0.6.1] - 2026-12-21

- Docs: the README's Unraid section starts with installing aesthete from
  Community Applications.
- Security: released images have signed build provenance; the README shows how to
  check it with `gh attestation verify`. The release workflow builds and tests with
  a read-only token and publishes from a separate job.

## [0.6.0] - 2026-12-21

- Docs: `ARCHITECTURE.md` describes how the scanner, show loop, sources, sink,
  HTTP server and watchdog fit together, and the reasons for the main design
  choices.
- Security: the player page has a Content-Security-Policy that allows only its
  own files, and its script and style moved to `/player.js` and `/player.css`.
  Every response has `X-Content-Type-Options: nosniff`.
- Security: the HTTP server bounds the request head (8 KB, 10 s in total) and
  each response (90 s), answers malformed requests with 400, and lets one
  address hold at most 64 of its 128 connections. Videos and HEIF tile grids
  have the same pixel limit as pictures. The Docker build pins its base image,
  source commits and Rust toolchain.
- Docs: the README says `FPS` must be 1–240 and the NVIDIA setup pulls the
  released image; a stale comment in the config is gone; the old design notes
  under `docs/superpowers/` are marked as history. More unit tests for EXIF
  orientation parsing, filter escaping, the audio gate, settings parsing,
  shuffle and natural sorting.

## [0.5.0] - 2026-12-19

- The browser page has mute and full screen buttons at the bottom right. They
  fade out after 3 seconds and come back on mouse, touch or key input. The mute
  button replaces the "Click or tap to unmute" overlay.
- On screens that are not widescreen, such as a phone held upright, the browser
  page zooms past the stream's own black bars, so pictures show as large as fits.

## [0.4.0] - 2026-12-17

- FFmpeg 9.1 (from 7.1.1) with ffmpeg-next 9, OpenH264 2.7.0 (from 2.4.1),
  Debian 13 trixie as the base image (from 12 bookworm), rand 0.10 and
  walkdir 3. Animated WebP now animates. NVIDIA codec headers stay at 12.2,
  so the minimum NVIDIA driver is unchanged.

## [0.3.0] - 2026-12-17

- `MUTE=1` replaces all sound with silence; the stream keeps a silent audio track.
- The media folder is scanned in the background while the show plays, so a
  slow scan of a big or network library no longer freezes the stream or
  restarts the container; a "Scanning media" slide shows if a scan is still
  running when it is needed.
- Stalled clients time out instead of holding a connection forever, and the
  stream can be loaded from other origins (CORS).
- Players are told when a restarted container starts its timestamps again.
- Releases publish the exact image that passed the smoke test.
- Widescreen video with non-square pixels (DVD, DV, HDV) shows at its real
  shape.
- A sound format change partway through a video no longer stops it, and
  audio far ahead of its video no longer grows memory without limit.
- iPhone HEIC photos are shown whole (their tile grid is assembled).
- Rotation is read from TIFF/DNG, PNG and WebP metadata, not only JPEG.
- With shuffle on, an item no longer plays twice in a row across passes.
- The healthcheck watches the folder the server really uses, also when it
  was set with `--hls-dir`.
- Pictures over 100 megapixels are skipped instead of being decoded.
- GitHub Actions are pinned to commits and kept current by Dependabot.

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
