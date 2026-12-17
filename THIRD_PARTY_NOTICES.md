# Third-party notices

## hls.js

- Version: v1.7.5 (`web/hls.min.js`, taken unmodified from `dist/hls.min.js` in the official GitHub release asset `release.zip`)
- SHA-256: `99a4302fc2142d36c221ab34a88a0804efe1f4670b4420da8e2a712f4f77d85a`
- Source: https://github.com/video-dev/hls.js/releases/tag/v1.7.5
- Licence: Apache License 2.0, https://www.apache.org/licenses/LICENSE-2.0

Copyright (c) 2017 Dailymotion (http://www.dailymotion.com) and other hls.js contributors.

Licensed under the Apache License, Version 2.0 (the "License"); you may not use this
file except in compliance with the License. Unless required by applicable law or
agreed to in writing, software distributed under the License is distributed on an
"AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
See the License for the specific language governing permissions and limitations.

## FFmpeg

- Version: 9.1 (git tag `n9.1`), built from source in `docker/Dockerfile` (`ffmpeg` stage)
- Source: https://git.ffmpeg.org/ffmpeg.git, tag `n9.1`; the exact configure line is in the
  Dockerfile and printed by `ffmpeg -buildconf` in the `ffmpeg`/`dev` stages
- Licence: GNU Lesser General Public License v2.1 or later, https://www.gnu.org/licenses/old-licenses/lgpl-2.1.html
- Configured **without** `--enable-gpl` and `--enable-nonfree`; the build fails if either is
  present. Linked dynamically (`/opt/ffmpeg/lib/*.so`), so the libraries can be replaced.

On request, for at least three years from the date you received the image, the
maintainer will provide the complete corresponding source of the FFmpeg (and OpenH264) build
shipped in it; open an issue on the project's repository. The same build can be
reproduced from the pinned tags with `docker build --target ffmpeg -f docker/Dockerfile .`
(the Debian packages it links against are whatever the base image provides at build time).

FFmpeg is a trademark of Fabrice Bellard, originator of the FFmpeg project.

## OpenH264

- Version: 2.7.0 (git tag `v2.7.0`), built from source in `docker/Dockerfile`
- Source: https://github.com/cisco/openh264/tree/v2.7.0
- Licence: BSD 2-Clause, https://github.com/cisco/openh264/blob/v2.7.0/LICENSE

Copyright (c) 2013, Cisco Systems. All rights reserved. Redistribution and use in source and
binary forms, with or without modification, are permitted provided that the conditions of the
BSD 2-Clause licence are met.

Patent note: Cisco pays the MPEG LA H.264 royalties only for its own pre-built OpenH264
binaries. This image builds OpenH264 from source, so that licence does **not** cover it. Users
in jurisdictions where H.264 patents are enforced should prefer a hardware encoder
(`ENCODER=vaapi` or `nvenc`).

## nv-codec-headers

- Version: n12.2.72.0 (headers only, used at build time; nothing is shipped)
- Source: https://github.com/FFmpeg/nv-codec-headers
- Licence: MIT

## x264 / x265

Not used. No GPL encoder is built or shipped.

## DejaVu fonts

- Debian package `fonts-dejavu-core` (used to draw captions and the "No media found" slide)
- Licence: Bitstream Vera Fonts licence with DejaVu changes in the public domain,
  https://dejavu-fonts.github.io/License.html (full text in the image at
  `/usr/share/doc/fonts-dejavu-core/copyright`)

Fonts are (c) Bitstream (see below). DejaVu changes are in the public domain. Bitstream Vera
is a trademark of Bitstream, Inc.

## Debian packages

The runtime image is based on `debian:trixie-slim` and installs libva, libdrm,
`intel-media-va-driver` (Debian main, MIT/BSD), `mesa-va-drivers` (MIT), dav1d (BSD-2),
libwebp (BSD-3), FreeType (used under the FreeType Licence) and HarfBuzz (MIT). Their
licences are in `/usr/share/doc/<package>/copyright` inside the image.
