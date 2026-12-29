# aesthete

[![Open Source Helpers](https://codetriage.com/rgathub/aesthete/badges/users.svg)](https://codetriage.com/rgathub/aesthete)
[![OpenSSF Scorecard](https://api.scorecard.dev/projects/github.com/rgathub/aesthete/badge)](https://scorecard.dev/viewer/?uri=github.com/rgathub/aesthete)
[![OpenSSF Best Practices](https://www.bestpractices.dev/projects/18497/badge)](https://www.bestpractices.dev/projects/18497)

A headless slideshow server. It runs in one Docker container, plays a slideshow of the
pictures and videos in a folder, and serves it as **one live HLS stream** that any number of
screens on your local network can watch: browsers, smart TVs, Fire TV, Google TV, a
Raspberry Pi.

- One shared show: every screen sees the same stream (5–10 s behind real time, not in exact sync).
- Screens need nothing special: a browser, VLC or mpv.
- Pictures and videos, with their sound, in the same show.
- H.264 encoding on Intel/AMD (VA-API) or NVIDIA (NVENC) GPUs, software fallback (OpenH264).
- Built to run unattended: files that fail to decode (or were deleted) are skipped, a slow
  disk only holds the current picture for longer, the folder is rescanned in the background
  for the next pass, and a watchdog restarts a stuck stream.
- Optional mute (`MUTE=1`) for a silent show.
- Nothing on the network can change the show: no remote, no API, no controls.

> **Testers wanted:** especially with different GPUs, NAS boxes and TVs. See [issue #21](https://github.com/rgathub/aesthete/issues/21) for what to test and how to report.

## Quick start

```sh
git clone <this repository> aesthete && cd aesthete
# Edit docker-compose.yml: replace the placeholder /path/to/your/media
# with the absolute path of your pictures/videos folder, then:
docker compose pull && docker compose up -d     # Intel/AMD or CPU only
```

`docker compose pull` fetches the released image `ghcr.io/rgathub/aesthete` (see
[Releases](#releases)). To build it yourself instead, run `docker compose up -d --build`;
that compiles FFmpeg and OpenH264 from source and takes roughly 10–30 minutes and a few GB
of build space.

Open `http://<server>:8080/` in a browser, or play `http://<server>:8080/live.m3u8` in VLC.
The first picture appears a few seconds after start-up.

The `volumes:` line in `docker-compose.yml` reads `/path/to/your/media:/media:ro`; the left
part is a placeholder for your media folder (for example `/srv/photos` or, on Unraid,
`/mnt/user/media`). It is mounted
read-only; aesthete never writes to it.

### Intel or AMD GPU (VA-API)

`docker-compose.yml` passes `/dev/dri` into the container. The image contains the Intel
(`iHD`, from Debian's free `intel-media-va-driver`) and AMD (Mesa `radeonsi`) VA-API
drivers. The container runs as a non-root user in the `video` and `render` groups; if your
host's render node belongs to a group with a different ID, add it:

```sh
stat -c %g /dev/dri/renderD128   # e.g. 105
```

and uncomment `group_add: ["105"]` in the compose file.

On a host with no `/dev/dri` (no GPU, or Docker Desktop on Windows/macOS), delete the
`devices:` entry, or compose refuses to start. `ENCODER=auto` then uses software encoding.

### NVIDIA GPU (NVENC)

Install the NVIDIA driver and the
[NVIDIA Container Toolkit](https://docs.nvidia.com/datacenter/cloud-native/container-toolkit/)
on the host (on Unraid: the *Nvidia Driver* plugin), then:

```sh
docker compose -f docker-compose.nvidia.yml pull && docker compose -f docker-compose.nvidia.yml up -d
```

This pulls the released image, as in the [Quick start](#quick-start). To build it yourself
instead, run `docker compose -f docker-compose.nvidia.yml up -d --build`.

The image ships no NVIDIA libraries: `libcuda` and `libnvidia-encode` are mounted in by the
NVIDIA container runtime, which the compose file requests with the `video` and `compute`
capabilities (plus the generic `gpu`). Without that runtime NVENC fails its test encode and aesthete falls back to the
next encoder (see the start-up log).

Both compose files cap Docker's logs at 3 × 10 MB (`logging:`).

## Unraid

Use the released image `ghcr.io/rgathub/aesthete:latest`. It is public, so Unraid pulls it
without signing in; there is nothing to build on the server. Run it in one of three ways.

**Community Applications** (recommended). The aesthete app, from
[rgathub/aesthete-unraid-template](https://github.com/rgathub/aesthete-unraid-template),
fills in the port, the GPU and every setting, with a description of each:

1. In *Apps* (Community Applications), search for **aesthete**, click *Install* and choose CPU only,
   Intel or AMD GPU, or NVIDIA GPU (needs the *Nvidia Driver* plugin).
2. Set *Media folder* to your share, for example `/mnt/user/media`.
3. With several NVIDIA GPUs, set *NVIDIA visible devices* (under *Show more settings*) to
   the UUID of the one to use, shown by the *Nvidia Driver* plugin.
4. Click *Apply*, then open the container's *WebUI*.

If you installed it with the earlier template, which had a *GPU device* field, and the
container won't start because the server has no `/dev/dri`: edit the container and remove
that field with its *Remove* button, then click *Apply*. Clearing it is not enough.

**Compose Manager plugin** (Community Applications → *Docker Compose Manager*): add a stack,
paste `docker-compose.yml` (Intel/AMD/CPU) or `docker-compose.nvidia.yml`, and replace the
placeholder `/path/to/your/media` with an absolute share path such as `/mnt/user/media`.
Relative paths like `./media` resolve inside the plugin's project folder, not your share.

**Add Container by hand / `docker run`** (*Docker → Add Container* with no template,
repository `ghcr.io/rgathub/aesthete:latest`, or the equivalent command below). Settings
that must be present:

| Setting | Value |
|---------|-------|
| Port | `8080` → container `8080` |
| Path | host `/mnt/user/media` (your share, absolute) → container `/media`, read-only |
| Restart policy | Extra parameters `--restart unless-stopped`, together with any GPU option below; without it the container stays off if aesthete stops |
| Intel/AMD GPU | Extra parameters `--device=/dev/dri` (add `--group-add <gid>` if `stat -c %g /dev/dri/renderD128` is not in the image's `video`/`render` groups) |
| NVIDIA GPU (*Nvidia Driver* plugin) | Extra parameters `--runtime=nvidia`; variables `NVIDIA_VISIBLE_DEVICES=all` (or the GPU UUID shown by the plugin) and `NVIDIA_DRIVER_CAPABILITIES=all` |

```sh
# Intel/AMD (drop --device for CPU only)
docker run -d --name aesthete --restart unless-stopped \
  -p 8080:8080 \
  -v /mnt/user/media:/media:ro \
  --device=/dev/dri \
  ghcr.io/rgathub/aesthete:latest

# NVIDIA (Unraid Nvidia Driver plugin)
docker run -d --name aesthete --restart unless-stopped \
  -p 8080:8080 \
  -v /mnt/user/media:/media:ro \
  --runtime=nvidia \
  -e NVIDIA_VISIBLE_DEVICES=all -e NVIDIA_DRIVER_CAPABILITIES=all \
  ghcr.io/rgathub/aesthete:latest
```

Replace `/mnt/user/media` with your own share. Check `docker logs aesthete | grep encoder`
to see which encoder was chosen. To update, pull the new image and recreate the container:
Unraid's Docker tab offers this when an update is available (*Apply update*), or run
`docker pull ghcr.io/rgathub/aesthete:latest` and repeat the `docker run` above after
`docker rm -f aesthete`.

## Settings

Every setting is an environment variable with a matching command-line option
(`DELAY=5` is the same as `--delay 5`).

| Variable     | Option         | Default     | Meaning |
|--------------|----------------|-------------|---------|
| `MEDIA`      | `--media`      | `/media`    | Folder of pictures and videos. |
| `DELAY`      | `--delay`      | `10`        | Seconds each picture is shown (at least 1). Videos play to the end. |
| `SHUFFLE`    | `--shuffle`    | `0`         | `1` shuffles the show; it is reshuffled on every pass. |
| `RECURSIVE`  | `--recursive`  | `1`         | `1` includes sub-folders. |
| `SORT`       | `--sort`       | `name`      | Order when not shuffling: `name` (natural: `2` before `10`), `mtime`, `none`. |
| `ENCODER`    | `--encoder`    | `auto`      | `auto`, `vaapi`, `nvenc` or `software`. |
| `GPU`        | `--gpu`        | unset       | Which GPU: a render node such as `/dev/dri/renderD129` for VA-API, or an index such as `1` for NVIDIA. |
| `RESOLUTION` | `--resolution` | `1920x1080` | Output size, `WIDTHxHEIGHT`, both even. |
| `FPS`        | `--fps`        | `30`        | Output frame rate, 1–240. |
| `CAPTION`    | `--caption`    | unset       | Caption line burned into the picture (see below). |
| `PORT`       | `--port`       | `8080`      | HTTP port inside the container. |
| `HLS_DIR`    | `--hls-dir`    | `/dev/shm/hls` | Folder for the live segments. The default is RAM (Docker's `/dev/shm`, no setup needed, uses about 10 MB); `/tmp/hls` writes them to disk instead. The log shows which, and how much room is left. |
| `MUTE`       | `--mute`       | `0`         | `1` replaces all sound with silence. The stream keeps a silent audio track, so players behave the same. |
| `PASSWORD`   | `--password`   | unset       | Serves the show only under `/<password>/` (see [Password](#password)). 8 to 128 characters: letters, digits, `_` and `-`. |

`RUST_LOG` (default `info`) sets the log level. `aesthete --help` lists the options.

### GPU selection

With `ENCODER=auto` and no `GPU`, aesthete tries integrated graphics first (built into the
CPU), then dedicated cards (NVIDIA, then other Intel/AMD cards such as Arc or Radeon), then
software. Intel graphics at PCI address `00:02.0` count as integrated; AMD graphics with
2 GB of video memory or less count as integrated (APUs); everything else is dedicated.
Within each group, render nodes are tried in name order (`renderD128`, `renderD129`, …). Each candidate must pass a
one-frame test encode; a device that is present but broken (wrong driver, NVIDIA runtime
missing) is logged and skipped. The log lists every device found and the one chosen:

```sh
docker compose logs aesthete | grep encoder
```

Only one GPU encodes: the show is encoded once for all screens, so a second GPU adds nothing.
`ENCODER=vaapi` or `nvenc` restricts the search to that kind; `GPU` pins one device.

### Captions

`CAPTION` is a template, not a command; nothing is executed. Codes:

| Code | Replaced by |
|------|-------------|
| `%f` | full path of the file (e.g. `/media/2024/beach.jpg`) |
| `%n` | file name |
| `%u` | position in the show (from 1) |
| `%l` | number of items in the show |
| `%w`, `%h` | source width and height |
| `%%` | a literal `%` |

Example: `CAPTION="%n  (%u/%l)"`.

On a phone held upright the browser page zooms in on the picture, which can cut off a caption
that sits in the black bar beside it.

## Watching

| Device | How |
|--------|-----|
| Any browser (PC, phone, smart-TV browser) | Open `http://<server>:8080/`. Safari and most TVs play HLS natively; other browsers use the bundled hls.js. Playback starts muted; move the mouse or tap to show the mute and full screen buttons. |
| VLC (desktop) | *Media → Open Network Stream* → `http://<server>:8080/live.m3u8`. |
| Fire TV | Install VLC from the Amazon Appstore → *Browsing → New stream* → `http://<server>:8080/live.m3u8`. |
| Google TV / Android TV | Install VLC from Google Play → *Browsing → Stream* → `http://<server>:8080/live.m3u8`. |
| Raspberry Pi 3 or newer | `mpv --fs --loop=inf --hwdec=auto http://<server>:8080/live.m3u8` (add it to autostart for a kiosk). |

Use the server's LAN IP address or host name, not `localhost`. The stream is H.264 High /
AAC-LC 48 kHz stereo in 2-second MPEG-TS segments, which all of the above decode in hardware.
The playlist and segments are served with `Access-Control-Allow-Origin: *`, so web players on
other addresses (casting pages, TV web apps) can load them too.

### Password

Set `PASSWORD` to put the show at an address that only people who know the password can
open. With `PASSWORD=Living_room-1`:

- browsers open `http://<server>:8080/Living_room-1/`;
- VLC, mpv and other players open `http://<server>:8080/Living_room-1/live.m3u8`.

Every other address, including `http://<server>:8080/`, answers with a plain "not found",
after a second's wait that slows down guessing. Common words and number runs can still be
guessed, so pick something longer and less obvious. The password is case-sensitive. It is part
of the address, so it works in any player that can open a link.

It keeps casual visitors on your network out, and no more than that. The connection is not
encrypted, the address stays in browser histories and players' recent lists, and changing
the password means entering the new address on every screen. Don't expose aesthete to the
internet with only a password; use a VPN, or a reverse proxy with HTTPS. A proxy's own
access log will contain the password.

## Formats

- **Pictures:** JPEG, PNG, GIF (animated GIFs animate), WebP, AVIF, BMP, TIFF, HEIC/HEIF.
  iPhone HEIC photos, stored as a grid of tiles, are assembled into the whole picture.
  Rotation is honoured from EXIF (JPEG, TIFF/DNG, PNG, WebP) and, where FFmpeg reports it,
  from HEIF/AVIF.
  Animated WebP animates. Pictures over 100 megapixels are
  skipped. RAW files (`.dng`, `.cr2`, `.nef`, `.arw`) are tried, but FFmpeg decodes only some
  DNGs; the rest are skipped with a log line.
- **Videos:** whatever the bundled FFmpeg 9.1 decodes: H.264, HEVC, VP8/VP9, AV1, MPEG-2/4
  and more, in MP4, MOV, MKV, WebM, AVI, MPEG-TS, 3GP and others. Videos without sound get
  silence; other sizes and frame rates are scaled, letterboxed and converted. Widescreen
  video with non-square pixels (DVD, DV, HDV) is shown at its real shape, and a sound format
  that changes partway through a video (TV recordings, joined clips) keeps playing.
- Files are recognised by extension; hidden files are ignored.

The folder is rescanned in the background while each pass plays, so new and deleted files
take effect on the next pass without interrupting the stream. If a scan of a very large or
network folder is still running when it is needed, a "Scanning media" slide shows until it
finishes. A file deleted before its turn is skipped. An empty or unreadable folder shows a
"No media found" slide and is rescanned every minute. With shuffle on, every pass gets a new
order and the last item of a pass is never first in the next.

## Troubleshooting

- **Black page / "cannot play":** check `http://<server>:8080/live.m3u8` returns a playlist.
  If it returns 404, the stream has not started yet; look at `docker compose logs`. With
  `PASSWORD` set, it is also 404 unless the address contains the
  [password](#password).
- **Software encoding although a GPU is present:** the log says why the device failed its
  test encode. Usual causes: `/dev/dri` not passed in, the render node's group not added
  (`group_add`), or, for NVIDIA, the container toolkit missing.
- **`too little room` warning for the segments:** they live in Docker's RAM area `/dev/shm`
  (64 MB by default). Add `--shm-size=128m` to the container, or set `HLS_DIR=/tmp/hls` to
  write them to disk instead.
- **Container keeps restarting:** the watchdog exits (code 1) when no new segment is written
  for 30 s, and `restart: unless-stopped` brings it back. Repeated restarts mean the encoder
  stalls; try `ENCODER=software` to confirm, and report the log.
- **Health status:** `docker inspect -f '{{.State.Health.Status}}' <container>` is `healthy`
  while `live.m3u8` is less than 30 s old (checked by `aesthete --healthcheck`, which follows
  the segment folder the server uses, whether set by `HLS_DIR` or `--hls-dir`).
- **A screen stalls after the container restarted:** the new run's first segments are marked
  as a discontinuity, which current players handle; if an older player stays frozen, reload
  the stream on it.
- **A file never shows:** it was skipped; search the log for `skipping`.
- **A picture stays up too long:** the log says `is slow to load` when the next file is late
  because the disk or network share is busy. A file that delivers nothing for 60 s is skipped.
- **Stuttering in software mode:** OpenH264 at 1080p30 needs a reasonably modern CPU; try
  `RESOLUTION=1280x720` or `FPS=25`.

## Building from source

Everything builds in Docker; there is no native build.

```sh
docker build --target runtime -t aesthete -f docker/Dockerfile .      # the image
docker compose -f docker-compose.dev.yml run --rm dev cargo test      # tests
```

The Dockerfile builds FFmpeg 9.1 and OpenH264 2.7.0 from source (pinned tags at the top
of `docker/Dockerfile`) and fails the build if FFmpeg was configured with `--enable-gpl` or
`--enable-nonfree`.

## Releases

Pushing a tag `vX.Y.Z` that matches the version in `Cargo.toml` runs the release workflow: it
builds and tests everything, smoke-tests the image, publishes it to the GitHub Container
Registry as `ghcr.io/rgathub/aesthete:X.Y.Z`, `:X.Y` and `:latest`, and creates a GitHub
release. The image that is published is the exact one that passed the smoke test. Only
`linux/amd64` is built. The workflows' GitHub Actions are pinned to commits and kept current
by Dependabot.

The image is public: `docker pull ghcr.io/rgathub/aesthete:latest` works without signing in.

Images released after 0.6.0 have signed build provenance, which shows that this repository's
release workflow built them. To check one with the [GitHub CLI](https://cli.github.com/), put
in the version you use:

```sh
version=0.7.0
gh attestation verify "oci://ghcr.io/rgathub/aesthete:$version" --repo rgathub/aesthete \
  --signer-workflow rgathub/aesthete/.github/workflows/release.yml \
  --source-ref "refs/tags/v$version"
```

Docker and Unraid don't check this themselves when they pull the image.

## Licence

aesthete is MIT-licensed (see `LICENSE`). The image also contains FFmpeg (LGPL-2.1-or-later,
dynamically linked, built without GPL or non-free parts), OpenH264 (BSD-2-Clause), hls.js
(Apache-2.0), DejaVu fonts and Debian packages under their own licences; see
[THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md). No x264, x265 or other GPL encoder is used.

H.264 and AAC are patent-encumbered formats. OpenH264 is built from source here, so Cisco's
patent licence for its binary releases does **not** apply; where those patents matter to you,
use a hardware encoder.
