# syntax=docker/dockerfile:1
#
# aesthete build. Stages:
#   ffmpeg  - LGPL FFmpeg 9.1 built from source into /opt/ffmpeg
#   dev     - ffmpeg + Rust toolchain; used by docker-compose.dev.yml
#   build   - release binary
#   runtime - slim image that is shipped
#
# Licence: FFmpeg is configured WITHOUT --enable-gpl and --enable-nonfree;
# a build-time check below fails the image if either slips in.
#
# Sources and versions (pinned):
#   FFmpeg            n9.1     (built from source, LGPL-2.1+)
#   OpenH264          v2.7.0   (built from source, BSD-2-Clause)
#   nv-codec-headers  n12.2.72.0 (headers only, MIT; 12.2 keeps the minimum
#                     NVIDIA driver at 550, 13.x would raise it)
#   libva, dav1d, libwebp, freetype: Debian trixie packages
#     (libva-dev 2.22 MIT, libdav1d-dev 1.5 BSD-2, libwebp-dev 1.5 BSD-3,
#      libfreetype-dev 2.13 FTL/GPLv2 dual - used under FTL, libharfbuzz-dev 10.2 MIT
#      - drawtext needs both since FFmpeg 6.1). None is GPL-only,
#     so distro packages are used for speed instead of building from source.

# Pinned by digest so a rebuilt tag cannot change the image silently.
ARG DEBIAN_IMAGE=debian:trixie-slim@sha256:faa19aad47c2bab02ff384beff2e98af8a452d6a089015a639b502e123d48979

FROM ${DEBIAN_IMAGE} AS ffmpeg
# Each tag is checked against its commit after cloning: a moved tag fails the build.
ARG FFMPEG_VERSION=n9.1
ARG FFMPEG_COMMIT=74e4393595cf2b5857f0da925c4e0dd74ea306e5
ARG OPENH264_VERSION=v2.7.0
ARG OPENH264_COMMIT=1bca62311e447fd9c39fc93de2c4b96cd5ce971c
ARG NVCODEC_VERSION=n12.2.72.0
ARG NVCODEC_COMMIT=c69278340ab1d5559c7d7bf0edf615dc33ddbba7
RUN apt-get update && apt-get install -y --no-install-recommends \
        ca-certificates git build-essential pkg-config nasm meson ninja-build \
        libva-dev libdav1d-dev libwebp-dev libfreetype-dev libharfbuzz-dev \
    && rm -rf /var/lib/apt/lists/*
WORKDIR /build
RUN git clone --depth 1 --branch ${NVCODEC_VERSION} https://github.com/FFmpeg/nv-codec-headers.git \
    && test "$(git -C nv-codec-headers rev-parse HEAD)" = "${NVCODEC_COMMIT}" \
    && make -C nv-codec-headers install PREFIX=/opt/ffmpeg
RUN git clone --depth 1 --branch ${OPENH264_VERSION} https://github.com/cisco/openh264.git \
    && test "$(git -C openh264 rev-parse HEAD)" = "${OPENH264_COMMIT}" \
    && make -C openh264 -j"$(nproc)" PREFIX=/opt/ffmpeg install-shared
RUN git clone --depth 1 --branch ${FFMPEG_VERSION} https://git.ffmpeg.org/ffmpeg.git \
    && test "$(git -C ffmpeg rev-parse HEAD)" = "${FFMPEG_COMMIT}" \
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
# rustup-init and the toolchain are pinned; the installer is checked
# against its SHA-256 before it runs.
ARG RUSTUP_VERSION=1.29.4
ARG RUST_TOOLCHAIN=1.100.1
RUN arch="$(uname -m)" \
    && case "$arch" in \
        x86_64) sum=dd881cd289f588cae10e098b675fe77e2dc66cba7246a2ef2381f33a0f363c13 ;; \
        aarch64) sum=62688ed6e38d7331725d3d7d6029811188350be85d74f07f6edf22929a8a9125 ;; \
        *) echo "unsupported architecture $arch" >&2; exit 1 ;; \
       esac \
    && curl -sSfo /tmp/rustup-init \
        "https://static.rust-lang.org/rustup/archive/${RUSTUP_VERSION}/${arch}-unknown-linux-gnu/rustup-init" \
    && echo "$sum  /tmp/rustup-init" | sha256sum -c - \
    && chmod +x /tmp/rustup-init \
    && /tmp/rustup-init -y --profile minimal \
        --default-toolchain ${RUST_TOOLCHAIN} --component clippy,rustfmt \
    && rm /tmp/rustup-init \
    && chmod -R a+w $RUSTUP_HOME $CARGO_HOME
WORKDIR /src

# Release build of the server.
FROM dev AS build
COPY Cargo.toml Cargo.lock ./
# Dependencies first, in a layer that only a Cargo.toml or Cargo.lock change
# rebuilds. The placeholder is cleaned away: cargo compares timestamps and could
# otherwise take it for a finished build of the real source.
RUN mkdir src && echo 'fn main() {}' > src/main.rs \
    && cargo build --release --locked \
    && cargo clean --release --locked -p aesthete \
    && rm -r src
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
        libva2 libva-drm2 libdrm2 \
        intel-media-va-driver mesa-va-drivers \
        libdav1d7 libwebp7 libwebpmux3 libwebpdemux2 libfreetype6 libharfbuzz0b \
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
        --groups video,render aesthete
USER aesthete
# Live segments go to /dev/shm/hls (RAM, in every container); HLS_DIR moves them.
VOLUME /media
EXPOSE 8080
HEALTHCHECK --interval=30s --timeout=5s --start-period=60s --retries=3 \
    CMD ["/usr/local/bin/aesthete", "--healthcheck"]
ENTRYPOINT ["/usr/local/bin/aesthete"]
