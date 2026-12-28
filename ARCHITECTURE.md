# Architecture

aesthete turns a folder of pictures and videos into one live HLS stream. Every screen that
watches it gets the same show. This document covers how the pieces fit together and why.
[README.md](README.md) covers settings and deployment, and [CONTRIBUTING.md](CONTRIBUTING.md)
covers the development workflow.

## Goals that shape the design

- **One shared stream.** The server encodes the show once. Screens are plain HLS clients
  (browsers, TVs, VLC), so a screen needs no app and the server keeps no per-viewer state.
- **Runs unattended for months.** Nothing a file, a disk or a client does may stop the
  stream. Failures are skipped and logged; only a broken encoder or muxer is fatal. A
  watchdog and the Docker health check restart a stuck process.
- **Read-only on the network.** The HTTP server serves fixed files. No endpoint takes input
  or changes the show.
- **LGPL only.** FFmpeg is built from source without GPL or non-free parts. Software H.264
  comes from OpenH264, and the Docker build fails if a GPL part slips in.

## Process overview

```
                    ┌──────────────┐  items   ┌──────────────┐
   /media ────────► │ scanner      │ ───────► │ show loop    │  (main thread)
   (read-only)      │ (own thread) │          │  paces output│
                    └──────────────┘          │  to wall time│
                                              └──────┬───────┘
                                    one source per   │  frames + audio chunks
                                    item, on its ──► │  (no timestamps)
                                    own thread       ▼
                                              ┌──────────────┐
                                              │ sink         │  one encoder + hls muxer
                                              │ owns all PTS │  for the process lifetime
                                              └──────┬───────┘
                                                     │ live.m3u8 + live<N>.ts
                                                     ▼
                                              /dev/shm/hls (tmpfs)
                                                     │
                       ┌──────────────┐  reads       │        ┌──────────────┐
   screens ◄─────────► │ HTTP server  │ ◄────────────┘        │ watchdog     │ exits if no
   (LAN, port 8080)    │ thread/conn  │                       │ (own thread) │ new segment
                       └──────────────┘                       └──────────────┘ for 30 s
```

`main.rs` sets this up in order:

1. Block the stop signals and start the thread that waits for them (`signals.rs`), before
   any other thread exists.
2. Parse the configuration.
3. Choose an encoder by running a test encode for each candidate.
4. Create the segment folder, check its free space, and write its path to a note file for
   the health check.
5. Open the sink.
6. Start the HTTP server and the watchdog.
7. Run the show loop on the main thread, forever.

## Modules

| Module | Role |
|--------|------|
| `config.rs` | Settings. Each is a clap argument that can also come from an environment variable (`MEDIA`, `DELAY`, `SHUFFLE`, `RECURSIVE`, `SORT`, `ENCODER`, `GPU`, `RESOLUTION`, `FPS`, `CAPTION`, `PORT`, `HLS_DIR`, `MUTE`, `PASSWORD`). |
| `scanner.rs` | Walks the media folder, and decides from the file extension whether each item is a picture or a video. |
| `show.rs` | The show loop: ordering, pacing, audio alignment, skipping and placeholders. |
| `source.rs` | Decodes one item into output-ready frames and audio. |
| `exif.rs` | Reads the EXIF orientation tag from a picture file's bytes. |
| `caption.rs` | Expands the `CAPTION` template for one item: path, file name, position and count in the pass, and the source size. |
| `sink.rs` | The single long-lived encoder and HLS muxer. |
| `encoder.rs` | Encoder candidates and the shared H.264 encoder setup. |
| `server.rs` | The read-only HTTP server. |
| `storage.rs` | Reports where segments are stored and how much room is left. |
| `signals.rs` | Exits at once on SIGTERM or SIGINT, which `docker stop` relies on. |
| `watchdog.rs` | The in-process stall detector and the `--healthcheck` probe. |

## The show loop (`show.rs`)

The loop repeats in passes:

1. Wait for a scan. A scan runs on its own thread, so a large or networked library never
   stalls the stream. If the scan takes longer than 500 ms, a one-second "Scanning media…"
   placeholder plays while the loop waits.
2. If the folder holds nothing, play a "No media found" placeholder for 60 s, then scan
   again.
3. Order the items by `SORT`, or shuffle them. With shuffle on, the item that just played
   is kept from playing again first in the next pass.
4. Start the scan for the next pass, then play each item of this one in turn.
5. If no item in the pass played, show a "No playable media" placeholder for 60 s instead
   of rescanning in a tight loop.

Each item is opened as a source on a loader thread of its own, which passes its chunks to
the loop through a queue of 8. When an item fails to open or
decode, it is logged and skipped. Only `SinkFailed`, an encoder or muxer error, ends the
loop, and then the process exits so that Docker restarts it.

**Pacing.** The loop counts the video frames it has written. Before writing each frame,
it waits until that frame is at most one segment (2 s) ahead of wall time. The `Clock`
trait supplies the time, so tests can run the loop on a simulated clock.

**Slow disks.** A read from a saturated disk or a lost network share can block for minutes,
and nothing can interrupt it. The loop therefore never reads media itself. When the next
chunk is late and the 2 s lead is used up, it repeats the frame on screen, with silence, in
step with wall time. An item that delivers nothing for 60 s is skipped, and its thread is
left to finish by itself; until it does, later passes skip that file at once. At most 4 such
threads may be left over; after that the loop holds the picture until one of them returns.

**Audio alignment.** Video and audio arrive from a source in whatever order the decoder
produces them. The loop keeps the audio sample count within one 1024-sample chunk of the
video frame count:

- Audio that arrives too far ahead is queued, up to about one second, and released as the
  video catches up.
- A gap in the audio is filled with silence.
- At the end of each item, queued audio past the item's last frame is dropped, and silence
  pads the audio up to the video.

As a result, every item, including a picture with no sound, leaves the stream with audio
and video in step. `MUTE=1` replaces source audio with silence but keeps the audio track.

## Sources (`source.rs`)

A source yields `Chunk::Video` and `Chunk::Audio` values in a fixed output format. It
never sets timestamps.

- **Video:** yuv420p frames of exactly `RESOLUTION`, at `FPS`. An FFmpeg filter graph
  scales each frame to fit, keeping its aspect ratio (including non-square pixels), and
  pads it with black. The graph also draws the caption with `drawtext`. The caption text
  is escaped for both the filter graph and `drawtext`, and expansion is off, so a file name
  can't inject filters or format codes.
- **Audio:** 48 kHz stereo planar f32, in 1024-sample chunks, via `aresample` and `aformat`.

There are two kinds of source:

- **Pictures** are decoded once and held on screen for `DELAY` seconds. EXIF orientation
  and display matrices are applied. Animated pictures play their frames, within a memory
  budget. HEIF/HEIC files stored as tile grids, as phones save them, are assembled tile by
  tile into one canvas.
- **Videos** are decoded with their sound, and play to the end.

**Limits on untrusted media.** Every decoder gets the same pixel limit: a header check
against `MAX_PICTURE_PIXELS` (100 MP), plus FFmpeg's own `max_pixels` before it allocates.
HEIF grids are also checked by `check_grid_tiles`: at most 1024 tiles, totalling no more
than `MAX_PICTURE_PIXELS`. File reads by the metadata parsers are capped, and their
parsing is bounds-checked.

## The sink (`sink.rs`) and encoders (`encoder.rs`)

The sink is one H.264 encoder, one AAC encoder (128 kb/s) and one FFmpeg `hls` muxer, all
opened once at start-up. Because nothing is reopened between items, the stream is
continuous across them.

**The sink owns all timestamps.** Video PTS counts frames in units of 1/`FPS`. Audio PTS
counts samples in units of 1/48000. Sources and the show loop never set timestamps, so the
timestamps of the decoded media can't break the output.

HLS settings:

- **Segments:** 2-second MPEG-TS segments; the playlist lists 6 of them.
- **Keyframes:** every segment starts with a keyframe: the GOP is 2 s, closed, with no
  B-frames.
- **`hls_flags`:**
  - `delete_segments`: old segments are deleted as new ones are added;
  - `independent_segments`: the playlist tells players that each segment can be decoded on
    its own;
  - `temp_file`: segments are written to a temporary file, then renamed into place;
  - `discont_start`: a restarted process begins with a discontinuity tag, so open players
    accept the timestamp reset.
- **Numbering:** sequence numbers start from the Unix time (`hls_start_number_source=epoch`),
  so after a restart they continue above the old run's numbers.

Segments go to `/dev/shm/hls` by default. This is RAM-backed, so the constant rewriting
never wears a disk. `storage.rs` warns at start-up when space is low.

**Encoder choice.** `ENCODER=auto` tries the candidates in this order: integrated VA-API
GPUs, then NVENC, then dedicated VA-API GPUs, then OpenH264 in software. Each candidate
must pass a short test encode before it's chosen. VA-API retries with low-power mode
before giving up. `ENCODER=vaapi`, `nvenc` or `software` forces a single choice. Every
choice gets the same H.264 setup: high profile, level 4.1, 6 Mb/s, fixed GOP.

## HTTP server (`server.rs`)

The server uses only the standard library, with one thread per connection, and serves one
request per connection. Routes are exact:

| Path | Content |
|------|---------|
| `/` | Player page (`web/index.html`), with a Content-Security-Policy that allows only its own files and `blob:` media and workers |
| `/player.js`, `/player.css` | The page's script and style |
| `/hls.min.js` | hls.js, for browsers without native HLS |
| `/live.m3u8` | The playlist, read from the segment folder |
| `/<name>.ts` | A segment; the name must match `[A-Za-z0-9_-]+`, so a request can't leave the folder |

The web files are compiled into the binary. Every response allows any origin (CORS
`*`), so casting pages and TV apps can load the stream, and carries
`X-Content-Type-Options: nosniff`.

**Password.** With `PASSWORD` set, the same routes exist only under `/<password>/`, and
every other path is a `404` sent after 1 s, the same response as for an unknown file. The
password is in the path because that works in every player: the playlist and the page name
their files relatively, so all later requests carry it too. A cookie, a login or a query
string would not reach the segments in many players. Links in `web/` must therefore stay
relative.

**Limits on untrusted clients.** No client can hold resources for long:

- the request head is capped at 8 KB and must arrive within 10 s in total;
- each response must finish within 90 s, with a 20 s timeout on each write;
- at most 128 connections are open at once, and one address may hold at most 64 of them.

Malformed requests get `400`, other methods `405`, unknown paths `404`, and connections
over the caps `503`.

**The player page** (`web/`) plays the stream natively when the browser supports HLS, and
otherwise uses hls.js. It starts muted (browsers require this for autoplay) and has mute
and full-screen buttons. If it detects black bars in the picture, it zooms to fill the
screen. On a fatal playback error, it reloads after a short delay.

## Liveness (`watchdog.rs`)

There are two independent checks:

- **In-process watchdog.** A thread watches for the newest segment. If no new segment
  appears for 30 s, the process exits with an error, and Docker's restart policy starts a
  fresh one.
- **Docker `HEALTHCHECK`.** `aesthete --healthcheck` runs as a separate process with none
  of the server's flags. It finds the segment folder through the note file
  (`/tmp/aesthete-hls-dir`), and reports healthy while `live.m3u8` was rewritten within
  the last 30 s.

A restart is invisible to most viewers: the sequence numbers continue, and the
discontinuity tag tells players to expect the timestamp reset.

## Build and release

Everything builds in Docker (`docker/Dockerfile`). The stages are:

| Stage | Contents |
|-------|----------|
| `ffmpeg` | Debian trixie-slim (pinned by digest). It builds nv-codec-headers, OpenH264 and FFmpeg from source, each pinned to a commit, then checks that the build is LGPL and that the expected encoders and `drawtext` are present. |
| `dev` | Adds the Rust toolchain (rustup-init verified by SHA-256, with a pinned version). Used for `cargo` through `docker-compose.dev.yml`. |
| `build` | `cargo build --release --locked`, with the dependencies compiled in a layer of their own. |
| `runtime` | Debian slim with the FFmpeg shared libraries, the Intel and AMD VA-API drivers, and the binary. It runs as a non-root user in the `video` and `render` groups, with a `HEALTHCHECK`. NVIDIA libraries are not shipped: the NVIDIA container runtime mounts them in. |

GitHub Actions run five workflows; each action is pinned to a commit SHA:

- **`ci.yml`:** format, clippy and tests in the dev image, plus a runtime image build and
  `scripts/smoke-test.sh`.
- **`fuzz.yml`:** runs the fuzz targets with ClusterFuzzLite, briefly on pull requests that
  can affect them and for longer every week. ClusterFuzzLite's actions run container images
  that are tagged, not pinned.
- **`audit.yml`:** `cargo audit` of the dependencies.
- **`release.yml`:** runs on a `v*` tag. It checks that the tag matches the version in
  `Cargo.toml`, then builds, tests and smoke-tests the image with a read-only token. A
  separate job, which runs none of the project's code, publishes that exact image to
  `ghcr.io/rgathub/aesthete`, signs its build provenance and creates the GitHub release.
- **`scorecard.yml`:** scores the repository's security practices with OpenSSF Scorecard.

## Testing

Unit tests sit next to the code in each module. The show loop runs on a simulated clock.
Sources decode small generated media, and fixtures in `testdata/`. The sink tests write
real HLS output with the software encoder. The server tests make real HTTP requests on
loopback, including slow clients and oversized requests. Tests that need a VA-API or
NVIDIA GPU are marked `#[ignore]`; run them with `--ignored` on a host that has one.
The fuzz targets in `fuzz/` feed damaged requests to the HTTP server and damaged pictures
to the EXIF reader. They include those two source files directly, so they need no FFmpeg.
`scripts/smoke-test.sh` starts the runtime image with generated media, and checks the
playlist, a segment, the player page and the health status.
