# Contributing to Stratum

Thanks for helping out! Bug reports, new log parsers, docs fixes and features are all welcome.

## Getting started

```bash
git clone https://github.com/YEDASAVG/Stratum.git
cd Stratum
cargo build --workspace
cargo test --workspace
```

To run the full stack locally, use `./setup.sh` (Docker Compose). See the README for Ollama (the default) or Groq setup.

`setup.sh` and `docker compose up` run the published images from GHCR, not your local code. To run your changes in Docker, build the images from source with the override file:

```bash
docker compose -f docker-compose.yml -f docker-compose.build.yml up -d --build
```

If you have a local `docker-compose.override.yml`, add `-f docker-compose.override.yml` at the end: Compose only picks it up on its own when no `-f` is given. Dependency builds are cached, so rebuilding after a code change only recompiles Stratum's own crates.

## Before you open a pull request

CI runs these, so running them first saves a round trip:

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

For dashboard changes:

```bash
cd dashboard
pnpm install
pnpm lint
pnpm build
```

## Adding a log format

Parsers live in `crates/logai-core/src/parser/`. A new parser needs:

1. A struct that implements `LogParser`, exported from `crates/logai-core/src/parser/mod.rs`.
2. Registration via `parser_registry.register(...)` in `crates/logai-api/src/main.rs` (and listing the new format in the CLI `--format` help text in `crates/logai-cli/src/main.rs`).
3. Tests with a few real-looking sample lines. Small synthetic fixtures can go in
   `crates/logai-core/tests/fixtures/`. Please never commit real logs with private data.

## Releases

Maintainers: see [RELEASING.md](RELEASING.md) for the release checklist (tag only a green commit on `main`, and make new GHCR packages public after the first release).

## Good places to start

Look for issues labeled [good first issue](https://github.com/YEDASAVG/Stratum/labels/good%20first%20issue)
or [help wanted](https://github.com/YEDASAVG/Stratum/labels/help%20wanted).
