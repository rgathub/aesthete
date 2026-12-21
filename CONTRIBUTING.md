# Contributing to aesthete

Thanks for helping. Bug reports, fixes and small improvements are all welcome.
Everyone taking part is expected to follow the [code of conduct](CODE_OF_CONDUCT.md).

## Triaging issues

You can help without writing code by triaging issues: reproducing bug reports,
or asking for missing details such as version numbers or steps to reproduce.
An easy way to start is to [subscribe to aesthete on CodeTriage](https://codetriage.com/rgathub/aesthete),
which emails you an open issue now and then.

## Reporting a bug

Open an issue with the bug report form. The most useful things to include are:

- how you run aesthete (Docker Compose, `docker run`, Unraid) and the image tag;
- the GPU and encoder in use (`docker logs aesthete | grep encoder`);
- the log lines around the problem, with `RUST_LOG=debug` if you can;
- the kind of file involved (format, resolution, codec) if one file causes it.

Please don't attach your own photos or videos unless you're happy for them to be
public. A short description, or a file you made yourself, is enough.

Security problems go through [SECURITY.md](SECURITY.md), not public issues.

## Setting up

Everything builds and runs in Docker; there is no native build. You need Docker
with Buildx.

```sh
docker compose -f docker-compose.dev.yml run --rm dev cargo test
```

The first build compiles FFmpeg and OpenH264 from source, which takes 10–30
minutes. Later builds reuse the cached layers.

## Making a change

1. Fork the repository and create a branch from `main`.
2. Write a test that fails without your change, where that's practical.
3. Run the same checks as CI:

   ```sh
   docker compose -f docker-compose.dev.yml run --rm dev cargo fmt --check
   docker compose -f docker-compose.dev.yml run --rm dev cargo clippy --all-targets --locked -- -D warnings
   docker compose -f docker-compose.dev.yml run --rm dev cargo test --locked
   ```

4. If your change affects the image or streaming, build the runtime image and
   run the smoke test:

   ```sh
   docker build --target runtime -t aesthete -f docker/Dockerfile .
   scripts/smoke-test.sh aesthete aesthete-dev
   ```

5. Update `README.md` when you add or change a setting, and add a line to
   `CHANGELOG.md`.
6. Open a pull request against `main`. CI must pass before it can be merged.

## Guidelines

- **Licences:** FFmpeg must stay LGPL. Don't add GPL or non-free FFmpeg parts
  or encoders (x264, x265, fdk-aac); the image build fails if you do. Record any
  new third-party code in `THIRD_PARTY_NOTICES.md`.
- **Unattended running:** aesthete runs for months without anyone watching. A
  bad file, a slow disk or a stuck client must never stop the stream: skip,
  log and carry on.
- **No remote control:** nothing on the network can change the show. Don't add
  endpoints that accept input.
- **Dependencies:** keep them few, and pin GitHub Actions to commits.

By contributing, you agree that your contributions are licensed under the
[MIT License](LICENSE).
