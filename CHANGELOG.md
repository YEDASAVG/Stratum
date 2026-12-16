# Changelog

All notable changes to Stratum are listed here.
The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and versions follow [Semantic Versioning](https://semver.org/).

## [Unreleased]

### Added
- Prebuilt Docker images on GitHub Container Registry for linux/amd64 and linux/arm64: `ghcr.io/yedasavg/stratum` (API, worker, anomaly runner and CLI tools) and `ghcr.io/yedasavg/stratum-dashboard`. A fresh install pulls them instead of compiling Rust, so it starts in about a minute ([#13](https://github.com/YEDASAVG/Stratum/issues/13)).
- `STRATUM_VERSION` in `.env` pins which image release Compose runs (default `latest`) ([#13](https://github.com/YEDASAVG/Stratum/issues/13)).
- `docker-compose.build.yml` builds the images from source: `docker compose -f docker-compose.yml -f docker-compose.build.yml up -d --build` ([#13](https://github.com/YEDASAVG/Stratum/issues/13)).
- A release workflow publishes the images on every `vX.Y.Z` tag once CI has passed on that commit (see `RELEASING.md`), and pull requests that touch the Dockerfiles, Rust code, dashboard or Compose files now check that both images still build ([#13](https://github.com/YEDASAVG/Stratum/issues/13)).

### Fixed
- The dashboard now works when opened from another machine. The browser calls the dashboard's own `/api` routes and the dashboard server forwards them to the API, so no host or IP is baked into the build and `STRATUM_HOST` is no longer needed ([#12](https://github.com/YEDASAVG/Stratum/issues/12)).
- The dashboard sends `LOGAI_API_KEY` to the API when it is set, so turning on the API key no longer breaks the dashboard. The key stays on the server ([#12](https://github.com/YEDASAVG/Stratum/issues/12)).

### Security
- The dashboard only forwards the API calls it uses (reading logs, search, stats, anomalies, services and chat). Log ingestion and every other route return 404 or 405 through port 3001, and chat requests over 64 KB are refused ([#12](https://github.com/YEDASAVG/Stratum/issues/12)).
- Other websites cannot use the dashboard to reach the API: cross-site requests get a 403 and chat only accepts `application/json` ([#12](https://github.com/YEDASAVG/Stratum/issues/12)).
- New optional `DASHBOARD_ALLOWED_HOSTS` setting: the dashboard refuses requests for any other host name, which blocks DNS rebinding ([#12](https://github.com/YEDASAVG/Stratum/issues/12)).

### Changed
- The dashboard Docker image pins pnpm 10.8.1 instead of the latest release, for reproducible builds.
- `setup.sh` downloads the prebuilt images instead of building them. If the Stratum images cannot be downloaded (no network access to ghcr.io, no images for that version yet, or the images are not public yet) it says so and builds from source. Docker Hub problems with the infrastructure images are reported separately. `STRATUM_BUILD_FROM_SOURCE=1 ./setup.sh` always builds ([#13](https://github.com/YEDASAVG/Stratum/issues/13)).
- The backend image now runs as a non-root user (uid 10001), pins Rust 1.100.1 instead of `rust:latest`, and caches compiled dependencies properly with cargo-chef, so a code-only change rebuilds only Stratum's own crates instead of every dependency ([#13](https://github.com/YEDASAVG/Stratum/issues/13)).
- The embedding model cache path is now actually set inside the image (`FASTEMBED_CACHE_DIR`; the old `FASTEMBED_CACHE_PATH` was never read) ([#13](https://github.com/YEDASAVG/Stratum/issues/13)).
- `start.sh` only starts the infrastructure containers (NATS, ClickHouse, Qdrant), since it runs the Stratum services on the host. Before, it also started the full Docker stack, which clashed with `./dev.sh` on port 3000 ([#13](https://github.com/YEDASAVG/Stratum/issues/13)).

## [0.1.0] - 2026-12-16

First tagged release. It covers everything built since February 2026, plus a maintenance pass.

### Security
- Fixed SQL injection in `GET /api/anomalies` and `GET /api/logs/recent`. All ClickHouse queries that take user input now use bound parameters ([#8](https://github.com/YEDASAVG/Stratum/pull/8)).
- Capped result limits on `/api/logs/recent` and `/api/search` at 500 ([#8](https://github.com/YEDASAVG/Stratum/pull/8)).
- Added a security policy with private vulnerability reporting ([#11](https://github.com/YEDASAVG/Stratum/pull/11)).

### Added
- `anomaly-runner` service: anomaly detection now actually runs 24/7 in Docker Compose and sends Slack alerts when `SLACK_WEBHOOK_URL` is set ([#9](https://github.com/YEDASAVG/Stratum/pull/9)).
- Query understanding with TypeSafe Jev, with a rules-based fallback when no key is set ([#4](https://github.com/YEDASAVG/Stratum/pull/4)).
- Proxmox log parser, alongside Apache, Nginx and syslog.
- Remote deployment support (`STRATUM_HOST`) and a verbose CLI mode.
- Ollama support for fully local, offline use.
- CI on every pull request: Rust fmt, clippy and tests, plus dashboard lint and build ([#5](https://github.com/YEDASAVG/Stratum/pull/5)).
- Contributing guide, issue templates and a pull request checklist ([#11](https://github.com/YEDASAVG/Stratum/pull/11)).

### Fixed
- Anomaly detection compared 5-minute counts against 1-minute baselines, which fired on normal traffic ([#9](https://github.com/YEDASAVG/Stratum/pull/9)).
- A failed Slack send no longer swallows the alert for the whole cooldown, and cleared alerts are resolved ([#9](https://github.com/YEDASAVG/Stratum/pull/9)).
- The example "Service Down" rule ships disabled, so fresh installs are not flooded with alerts ([#9](https://github.com/YEDASAVG/Stratum/pull/9)).
- `setup.sh` no longer demands a Groq key from Ollama users and never leaves a broken `.env` behind ([#10](https://github.com/YEDASAVG/Stratum/pull/10)).
- `LLM_PROVIDER=Ollama` (any case) no longer falls back to Groq silently ([#10](https://github.com/YEDASAVG/Stratum/pull/10)).
- Apache `notice` lines now get a log level, and `alert`/`emerg` map to fatal ([#5](https://github.com/YEDASAVG/Stratum/pull/5)).
- The test suite passes on a fresh clone ([#5](https://github.com/YEDASAVG/Stratum/pull/5)).
- The `logai` database is created on first run, and the default Groq model is no longer a retired one ([#3](https://github.com/YEDASAVG/Stratum/pull/3)).

[Unreleased]: https://github.com/YEDASAVG/Stratum/compare/v0.1.0...HEAD
[0.1.0]: https://github.com/YEDASAVG/Stratum/releases/tag/v0.1.0
