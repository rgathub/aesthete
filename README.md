# aesthete

A headless Linux server, shipped as a Docker image, that plays one slideshow of
pictures and videos from a mounted folder and serves it as a live HLS stream to
any screen on the LAN.

Work in progress. Development happens in Docker:

    docker compose -f docker-compose.dev.yml build
    docker compose -f docker-compose.dev.yml run --rm dev cargo run

FFmpeg is built from source under the LGPL (no `--enable-gpl`/`--enable-nonfree`).
