# syntax=docker/dockerfile:1
#
# aesthete build. Stages:
#   ffmpeg  - LGPL FFmpeg 7.1 built from source into /opt/ffmpeg
#   dev     - ffmpeg + Rust toolchain; used by docker-compose.dev.yml
#   build   - release binary
#   runtime - slim image that is shipped
#
# Licence: FFmpeg is configured WITHOUT --enable-gpl and --enable-nonfree;
# a build-time check below fails the image if either slips in.
#
# Sources and versions (pinned):
#   FFmpeg            n7.1.1   (built from source, LGPL-2.1+)
#   OpenH264          v2.4.1   (built from source, BSD-2-Clause)
#   nv-codec-headers  n12.2.72.0 (headers only, MIT)
#   libva, dav1d, libwebp, freetype: Debian bookworm packages
#     (libva-dev 2.17 MIT, libdav1d-dev 1.0 BSD-2, libwebp-dev 1.2.4 BSD-3,
#      libfreetype-dev 2.12 FTL/GPLv2 dual - used under FTL, libharfbuzz-dev 6.0 MIT
#      - drawtext needs both since FFmpeg 6.1). None is GPL-only,
#     so distro packages are used for speed instead of building from source.

ARG DEBIAN_IMAGE=debian:bookworm-slim

FROM ${DEBIAN_IMAGE} AS ffmpeg
ARG FFMPEG_VERSION=n7.1.1
ARG OPENH264_VERSION=v2.4.1
ARG NVCODEC_VERSION=n12.2.72.0
RUN apt-get update && apt-get install -y --no-install-recommends \
        ca-certificates git build-essential pkg-config nasm meson ninja-build \
        libva-dev libdav1d-dev libwebp-dev libfreetype-dev libharfbuzz-dev \
    && rm -rf /var/lib/apt/lists/*
WORKDIR /build
RUN git clone --depth 1 --branch ${NVCODEC_VERSION} https://github.com/FFmpeg/nv-codec-headers.git \
    && make -C nv-codec-headers install PREFIX=/opt/ffmpeg
RUN git clone --depth 1 --branch ${OPENH264_VERSION} https://github.com/cisco/openh264.git \
    && make -C openh264 -j"$(nproc)" PREFIX=/opt/ffmpeg install-shared
RUN git clone --depth 1 --branch ${FFMPEG_VERSION} https://git.ffmpeg.org/ffmpeg.git \
    && cd ffmpeg \
    && PKG_CONFIG_PATH=/opt/ffmpeg/lib/pkgconfig ./configure \
        --prefix=/opt/ffmpeg \
        --enable-shared --disable-static \
        --enable-vaapi --enable-nvenc \
        --enable-libopenh264 --enable-libdav1d --enable-libwebp --enable-libfreetype --enable-libharfbuzz \
        --disable-doc \
        --extra-ldflags=-Wl,-rpath,/opt/ffmpeg/lib \
    && make -j"$(nproc)" && make install \
    && cd .. && rm -rf ffmpeg openh264 nv-codec-headers
ENV PATH=/opt/ffmpeg/bin:$PATH \
    LD_LIBRARY_PATH=/opt/ffmpeg/lib \
    PKG_CONFIG_PATH=/opt/ffmpeg/lib/pkgconfig
# Licence and encoder checks: fail the build on GPL/nonfree, or a missing encoder.
RUN if ffmpeg -hide_banner -buildconf | grep -E 'enable-(gpl|nonfree)'; then \
        echo "FFmpeg build is not LGPL" >&2; exit 1; fi \
    && enc="$(ffmpeg -hide_banner -encoders)" \
    && for e in h264_vaapi h264_nvenc libopenh264; do \
        echo "$enc" | grep -q " $e " || { echo "missing encoder $e" >&2; exit 1; }; \
        echo "encoder ok: $e"; done \
    && ffmpeg -hide_banner -filters | grep -q " drawtext " \
    || { echo "missing filter drawtext" >&2; exit 1; }

FROM ffmpeg AS dev
RUN apt-get update && apt-get install -y --no-install-recommends \
        curl clang libclang-dev fonts-dejavu-core \
    && rm -rf /var/lib/apt/lists/*
ENV RUSTUP_HOME=/usr/local/rustup CARGO_HOME=/usr/local/cargo \
    PATH=/usr/local/cargo/bin:/opt/ffmpeg/bin:$PATH
RUN curl -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal \
        --default-toolchain stable --component clippy,rustfmt \
    && chmod -R a+w $RUSTUP_HOME $CARGO_HOME
WORKDIR /src

# Release build of the server.
FROM dev AS build
COPY Cargo.toml Cargo.lock ./
COPY src src
COPY web web
RUN cargo build --release --locked && strip target/release/aesthete

# Runtime: Debian slim + LGPL FFmpeg shared libraries + VA-API drivers.
#   Intel: intel-media-va-driver (iHD, the free build from Debian main)
#   AMD:   mesa-va-drivers
#   NVIDIA: libcuda/libnvidia-encode are injected by the NVIDIA container
#           runtime (NVIDIA_DRIVER_CAPABILITIES=video,compute); none are shipped.
FROM ${DEBIAN_IMAGE} AS runtime
RUN apt-get update && apt-get install -y --no-install-recommends \
        libva2 libva-drm2 libva-x11-2 libva-wayland2 libdrm2 \
        intel-media-va-driver mesa-va-drivers \
        libdav1d6 libwebp7 libwebpmux3 libwebpdemux2 libfreetype6 libharfbuzz0b \
        fonts-dejavu-core \
    && rm -rf /var/lib/apt/lists/*
COPY --from=ffmpeg /opt/ffmpeg/lib /opt/ffmpeg/lib
RUN rm -rf /opt/ffmpeg/lib/pkgconfig /opt/ffmpeg/lib/*.a
COPY --from=build /src/target/release/aesthete /usr/local/bin/aesthete
ENV LD_LIBRARY_PATH=/opt/ffmpeg/lib \
    NVIDIA_DRIVER_CAPABILITIES=video,compute \
    RUST_LOG=info
# Licence check repeated on the shipped libraries, and every library resolves.
RUN --mount=type=bind,from=ffmpeg,source=/opt/ffmpeg/bin/ffmpeg,target=/tmp/ffmpeg \
    if /tmp/ffmpeg -hide_banner -buildconf | grep -E 'enable-(gpl|nonfree)'; then \
        echo "FFmpeg build is not LGPL" >&2; exit 1; fi \
    && if ldd /usr/local/bin/aesthete /opt/ffmpeg/lib/*.so* | grep 'not found'; then \
        echo "missing runtime library" >&2; exit 1; fi
# Non-root user; `video`/`render` give access to /dev/dri (compose adds the
# host's render GID with group_add when it differs).
RUN groupadd -f render \
    && useradd --system --uid 1000 --no-create-home --shell /usr/sbin/nologin \
        --groups video,render aesthete \
    && mkdir -p /tmp/hls && chown aesthete:aesthete /tmp/hls
USER aesthete
# /tmp/hls holds only a few seconds of segments; mount it as tmpfs
# (compose: `tmpfs: [/tmp/hls]`) so they never touch disk.
VOLUME /media
EXPOSE 8080
HEALTHCHECK --interval=30s --timeout=5s --start-period=60s --retries=3 \
    CMD ["/usr/local/bin/aesthete", "--healthcheck"]
ENTRYPOINT ["/usr/local/bin/aesthete"]
