# Changelog

All notable changes to Stratum are listed here.
The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and versions follow [Semantic Versioning](https://semver.org/).

## [Unreleased]

## [0.3.0] - 2026-12-17

Stratum Lite: a one-container edition for home labs, plus a built-in Docker log collector and phone alerts for both editions.

### Upgrading from 0.2
- Full installs stay Full. `./setup.sh` keeps the mode of an existing install and stops with an explanation if `STRATUM_SETUP` asks for the other one. Upgrade with `git pull && docker compose pull && docker compose up -d`; ClickHouse and Qdrant data from 0.2.0 stays readable.
- There is no migration between Full and Lite. To try Lite, run it next to Full on another port ([docs/lite.md](docs/lite.md#upgrading-from-v020)).
- New Qdrant points use numeric ids instead of the log's UUID. Points written by 0.2.0 keep their UUID ids and are still found by search; nothing reads ids back, so mixed ids are fine.
- `anomaly-rules.toml` files from 0.2.0 work unchanged, and `SLACK_WEBHOOK_URL` keeps its meaning. The `[slack]` section is now optional.

### Added
- **Stratum Lite**: one container (`ghcr.io/yedasavg/stratum-lite`, linux/amd64 and linux/arm64) with the dashboard and the API on port 3000, storing logs, keyword search and vectors in one SQLite file in `/data`. About 131 MB unpacked and 53 MB compressed; 173 to 289 MB of memory at about 1.1 million logs a day in testing. Logs are kept 7 days (`STRATUM_RETENTION_DAYS`) and repeated messages share one search vector, capped at 200,000 (`STRATUM_VECTOR_MAX`). See the [Lite guide](docs/lite.md) ([#22](https://github.com/YEDASAVG/Stratum/issues/22), [#23](https://github.com/YEDASAVG/Stratum/issues/23)).
- The `stratum` binary: `stratum serve` runs the API, the static dashboard, ingest, anomaly detection and the Docker collector in one process; `stratum collect` runs only the collector and sends to any Lite or Full API; `stratum healthcheck` and `stratum version` ([#23](https://github.com/YEDASAVG/Stratum/issues/23)).
- Built-in Docker log collector: reads every container on the host through the Docker socket with Docker's own timestamps, remembers its place across restarts, reads the level from JSON, logfmt or a leading level word, names services from the `stratum.service` label, the Compose service or the container name, and skips containers labeled `stratum.ignore=true` (or reads only `stratum.collect=true` ones with `STRATUM_COLLECT_MODE=labeled`). Per-container rate limit of 200 lines a second with bursts of 2,000. It only sends read requests to Docker ([#6](https://github.com/YEDASAVG/Stratum/issues/6), [docs/docker-logs.md](docs/docker-logs.md)).
- Full: optional `collector` Compose profile (`COMPOSE_PROFILES=collector`) that runs `stratum collect` against the API ([#6](https://github.com/YEDASAVG/Stratum/issues/6)).
- Alerts to ntfy, Discord, Gotify and any webhook (JSON body, version 1), next to Slack. Each channel is one environment variable (`STRATUM_NTFY_URL`, `STRATUM_DISCORD_WEBHOOK_URL`, `STRATUM_GOTIFY_URL` with `STRATUM_GOTIFY_TOKEN`, `STRATUM_WEBHOOK_URL`) or a `[[notifiers]]` entry with `min_severity` and `notify_resolved`. A failed channel is retried every minute without resending to the others; a bad setting stops startup with a clear message; tokens, topics and webhook paths never appear in logs ([#7](https://github.com/YEDASAVG/Stratum/issues/7), [docs/notifications.md](docs/notifications.md)).
- `POST /api/logs/batch` takes 1 to 1,000 logs in one request, in Lite and Full.
- `GET /api/status` (Lite): embedding model state, queue, ingest counters, collector, anomaly runner and storage.
- `/api/logs/recent` takes an optional `q` for keyword search, and `/api/stats` reports `mode`, `log_backend` and `vector_backend`, which the dashboard overview shows.
- `docker-compose.lite.yml`, `docker-compose.lite.build.yml` (build from source) and `docker-compose.lite-proxy.yml` (read Docker through a socket proxy that allows only the collector's read calls).
- `./setup.sh` asks Lite or Full first, with Lite as the default for new installs. `STRATUM_SETUP=lite|full` answers it in scripts; without a terminal it keeps an existing install's mode, otherwise picks Lite and says so.
- Full: `STRATUM_RETENTION_DAYS` on the worker deletes old logs and vectors (unset keeps everything, as before). `STRATUM_EMBED_DEDUP` and `STRATUM_QUEUE_CAPACITY` are passed through too.
- Unraid template for Stratum Lite ([unraid/stratum-lite.xml](unraid/stratum-lite.xml)) and Lite-first guides for [Unraid](docs/unraid.md) and [Proxmox](docs/proxmox.md) ([#25](https://github.com/YEDASAVG/Stratum/issues/25)).
- The dashboard has a static build (`pnpm build:static`) for Lite; the default build stays the Full server with its API proxy ([#24](https://github.com/YEDASAVG/Stratum/issues/24)).

### Changed
- Storage now goes through shared interfaces with two backends: ClickHouse and Qdrant (Full) and SQLite with sqlite-vec (Lite). Table layout and Qdrant payloads stay compatible with 0.2.0 ([#21](https://github.com/YEDASAVG/Stratum/issues/21)).
- The Full worker is rebuilt on a shared ingest pipeline: it stores logs in batches, retries while ClickHouse or Qdrant are down instead of dropping logs, waits for them at startup, and retries the NATS connection instead of exiting.
- The Full worker starts storing logs right away while the embedding model downloads on the first start. In 0.2.0 logs sent during the download were lost. Logs beyond the first few thousand of that period are stored without a search vector.
- Chat's "why" questions now read the newest 200 logs around the time in question. Before, Qdrant returned an arbitrary 200 from that window.
- The API and the worker log each received log at `debug` instead of `info`.
- `logai status` and `logai stats` understand Lite and print its state; with a wrong or missing key they say so instead of probing ClickHouse, Qdrant and NATS.

### Fixed
- Full: the API accepted logs while no worker was listening (after a reboot, or while the worker restarted), and NATS dropped them. The worker now sends a heartbeat and the API answers `503` with `Retry-After` until it hears one, which narrows that window from unlimited to at most 10 seconds after a worker crash. The `worker` service also has a health check and a 30 second stop grace period.
- The `level` filter on `/api/search` is now applied. The dashboard sent it, but it was ignored.
- `/api/search` answers `400` for `from` or `to` values outside the representable time range instead of passing them on.
- Stratum's own services (API, worker, anomaly runner, dashboard, NATS, ClickHouse, Qdrant, Ollama) carry the label `stratum.ignore=true`, so the collector never reads them. ClickHouse logs every insert, which would loop.

### Security
- Lite login: with `LOGAI_API_KEY` set, browsers use HTTP Basic auth (any user name, the key as password) and scripts send `X-API-Key`. Wrong keys from one address get `429` for a minute after 10 failures in a minute, but the right key always works. Keys shorter than 16 characters get a startup warning. Use HTTPS from outside your network.
- Lite only answers to local host names (IP addresses, `localhost`, single-label names, `.local`, `.lan`, `.home`, `.home.arpa`, `.internal`, `.localdomain`) plus those in `STRATUM_ALLOWED_HOSTS`, which blocks DNS rebinding; a request with the right key skips the check. Cross-site API calls are refused.
- The API key is compared in constant time.
- The Lite image runs as uid 10001; its entrypoint only uses root to give `/data` to that user and join the Docker socket's group, then drops all capabilities and sets no-new-privileges.
- Notifier requests and the collector's HTTP client never follow redirects, so tokens and keys only go to the configured address. The `logai` CLI does the same.
- SQLite files are created readable by their owner only.
- [SECURITY.md](SECURITY.md) explains Docker socket access, the socket proxy, Basic auth over HTTPS and the host name rule.

### Not in this release
- Email alerts ([#36](https://github.com/YEDASAVG/Stratum/issues/36)). The webhook can feed a tool that sends mail meanwhile.
- Alerts do not include an AI explanation yet; ask in chat.

## [0.2.0] - 2026-12-16

Local-first release: Ollama by default, prebuilt images for amd64 and arm64, and a dashboard that works from any machine.

### Upgrading from 0.1
- Ollama is now the default LLM provider. If your `.env` has a `GROQ_API_KEY` but no `LLM_PROVIDER` line, Stratum switches to Ollama: add `LLM_PROVIDER=groq` to keep using Groq. `./setup.sh` and the API log a warning in that case. A `.env` made by the 0.1 `./setup.sh` already has `LLM_PROVIDER` set and is not affected.

### Added
- Prebuilt Docker images on GitHub Container Registry for linux/amd64 and linux/arm64: `ghcr.io/yedasavg/stratum` (API, worker, anomaly runner and CLI tools) and `ghcr.io/yedasavg/stratum-dashboard`. A fresh install pulls them instead of compiling Rust, so it starts in about a minute ([#13](https://github.com/YEDASAVG/Stratum/issues/13)).
- `STRATUM_VERSION` in `.env` pins which image release Compose runs (default `latest`) ([#13](https://github.com/YEDASAVG/Stratum/issues/13)).
- `docker-compose.build.yml` builds the images from source: `docker compose -f docker-compose.yml -f docker-compose.build.yml up -d --build` ([#13](https://github.com/YEDASAVG/Stratum/issues/13)).
- A release workflow publishes the images on every `vX.Y.Z` tag once CI has passed on that commit (see `RELEASING.md`), and pull requests that touch the Dockerfiles, Rust code, dashboard or Compose files now check that both images still build ([#13](https://github.com/YEDASAVG/Stratum/issues/13)).
- Bundled Ollama option: an `ollama` service behind the `ollama` Compose profile, with a persistent model volume and a health check. `./setup.sh` now offers three choices (Ollama on this machine, Ollama in Docker, Groq cloud); the Docker choice writes `COMPOSE_PROFILES=ollama` and `OLLAMA_URL=http://ollama:11434` to `.env` and downloads the model after the stack starts ([#14](https://github.com/YEDASAVG/Stratum/issues/14)).
- `docker-compose.gpu.yml` override to run the bundled Ollama on an NVIDIA GPU ([#14](https://github.com/YEDASAVG/Stratum/issues/14)).
- Startup model check: with Ollama selected, the API checks `/api/tags` in the background at startup (retrying for about 30 seconds while Ollama starts) and logs what to do if Ollama is unreachable or the model is not pulled. It never blocks or stops startup ([#14](https://github.com/YEDASAVG/Stratum/issues/14)).
- `OLLAMA_TIMEOUT_SECS` (default 240, per model call): a stalled or very slow Ollama now ends with HTTP 503 and a hint instead of hanging chat forever ([#14](https://github.com/YEDASAVG/Stratum/issues/14)).
- `OLLAMA_KEEP_ALIVE` (default 30m) keeps the model loaded between questions instead of Ollama's 5 minutes ([#14](https://github.com/YEDASAVG/Stratum/issues/14)).
- The bundled Ollama container listens on `127.0.0.1:11435` (`STRATUM_OLLAMA_HOST_PORT`) for API runs outside Docker; `./dev.sh` uses it automatically ([#14](https://github.com/YEDASAVG/Stratum/issues/14)).
- `./setup.sh` warns when Ollama on a Linux host only listens on 127.0.0.1, which Docker containers cannot reach ([#14](https://github.com/YEDASAVG/Stratum/issues/14)).
- `OLLAMA_NUM_CTX` (default 8192). Ollama's own smaller default silently cut long chat prompts ([#14](https://github.com/YEDASAVG/Stratum/issues/14)).
- The dashboard shows the active LLM provider and model instead of always saying "Groq" ([#14](https://github.com/YEDASAVG/Stratum/issues/14)).
- Docs: a quick start that gets you running in three commands, hardware guidance (RAM, CPU and model sizes), dashboard screenshots, guides for [Unraid](docs/unraid.md) and [Proxmox](docs/proxmox.md), and a tested workaround for [sending Docker container logs](docs/docker-logs.md) until built-in collection lands ([#15](https://github.com/YEDASAVG/Stratum/issues/15)).

### Changed
- The dashboard now waits up to 5 minutes for the API by default (`API_PROXY_TIMEOUT_MS=300000`, also the maximum), up from 2 minutes, because the default local model on CPU can be slow ([#14](https://github.com/YEDASAVG/Stratum/issues/14)).
- Ollama is now the default LLM provider everywhere (code, Docker Compose, `.env.example`, setup scripts), so Stratum runs locally out of the box and works offline after the first download of images and the model. Groq stays fully supported as an opt-in cloud choice with `LLM_PROVIDER=groq`. An unset or empty `LLM_PROVIDER` now means Ollama. For an unknown value the API logs a warning and uses Ollama, while `./setup.sh` and `./start.sh` stop with an error ([#14](https://github.com/YEDASAVG/Stratum/issues/14)).
- Clearer chat errors: when Ollama is unreachable, the model is missing, Ollama runs out of memory, crashes, is busy or times out, `OLLAMA_URL` has a wrong path, or Groq is selected without `GROQ_API_KEY`, `/api/chat` and `/api/ask` answer with HTTP 503 and a short fix (for example `Run: ollama pull llama3.2:3b`) instead of an opaque 500. Other errors stay 500. Passwords in `OLLAMA_URL` are never shown in messages or logs ([#14](https://github.com/YEDASAVG/Stratum/issues/14)).
- Selecting Groq without an API key no longer crashes the API at startup. It logs the problem, search and the dashboard keep working, and chat returns the 503 hint ([#14](https://github.com/YEDASAVG/Stratum/issues/14)).
- The dashboard Docker image pins pnpm 10.8.1 instead of the latest release, for reproducible builds.
- `setup.sh` downloads the prebuilt images instead of building them. If the Stratum images cannot be downloaded (no network access to ghcr.io, no images for that version yet, or the images are not public yet) it says so and builds from source. Docker Hub problems with the infrastructure images are reported separately. `STRATUM_BUILD_FROM_SOURCE=1 ./setup.sh` always builds ([#13](https://github.com/YEDASAVG/Stratum/issues/13)).
- The backend image now runs as a non-root user (uid 10001), pins Rust 1.100.1 instead of `rust:latest`, and caches compiled dependencies properly with cargo-chef, so a code-only change rebuilds only Stratum's own crates instead of every dependency ([#13](https://github.com/YEDASAVG/Stratum/issues/13)).
- The embedding model cache path is now actually set inside the image (`FASTEMBED_CACHE_DIR`; the old `FASTEMBED_CACHE_PATH` was never read) ([#13](https://github.com/YEDASAVG/Stratum/issues/13)).
- `start.sh` only starts the infrastructure containers (NATS, ClickHouse, Qdrant), since it runs the Stratum services on the host. Before, it also started the full Docker stack, which clashed with `./dev.sh` on port 3000 ([#13](https://github.com/YEDASAVG/Stratum/issues/13)).

### Fixed
- The demo log simulator (`docker compose --profile demo up -d`) sent nothing in Docker Compose: it ignored `API_URL` and always posted to `localhost:3000` inside its own container. It now uses `API_URL`.
- The dashboard now works when opened from another machine. The browser calls the dashboard's own `/api` routes and the dashboard server forwards them to the API, so no host or IP is baked into the build and `STRATUM_HOST` is no longer needed ([#12](https://github.com/YEDASAVG/Stratum/issues/12)).
- The dashboard sends `LOGAI_API_KEY` to the API when it is set, so turning on the API key no longer breaks the dashboard. The key stays on the server ([#12](https://github.com/YEDASAVG/Stratum/issues/12)).

### Security
- The dashboard only forwards the API calls it uses (reading logs, search, stats, anomalies, services and chat). Log ingestion and every other route return 404 or 405 through port 3001, and chat requests over 64 KB are refused ([#12](https://github.com/YEDASAVG/Stratum/issues/12)).
- Other websites cannot use the dashboard to reach the API: cross-site requests get a 403 and chat only accepts `application/json` ([#12](https://github.com/YEDASAVG/Stratum/issues/12)).
- New optional `DASHBOARD_ALLOWED_HOSTS` setting: the dashboard refuses requests for any other host name, which blocks DNS rebinding ([#12](https://github.com/YEDASAVG/Stratum/issues/12)).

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

[Unreleased]: https://github.com/YEDASAVG/Stratum/compare/v0.3.0...HEAD
[0.3.0]: https://github.com/YEDASAVG/Stratum/compare/v0.2.0...v0.3.0
[0.2.0]: https://github.com/YEDASAVG/Stratum/compare/v0.1.0...v0.2.0
[0.1.0]: https://github.com/YEDASAVG/Stratum/releases/tag/v0.1.0
