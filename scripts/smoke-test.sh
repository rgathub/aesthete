#!/usr/bin/env bash
# Smoke-tests a built runtime image: generates two pictures and a short video
# with the dev image's FFmpeg, runs the server with the software encoder, and
# checks the playlist, one segment, the player page, the health status and that
# the container stops when asked.
#
#   scripts/smoke-test.sh <runtime-image> <dev-image>
set -euo pipefail

IMAGE=${1:?runtime image}
DEV_IMAGE=${2:?dev image}
NAME=aesthete-smoke-$$
PORT=${SMOKE_PORT:-18080}
MEDIA=$(mktemp -d)

cleanup() {
    docker rm -f "$NAME" >/dev/null 2>&1 || true
    rm -rf "$MEDIA"
}
trap cleanup EXIT

docker run --rm -v "$MEDIA:/out" --entrypoint bash "$DEV_IMAGE" -c '
    ffmpeg -hide_banner -loglevel error -f lavfi -i testsrc2=size=1280x720 -frames:v 1 /out/a.jpg &&
    ffmpeg -hide_banner -loglevel error -f lavfi -i smptebars=size=640x960 -frames:v 1 /out/b.png &&
    ffmpeg -hide_banner -loglevel error -f lavfi -i testsrc2=size=640x360:rate=25 \
        -f lavfi -i sine=frequency=440:sample_rate=44100 -t 3 \
        -c:v mpeg4 -c:a aac -shortest /out/c.mp4 &&
    chmod -R a+rwX /out'

docker run -d --name "$NAME" -p "$PORT:8080" \
    -v "$MEDIA:/media:ro" -e ENCODER=software -e DELAY=3 \
    --health-interval=5s --health-start-period=20s \
    "$IMAGE" >/dev/null

fail() {
    echo "smoke test failed: $*" >&2
    docker logs "$NAME" 2>&1 | tail -n 50 >&2
    exit 1
}

for _ in $(seq 1 60); do
    status=$(docker inspect -f '{{.State.Health.Status}}' "$NAME" 2>/dev/null || echo missing)
    running=$(docker inspect -f '{{.State.Running}}' "$NAME" 2>/dev/null || echo false)
    [ "$running" = true ] || fail "container stopped"
    [ "$status" = healthy ] && break
    sleep 2
done
[ "$status" = healthy ] || fail "container not healthy (status: $status)"

base="http://127.0.0.1:$PORT"
playlist=$(curl -fsS "$base/live.m3u8") || fail "playlist not served"
grep -q '^#EXTM3U' <<<"$playlist" || fail "playlist is not HLS"
segment=$(grep -m1 '\.ts$' <<<"$playlist") || fail "playlist lists no segments"
curl -fsS -o "$MEDIA/seg.ts" "$base/$segment" || fail "segment $segment not served"
[ "$(head -c1 "$MEDIA/seg.ts" | od -An -tx1 | tr -d ' ')" = 47 ] || fail "segment is not MPEG-TS"
curl -fsS "$base/" | grep -q '<video' || fail "player page not served"

# A server that ignores SIGTERM is killed after the timeout, with exit code 137.
docker stop -t 10 "$NAME" >/dev/null || fail "docker stop failed"
code=$(docker inspect -f '{{.State.ExitCode}}' "$NAME")
[ "$code" = 0 ] || fail "exit code $code after docker stop"

echo "smoke test passed: healthy, $segment served, stopped cleanly"
