# Security policy

## Supported versions

Security fixes go into the latest release and `main`. Please update to the
latest image (`ghcr.io/rgathub/aesthete:latest`) before reporting.

## Reporting a vulnerability

Please don't report security problems in a public issue. Use GitHub's private
vulnerability reporting instead:
[report a vulnerability](https://github.com/rgathub/aesthete/security/advisories/new).

Include what you found, how to reproduce it, and what an attacker could do with
it. You'll get a reply as soon as possible, and we'll agree on a disclosure date
once a fix is ready.

## Scope

aesthete is meant for a trusted local network. Its HTTP server serves
the stream to anyone who can reach the port, or, with `PASSWORD` set, to anyone
who knows the password, over an unencrypted connection. Don't expose it to the
internet. Within that, these are in scope:

- getting the stream without the password when one is set;
- reading files outside the HLS segment folder through the HTTP server;
- media files that make aesthete run code, write outside its own folders, or
  stop the stream for good (rather than being skipped);
- clients that can exhaust the server's connections, memory or disk;
- the container running with more privileges than the README describes.

Bugs in FFmpeg, OpenH264 or other dependencies should be reported to those
projects. Let us know too if aesthete needs an updated version.
