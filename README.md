<h1 align="center">Stratum</h1>

<p align="center">
  <strong>Self-hosted log search and alerts for home labs.</strong><br>
  Reads your container logs, explains what broke with a local AI model, and pings your phone.
</p>

<p align="center">
  <a href="#-quick-start-lite">Quick start</a> •
  <a href="#-send-your-first-logs">Send logs</a> •
  <a href="#-hardware">Hardware</a> •
  <a href="#-unraid-proxmox-and-other-hosts">Unraid and Proxmox</a> •
  <a href="#-what-can-it-do">Features</a> •
  <a href="#-faq">FAQ</a>
</p>

<p align="center">
  <a href="https://github.com/YEDASAVG/Stratum/actions/workflows/ci.yml"><img src="https://github.com/YEDASAVG/Stratum/actions/workflows/ci.yml/badge.svg" alt="CI"></a>
  <a href="https://github.com/YEDASAVG/Stratum/releases"><img src="https://img.shields.io/github/v/release/YEDASAVG/Stratum" alt="Release"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-Apache%202.0-blue" alt="License"></a>
</p>

---

## 🤔 What is this?

Something broke, and the answer is buried in thousands of log lines. Instead of this:

```bash
grep -r "error" /var/log/ | grep "payment" | grep "timeout" | head -50
# Still no idea what's wrong...
```

you ask Stratum: *"Why did payments fail last night?"*

It finds the relevant lines by meaning, not just keywords, and an AI model explains what happened, shows the evidence and suggests a fix. Everything runs in Docker on your machine. With the default local model ([Ollama](https://ollama.com)), nothing leaves it.

**Stratum Lite** is one container. Out of the box it:

- **Reads every container's logs** on the host through the Docker socket. No agents, no config.
- **Explains what broke** in plain English, using a local AI model through Ollama.
- **Alerts your phone** when errors spike, through ntfy, Discord, Gotify, Slack or any webhook.

Where it fits: [Dozzle](https://dozzle.dev) shows you live container logs, but does not store or search them over time. Loki or Graylog store and search everything, but are several services to run and learn. Stratum sits between them: one container that keeps a week of logs, searches them by meaning, and tells you when something changes.

![Asking Stratum a question in the dashboard](docs/images/dashboard-chat.png)

---

## 🚀 Quick start (Lite)

**You need:** [Docker](https://docs.docker.com/get-docker/). For the AI answers, an [Ollama](https://ollama.com) instance with a model pulled (`ollama pull llama3.2:3b`), on this machine or another one. Everything except chat works without it.

**One command:**

```bash
docker run -d --name stratum \
  -p 3000:3000 \
  -v stratum-data:/data \
  -v /var/run/docker.sock:/var/run/docker.sock:ro \
  --add-host host.docker.internal:host-gateway \
  -e OLLAMA_URL=http://host.docker.internal:11434 \
  --stop-timeout 30 \
  --restart unless-stopped \
  ghcr.io/yedasavg/stratum-lite:latest
```

Then open http://localhost:3000. Your running containers show up as services within a minute.

On Linux, Ollama listens on `127.0.0.1` only by default, so the container cannot reach it. Start Ollama with `OLLAMA_HOST=0.0.0.0` (details in [docs/lite.md](docs/lite.md#troubleshooting)).

**Or with Docker Compose,** save this as `docker-compose.yml` and run `docker compose up -d`:

```yaml
services:
  stratum:
    image: ghcr.io/yedasavg/stratum-lite:latest
    ports:
      - "3000:3000"
    volumes:
      - stratum-data:/data
      - /var/run/docker.sock:/var/run/docker.sock:ro
    extra_hosts:
      - "host.docker.internal:host-gateway"
    environment:
      - OLLAMA_URL=http://host.docker.internal:11434
    stop_grace_period: 30s
    restart: unless-stopped

volumes:
  stratum-data:
```

The repository's [docker-compose.lite.yml](docker-compose.lite.yml) is the same with every setting listed, plus an optional bundled Ollama container.

**Or with the setup script,** which asks the questions for you:

```bash
git clone https://github.com/YEDASAVG/Stratum.git && cd Stratum
./setup.sh
```

At a glance:

| | |
|---|---|
| Port | **3000**, for the dashboard and the API |
| Data | everything in `/data` inside the container (the `stratum-data` volume): logs, search index, alert state, the embedding model |
| Login | none until you set `LOGAI_API_KEY` ([how](docs/lite.md#login-and-api-key)) |
| Keeps logs | 7 days (`STRATUM_RETENTION_DAYS`) |
| First start | downloads a small embedding model (about 90 MB) for search and chat; logs are stored meanwhile |

> **Mounting the Docker socket gives Stratum full control of Docker**, even with `:ro`. Stratum only reads, but if that worries you, use the [socket proxy](docs/lite.md#docker-socket-access) instead.

The [Lite guide](docs/lite.md) covers backups, login, remote access, upgrades and troubleshooting.

### Setup script

`./setup.sh` first asks **Lite or Full** (Lite is the default), then where the AI model runs:

| Choice | Pick it when |
|---|---|
| **1) Ollama on this machine** | You already run Ollama. It is suggested when Ollama answers on port 11434. |
| **2) Ollama in Docker** | You have no Ollama. Setup starts a bundled Ollama container and downloads `llama3.2:3b` (about 2 GB) once. |
| **3) Groq cloud** | You want fast answers and accept that your question and matching log lines go to Groq. Needs a free API key. |

Then it writes `.env`, downloads the prebuilt image from GitHub Container Registry, starts it and waits until it is healthy. Lite opens on port 3000, Full on port 3001. An existing install keeps its mode: setup never switches Lite to Full or back on its own.

> **Note:** until the first Lite image (v0.3.0) is published, the download fails and `setup.sh` builds the image from source instead. That works, it just takes 5 to 10 minutes the first time.

<details>
<summary>Run setup without questions</summary>

```bash
STRATUM_SETUP=lite LLM_PROVIDER=ollama ./setup.sh                        # Lite, Ollama on this machine
STRATUM_SETUP=lite LLM_PROVIDER=ollama OLLAMA_MODE=bundled ./setup.sh    # Lite, Ollama in Docker
STRATUM_SETUP=lite GROQ_API_KEY=gsk_... ./setup.sh                       # Lite, Groq cloud
STRATUM_SETUP=full LLM_PROVIDER=ollama ./setup.sh                        # Full instead of Lite
STRATUM_BUILD_FROM_SOURCE=1 ./setup.sh                                   # always build the images locally
```

`STRATUM_SETUP` answers the Lite or Full question. Without a terminal (for example from a script or a NAS task) and without `STRATUM_SETUP`, setup keeps the mode of an existing install, otherwise picks Lite and says so. `OLLAMA_MODEL=llama3.1:8b` picks another model. `setup.sh` only asks about the model when there is no `.env` yet: delete `.env` to choose again.
</details>

---

## 🏢 Full stack (larger setups)

Full is the v0.2.0 architecture: ClickHouse, Qdrant and NATS, with the API, worker, anomaly runner and dashboard as separate containers. Pick it when you have many hosts, a lot of logs, or already run it. It needs more memory (see [Hardware](#-hardware)).

```bash
git clone https://github.com/YEDASAVG/Stratum.git && cd Stratum
STRATUM_SETUP=full ./setup.sh
# then open http://localhost:3001
```

- The dashboard is on port **3001**, the API on port **3000**.
- Full does not read Docker logs on its own. Turn on the collector with `COMPOSE_PROFILES=collector` in `.env` ([details](docs/docker-logs.md#full-the-collector-profile)).
- Upgrading from v0.2.0: `git pull && docker compose pull && docker compose up -d`. Your data stays, and Full stays Full ([details](docs/lite.md#upgrading-from-v020)).

---

## 📨 Send your first logs

**1. Container logs arrive on their own** in Lite. To leave a container out, give it the label `stratum.ignore=true` ([more](docs/docker-logs.md)).

**2. Send a log over HTTP** from a script or your app:

```bash
curl -X POST http://localhost:3000/api/logs \
  -H "Content-Type: application/json" \
  -d '{"message": "Payment timeout after 30s", "level": "error", "service": "checkout"}'
```

**3. Import a log file.** `POST /api/logs/raw` takes a format, a service name and the lines. This sends an nginx access log with `jq` and `curl`:

```bash
jq -R -s -c --arg svc nginx '{format: "nginx", service: $svc, lines: (split("\n") | map(select(length > 0)))}' \
    /var/log/nginx/access.log \
  | curl -s -X POST http://localhost:3000/api/logs/raw -H "Content-Type: application/json" --data-binary @-
```

`format` is one of `json`, `nginx`, `apache`, `syslog` or `proxmox`. Requests over 2 MB are refused, so split bigger files first ([how](#large-files)). In Full you can also use the `logai` CLI ([below](#option-2-from-existing-log-files)).

Now open the dashboard and ask something like *"What errors happened in the last hour?"*

More ways in: [Connect your logs](#-connect-your-logs), [Docker container logs](docs/docker-logs.md), [Proxmox host logs](docs/proxmox.md#send-proxmox-logs).

| Overview | Logs |
|---|---|
| ![Dashboard overview with log, service and error counts](docs/images/dashboard-overview.png) | ![Log explorer with level and service filters](docs/images/dashboard-logs.png) |

---

## 💻 Hardware

Rough guidance, not hard limits.

**Stratum Lite** (measured on amd64):

| | |
|---|---|
| Image | about 131 MB unpacked, 53 MB to download |
| Memory | 173 to 289 MB for the Stratum process at about 1.1 million logs a day (the higher number during a burst of 200 logs a second) |
| Disk | estimated 0.3 GB at 100,000 logs a day and 2.6 GB at 1 million a day, with the default 7 days kept |
| First start | downloads the embedding model (about 90 MB) into `/data/models`, once |

**Full stack:** with the demo data it used about 1 GB of RAM at idle (ClickHouse about 450 MB; Qdrant, the API and the worker about 130 to 170 MB each).

| Full stack | Minimum | Comfortable |
|---|---|---|
| ClickHouse, Qdrant, NATS, API, worker, dashboard | 2 CPU cores, 2 GB RAM | 4 CPU cores, 4 GB RAM |
| Disk | about 2.5 GB for the images, plus your logs | an SSD with room to grow |

**The AI model comes on top,** wherever Ollama runs. These numbers match [Picking a model](#picking-a-model):

| Model size | Example | Download | RAM on CPU | GPU instead | On CPU |
|---|---|---|---|---|---|
| 3B | `llama3.2:3b` (default) | ~2 GB | ~4 GB | 4 GB card | quick, even on CPU |
| 7B / 8B | `qwen2.5:7b`, `llama3.1:8b` | ~5 GB | ~8 GB | 8 GB card | about 30 to 60 seconds per answer in our test (`qwen2.5-coder:7b`, 16-core laptop CPU) |
| 14B | `qwen2.5:14b` | ~9 GB | ~16 GB | 12 GB card | slow, use a GPU |

- With a GPU, the model sits in GPU memory instead of RAM. See [Using an NVIDIA GPU](#using-an-nvidia-gpu) for the bundled container.
- The bundled Ollama image itself takes about 8.5 GB of disk. If you already run Ollama, point Stratum at it instead.
- Ollama can run on another machine with more memory or a GPU. Set `OLLAMA_URL` to it.

---

## 🏠 Unraid, Proxmox and other hosts

- **[Unraid](docs/unraid.md):** install Stratum Lite from a template, keep data in appdata, use your existing Ollama container.
- **[Proxmox](docs/proxmox.md):** run it in a VM or LXC, send the Proxmox journal and `pveproxy` logs.
- **[Docker container logs](docs/docker-logs.md):** how the built-in collector works, labels, and the Full stack's collector.
- **[Notifications](docs/notifications.md):** ntfy, Discord, Gotify, Slack and webhooks.

---

## 🎯 What Can It Do?

### 💬 Ask Questions in Plain English

| You Ask | Stratum Answers |
|---------|---------------|
| "Why is the API slow?" | Finds latency issues, shows timeline, suggests fixes |
| "Show errors from nginx" | Filters + ranks relevant logs automatically |
| "What happened at 3am?" | Summarizes all events in that time window |
| "Why did users get 502 errors?" | Traces the root cause across services |

### 🧠 Understands What You Meant

"Walk me through request 7f3a92" is a trace lookup. "Give me the gist of last
night" is a summary. Stratum works this out from meaning rather than matching
keywords, and says how confident it is, so an ambiguous question is answered
carefully instead of confidently wrong. See
[TypeSafe Jev](#option-3-smarter-query-understanding-typesafe-jev---optional).

### 🔍 Search by Meaning, Not Just Keywords

Search for `"database connection issues"` and it finds:
- `Connection refused to postgres:5432`
- `MySQL timeout after 30s`
- `Redis reconnection failed`

None of them contain "database connection issues".

### 🚨 Alerts When Something Changes

Stratum checks your logs every minute against the rules in `config/anomaly-rules.toml` and alerts you when:
- Error counts, error rates, or log volume spike above their usual level (statistical rules)
- A metric crosses a fixed threshold, such as a service going quiet

Alerts go to ntfy, Discord, Gotify, Slack or any webhook. One environment variable per channel, for example `STRATUM_NTFY_URL=https://ntfy.sh/your-topic`. See [Notifications](docs/notifications.md). Alerts say what changed; the explanation comes from asking in chat.

### 📊 Dashboard

- Log explorer with level, service and text filters
- AI chat
- Anomaly timeline
- Service overview

---

## 🏗️ How It Works

**Lite**, one process:

```
Docker socket ──> collector ──┐
HTTP /api/logs ───────────────┼──> queue ──> SQLite (logs, keyword index, vectors)
browser ──> dashboard + API ──┘                 │
anomaly rules ──> ntfy, Discord, Gotify, Slack, webhook
chat: SQLite search ──> Ollama (or Groq) ──> answer
```

**Full**, separate services:

```
apps, collector ──> API :3000 ──> NATS ──> worker ──> ClickHouse (logs) + Qdrant (vectors)
dashboard :3001 ──> API ──> Ollama (or Groq)
anomaly runner ──> ClickHouse ──> notifiers
```

**In Simple Terms:**
1. Your logs go in
2. Each message pattern gets a small embedding, so search works by meaning
3. You ask questions
4. The AI model reads the matching lines and answers

---

## 📁 Project Structure

```
Stratum/
├── setup.sh                     # One-command setup (Lite or Full)
├── docker-compose.lite.yml      # Stratum Lite: one container
├── docker-compose.lite-proxy.yml   # Lite with a Docker socket proxy
├── docker-compose.yml           # Full stack
├── docker-compose.build.yml     # Build the Full images from source
├── docker-compose.lite.build.yml   # Build the Lite image from source
├── docker-compose.gpu.yml       # NVIDIA GPU for the bundled Ollama container
├── Dockerfile                   # Full backend image
├── Dockerfile.lite              # Lite image (stratum binary + static dashboard)
│
├── crates/                      # Rust code (the backend)
│   ├── stratum/                 # The Lite binary: serve, collect, healthcheck
│   ├── logai-api/               # HTTP API
│   ├── logai-core/              # Log types and parsers
│   ├── logai-rag/               # AI and search engine
│   ├── logai-store*/            # Storage interfaces, SQLite and ClickHouse/Qdrant backends
│   ├── logai-embed/             # Embedding model
│   ├── logai-pipeline/          # Ingest pipeline shared by Lite and Full
│   ├── logai-collector/         # Docker log collector
│   ├── logai-worker/            # Full ingest worker
│   ├── logai-anomaly/           # Anomaly detection and notifiers
│   └── logai-cli/               # Terminal commands
│
├── config/                      # Anomaly rules (anomaly-rules.toml)
├── docs/                        # Guides (Lite, notifications, Unraid, Proxmox, Docker logs)
├── unraid/                      # Unraid Community Applications template
│
└── dashboard/                   # Next.js frontend
```

---

## 🛠️ Commands

### Lite

```bash
docker logs -f stratum                      # what it is doing (docker compose logs -f with Compose)
curl http://localhost:3000/api/status       # model, queue, collector and storage state
docker restart stratum                      # after changing a setting
```

### Full

```bash
# Start everything
docker compose up -d

# Stop everything
docker compose down

# View logs
docker compose logs -f

# Start with demo data (simulated logs)
docker compose --profile demo up -d

# With the bundled Ollama container, name both profiles
# (--profile replaces COMPOSE_PROFILES from .env)
docker compose --profile ollama --profile demo up -d
```

### Development Mode

If you want to modify the code:

```bash
# Start only infrastructure
docker compose -f docker-compose.dev.yml up -d

# Run Rust backend locally
./dev.sh

# Run frontend locally (http://localhost:3001)
cd dashboard && pnpm dev
```

The dashboard forwards `/api` calls to the API at `http://localhost:3000` by default. To change that, or to pass `LOGAI_API_KEY`, copy `dashboard/.env.example` to `dashboard/.env.local` and edit it.

To run Lite from source without Docker, see [Build from source](docs/lite.md#build-from-source).

### CLI Commands

The `logai` CLI ships inside the Full image. From the Full stack's folder:

```bash
docker compose exec -T api ./logai stats
```

Or build it on your machine with `cargo build --release -p logai-cli` and use `./target/release/logai`. It works with Lite and Full. It talks to the API at `http://localhost:3000` (change it with `--api-url`) and sends `LOGAI_API_KEY` when it is set (or pass `--api-key`).

```bash
# Check the API. With Lite it prints the model, queue, collector and storage
# state; with Full it also checks Qdrant, ClickHouse and NATS on this machine.
logai status

# Search logs
logai search "timeout error"

# Ask AI a question
logai ask "What caused the crash at 3am?"

# Interactive chat mode (keeps context; with Docker use exec -it instead of -T)
logai chat

# Import your log files (with Docker: ingest /dev/stdin < file, see below)
logai ingest /var/log/nginx/access.log --format nginx --service my-nginx

# View recent logs
logai logs --limit 50

# System statistics
logai stats
```

`logai --help` and `logai <command> --help` list every option. Add `-v` before the command (`logai -v ingest ...`) to see how many lines parsed.

---

## 🔌 Supported Log Formats

| Format | Example |
|--------|---------|
| **JSON** | `{"level":"error","message":"Connection failed"}` |
| **Nginx** | `192.168.1.1 - - [10/Feb/2026:14:00:00 +0000] "GET /api" 500` |
| **Apache** | `[Tue Feb 10 14:00:00 2026] [error] Connection refused` |
| **Syslog** | `Feb 10 14:00:00 server sshd[1234]: Failed password` |
| **Proxmox** | `Feb 23 14:00:00 pve1 pveproxy[1234]: starting worker` |

Lines that do not match the chosen format are still stored, as plain messages stamped with the import time, so search and chat still find them. For your own apps, JSON gives the best results (level, service, timestamp and extra fields). A new parser is a good first contribution: see [CONTRIBUTING.md](CONTRIBUTING.md#adding-a-log-format).

Timestamps without a time zone (syslog, Proxmox, Apache, nginx error logs) are read as UTC. On a server that is not set to UTC they show up shifted by your offset.

Container logs read by the collector keep Docker's own timestamp, and the level is read from JSON, `level=` fields or a leading level word.

---

## 🔗 Connect Your Logs

### Option 1: From Your App (HTTP API)

Send logs directly from your application code:

**Python**
```python
import requests
import datetime

def send_log(message, level="info", service="my-app"):
    requests.post("http://localhost:3000/api/logs", json={
        "message": message,
        "level": level,
        "service": service,
        "timestamp": datetime.datetime.utcnow().isoformat() + "Z"
    })

# Usage
send_log("User logged in successfully", "info")
send_log("Database connection failed", "error")
```

**Node.js**
```javascript
async function sendLog(message, level = "info", service = "my-app") {
  await fetch("http://localhost:3000/api/logs", {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify({
      message,
      level,
      service,
      timestamp: new Date().toISOString()
    })
  });
}

// Usage
sendLog("Order processed", "info");
sendLog("Payment timeout after 30s", "error");
```

**cURL**
```bash
curl -X POST http://localhost:3000/api/logs \
  -H "Content-Type: application/json" \
  -d '{
    "message": "User signup completed",
    "level": "info",
    "service": "auth-service",
    "fields": {"user_id": "12345", "plan": "pro"}
  }'
```

**The fields:**

| Field | Required | Notes |
|---|---|---|
| `message` | yes | The log text |
| `level` | no | `trace`, `debug`, `info`, `warn`, `error` or `fatal`, lowercase. Anything else is refused with HTTP 422. Default `info` |
| `service` | no | Default `unknown` |
| `timestamp` | no | RFC 3339, for example `2026-12-16T10:00:00Z`. Default: the time it arrives |
| `trace_id` | no | Groups lines from one request |
| `fields` | no | Any JSON object with extra data |

**Many at once:** `POST /api/logs/batch` takes a JSON array of the same objects, 1 to 1,000 per request.

If `LOGAI_API_KEY` is set, add `-H "X-API-Key: your-key"` to every request.

When the queue is full (Stratum stores logs more slowly than they arrive), the API answers `503` with a `Retry-After` header. Retry after that many seconds.

### Option 2: From Existing Log Files

**Lite:** use `POST /api/logs/raw`, as in [Send your first logs](#-send-your-first-logs).

**Full:** import them with the CLI inside the API container and pass the file on standard input (run these from the Stratum folder):

```bash
# Nginx access logs
docker compose exec -T api ./logai ingest /dev/stdin --format nginx --service nginx < /var/log/nginx/access.log

# Apache logs
docker compose exec -T api ./logai ingest /dev/stdin --format apache --service apache < /var/log/apache2/error.log

# Syslog
docker compose exec -T api ./logai ingest /dev/stdin --format syslog --service linux < /var/log/syslog

# Proxmox VE journal, read over SSH (more options in docs/proxmox.md)
ssh root@pve1 'TZ=UTC journalctl -q --no-pager -o short --since "1 hour ago"' \
  | docker compose exec -T api ./logai ingest /dev/stdin --format proxmox --service pve1

# JSON lines, one object per line with at least "message" (add "service" to each line)
docker compose exec -T api ./logai ingest /dev/stdin --format json < /var/log/myapp/app.log
```

With a CLI you built yourself (Lite or Full), pass the path instead: `logai ingest /var/log/syslog --format syslog --service linux`.

#### Large files

For every format except JSON, the CLI and `/api/logs/raw` send the whole file in one request, and the API refuses requests over 2 MB (`413 Payload Too Large`). Split bigger files into chunks of 5,000 lines first:

```bash
split -l 5000 /var/log/syslog /tmp/stratum-chunk-
for f in /tmp/stratum-chunk-*; do
  jq -R -s -c '{format: "syslog", service: "linux", lines: (split("\n") | map(select(length > 0)))}' "$f" \
    | curl -s -X POST http://localhost:3000/api/logs/raw -H "Content-Type: application/json" --data-binary @-
  # Full with the CLI instead:
  # docker compose exec -T api ./logai ingest /dev/stdin --format syslog --service linux < "$f"
done
rm /tmp/stratum-chunk-*
```

### Option 3: From Docker Containers

**Lite** reads every container on its host through the Docker socket, starting with the last hour of each one. **Full** does the same with the `collector` profile (`COMPOSE_PROFILES=collector` in `.env`).

- Service names come from the label `stratum.service`, else the Compose service name, else the container name.
- `stratum.ignore=true` leaves a container out. `STRATUM_COLLECT_MODE=labeled` reads only containers labeled `stratum.collect=true`.
- Stratum never reads its own containers.

[docs/docker-logs.md](docs/docker-logs.md) has the details, a collector for another host, and the old `docker logs | jq` recipe for setups without the collector.

### Option 4: Using Log Forwarders

Not tested yet with a specific forwarder. `POST /api/logs/batch` takes a JSON array of objects with at least a `message` field (and optionally `level`, `service`, `timestamp`, `fields`), up to 1,000 per request, so a forwarder whose HTTP output sends JSON arrays can work if it renames its fields to these. Reports of working configs are welcome.

### Option 5: Try Demo Mode (Full)

Want to see it in action first? The Full stack has a simulator:

```bash
# Start with demo data (generates realistic logs automatically)
docker compose --profile demo up -d
```

This runs a simulator that generates logs from 5 fake services including payment failures, auth attacks, and database slowdowns, so you can test the AI without connecting your real apps. With the bundled Ollama container, use `docker compose --profile ollama --profile demo up -d`. Stop the simulator with `docker compose stop simulator`. The simulator posts to the address in `API_URL` (default `http://localhost:3000`), so a CLI you built yourself can also point it at Lite: `API_URL=http://localhost:3000 ./target/release/logai-simulate`.

---

## ⚙️ Configuration

Settings are environment variables. With Compose put them in `.env` (`./setup.sh` writes it for you); with `docker run` pass them with `-e`. [.env.example](.env.example) lists every setting with its default.

### Remote access

**Lite:** open `http://your-server:3000` from any machine. IP addresses, single-label names (`tower`, `nas`) and local names (`.lan`, `.local`, `.home`, `.home.arpa`, `.internal`) work as they are. Any other name, such as a reverse proxy's `stratum.example.com` or a Tailscale name, must be listed in `STRATUM_ALLOWED_HOSTS`, or Stratum answers with a 403 page that says so. That rule blocks DNS rebinding attacks. Set `LOGAI_API_KEY` before you open Stratum to more than your own network, and use HTTPS through a reverse proxy for access from outside. Details: [Login and API key](docs/lite.md#login-and-api-key), [Host names](docs/lite.md#host-names).

**Full:** no host setting is needed. Open `http://your-server:3001` from any machine and the dashboard works.

- The browser only talks to the dashboard on port **3001**. The dashboard server forwards API calls to the API over the Docker network.
- Port **3000** (the API) only needs to be reachable for the `logai` CLI and for apps sending logs. You can firewall it if nothing outside the server uses it.
- The dashboard only forwards what it needs: reading logs, search, stats, anomalies, services and chat. Sending logs (`POST /api/logs`, `/api/logs/raw`) is not possible through port 3001.
- If you set `LOGAI_API_KEY`, the dashboard adds it to those calls for you. The key never reaches the browser, but anyone who can open the dashboard can read your logs and use chat, so keep port 3001 private or put it behind your own login.
- Other websites cannot use the dashboard's API calls: cross-site requests and chat requests that are not JSON are refused.
- Set `DASHBOARD_ALLOWED_HOSTS` to the names you open the dashboard with (for example `DASHBOARD_ALLOWED_HOSTS=stratum.lan,192.168.1.100:3001`). Requests for any other host name get a 403, which blocks DNS rebinding attacks. An entry without a port matches any port. Leave it empty to allow all; the dashboard logs a warning if `LOGAI_API_KEY` is set and this list is empty.
  - IPv6 addresses must use brackets, for example `[::1]` or `[fd00::5]:3001`.
  - Behind a reverse proxy, the dashboard may see the proxy's internal host name instead of the public one. List whatever Host reaches the dashboard, or configure the proxy to pass the original Host header.
- Chat waits up to 5 minutes for an answer (`API_PROXY_TIMEOUT_MS`, default and maximum `300000` milliseconds), since a local model on CPU can be slow (see [Slow answers](#slow-answers-on-cpu)).
- Advanced: to make the browser call a separate API directly, build the dashboard with `NEXT_PUBLIC_API_URL` set (for example `docker build --build-arg NEXT_PUBLIC_API_URL=https://api.example.com/api ./dashboard`). It is fixed at build time. This mode cannot work with `LOGAI_API_KEY` set, because the browser has no key.

### Option 1: Local AI with Ollama (Default - Runs Locally)

Out of the box Stratum uses Ollama with `llama3.2:3b`. Nothing leaves your
machine and no API key is needed. After the first download of the images and
the model, it works offline. There are two ways to run Ollama.

**A. Ollama already installed on this machine**

```bash
LLM_PROVIDER=ollama
OLLAMA_URL=http://host.docker.internal:11434  # Use this for Docker
OLLAMA_MODEL=llama3.2:3b  # or any model you have pulled
```

```bash
ollama pull llama3.2:3b
ollama serve
```

> **Note:** Use `host.docker.internal` when running in Docker (with `docker run`, also pass `--add-host host.docker.internal:host-gateway`, as in the quick start). Use `localhost` only for local development outside Docker. On Linux, Ollama listens on `127.0.0.1` by default, so start it listening on `0.0.0.0` (`OLLAMA_HOST=0.0.0.0 ollama serve`, or set `OLLAMA_HOST=0.0.0.0` in its systemd service) for Docker containers to reach it. `./setup.sh` warns you when it sees Ollama listening on `127.0.0.1` only.

**Ollama on another machine, or in its own container** (common on Unraid and Proxmox): point `OLLAMA_URL` at it, for example `OLLAMA_URL=http://192.168.1.50:11434`, and pull the model there.

**B. Bundled Ollama container (nothing to install)**

`./setup.sh` option 2 does all of this for you, including the model download.
By hand, put these in `.env` (next to `docker-compose.lite.yml` or `docker-compose.yml`, both have the `ollama` service):

```bash
LLM_PROVIDER=ollama
COMPOSE_PROFILES=ollama          # Compose reads this from .env and starts the ollama service
OLLAMA_URL=http://ollama:11434   # The container's address on the Compose network
OLLAMA_MODEL=llama3.2:3b
```

Then start the stack and download the model once (it is kept in the
`ollama_data` volume):

```bash
docker compose up -d
docker compose exec ollama ollama pull llama3.2:3b
```

The container also listens on `127.0.0.1:11435` (this machine only; change it
with `STRATUM_OLLAMA_HOST_PORT`), for running the API outside Docker:
`./dev.sh` switches `OLLAMA_URL` to `http://localhost:11435` for you; use that
URL for other runs outside Docker.
`STRATUM_OLLAMA_IMAGE_TAG` picks the Ollama image version (default `0.40.22`).

#### Using an NVIDIA GPU

The bundled container runs on CPU. To use an NVIDIA GPU, install the
[NVIDIA Container Toolkit](https://docs.nvidia.com/datacenter/cloud-native/container-toolkit/latest/install-guide.html)
and add the GPU override:

```bash
docker compose -f docker-compose.yml -f docker-compose.gpu.yml --profile ollama up -d

# Or make it permanent by adding this line to .env (Lite: docker-compose.lite.yml first):
# COMPOSE_FILE=docker-compose.yml:docker-compose.gpu.yml
```

#### Picking a model

| Model | Download | RAM needed (roughly) | Notes |
|---|---|---|---|
| `llama3.2:3b` | ~2 GB | ~4 GB | default, quick even on CPU |
| `llama3.1:8b` | ~5 GB | ~8 GB | better answers |
| `qwen2.5:14b` | ~9 GB | ~16 GB | better still, slow without a GPU |

Bigger models give better answers but take longer, especially on CPU. With a
GPU, the model needs to fit in GPU memory instead. Stratum asks Ollama for an
8192-token context so a full chat prompt fits; lower `OLLAMA_NUM_CTX` to save
memory.

**Checking it works:** at startup Stratum checks Ollama (retrying for
about 30 seconds while the container starts) and logs a clear hint if Ollama is
unreachable or the model is missing (`docker logs stratum` for Lite,
`docker compose logs api` for Full). Chat then
answers with HTTP 503 and the same hint, for example
`Run: ollama pull llama3.2:3b`, instead of failing silently. The same goes for
Ollama running out of memory, crashing, being busy, or `OLLAMA_URL` pointing
at the wrong path.

#### Slow answers on CPU

- Each model call may take up to `OLLAMA_TIMEOUT_SECS` (default 240 seconds).
  After that chat answers with HTTP 503 and suggests a smaller model, a lower
  `OLLAMA_NUM_CTX` or a GPU. Most chats make one call; a causal "why"
  question can make a few.
- Full: the dashboard waits up to `API_PROXY_TIMEOUT_MS` for the whole chat
  (default 300000, so 5 minutes, which is also the maximum: Node stops waiting
  after 300 seconds anyway). If you lower it, keep `OLLAMA_TIMEOUT_SECS` below
  `API_PROXY_TIMEOUT_MS / 1000` so the hint arrives before the dashboard gives
  up. If "why" questions still time out, use a smaller model or a GPU.
- Stratum asks Ollama to keep the model loaded for 30 minutes after each
  question (`OLLAMA_KEEP_ALIVE=30m`), so the next question does not wait for
  it to load again. Use `-1` to keep it loaded, `0` to free the memory at once.

### Option 2: Cloud LLM (Groq - Optional, Free Tier)

Groq answers faster than a local model on most machines. The trade-off: your
question and the matching log snippets are sent to Groq.

> **Upgrading from 0.1?** Groq used to be the default. If your `.env` has a
> `GROQ_API_KEY` but no `LLM_PROVIDER` line, Stratum now uses Ollama (setup and
> the API log a warning). Add `LLM_PROVIDER=groq` to keep using Groq.

```bash
LLM_PROVIDER=groq

# Get free key at https://console.groq.com
GROQ_API_KEY=gsk_your_key_here

# Optional. Defaults to openai/gpt-oss-20b (LOGAI_GROQ_MODEL is read as an older name for it)
GROQ_MODEL=openai/gpt-oss-20b
```

Groq retires models regularly, and a retired name returns
`500 model_not_found` on every request. List what your account can actually
use before picking one:

```bash
curl https://api.groq.com/openai/v1/models \
  -H "Authorization: Bearer $GROQ_API_KEY"
```

Verified on a free account, with latency for a short log-analysis prompt:

| Model | Latency | Notes |
|---|---|---|
| `openai/gpt-oss-20b` | ~650ms | default |
| `qwen/qwen3.8-27b` | ~170ms | fastest, most concise answers |
| `openai/gpt-oss-120b` | ~920ms | more detail |
| `groq/compound-mini` | ~1800ms | verbose |

### Option 3: Smarter Query Understanding (TypeSafe Jev - Optional)

Stratum works out of the box using keyword rules to work out what a question
means. Those rules only recognise the words they were written for: intent
detection keys off `starts_with("why")`, and service detection matches a
fixed list of 17 names, so a query about your `payments-api` or
`ledger-worker` silently matches nothing and searches unfiltered.

Set a TypeSafe key and a System One model classifies instead. It returns a
typed answer plus a calibrated confidence, so low-confidence filters are
dropped rather than guessed:

```bash
# Optional. Get a key at https://console.typesafe.ai
TYPESAFE_API_KEY=ts_your_key_here

# Optional. Defaults to jev-latest
# JEV_MODEL=jev-1.13.0
```

Leave it blank and everything falls back to the keyword rules, so the
local Ollama setup is unaffected.

Compare the two paths on your own queries:

```bash
cargo run -p logai-rag --example jev_smoke
```

```
QUERY                                    RULES              JEV
why did payments-api throw 500s at 3am   Causal / api       Causal / payments-api
anything weird with the ledger worker    Search / -         Search / ledger-worker
walk me through request 7f3a92           Search / -         Trace  / -
give me the gist of last night           Search / -         Summary / -
```

Note row one: the regex matches the substring `api` inside `payments-api`
and filters to a service that does not exist, which returns nothing.

### Images and versions

`setup.sh` and `docker compose up` run prebuilt images from GitHub Container Registry, so nothing is compiled on your machine:

- `ghcr.io/yedasavg/stratum-lite` (Stratum Lite: everything in one container)
- `ghcr.io/yedasavg/stratum` (Full: API, worker, anomaly runner and CLI tools)
- `ghcr.io/yedasavg/stratum-dashboard` (Full: the dashboard)

All are published for **linux/amd64** and **linux/arm64** (Apple Silicon Macs, AWS Graviton and other 64-bit ARM machines). They run as a non-root user.

**Pin a version (recommended).** By default Compose uses `latest`. To stay on one release, set it in `.env`:

```bash
STRATUM_VERSION=0.3.0
```

To upgrade later, change that line and run `docker compose pull && docker compose up -d`. With `docker run`, use the tag in the image name (`ghcr.io/yedasavg/stratum-lite:0.3.0`).

**Build from source instead.** For contributors, or if the images cannot be downloaded:

```bash
docker compose -f docker-compose.lite.yml -f docker-compose.lite.build.yml up -d --build   # Lite
docker compose -f docker-compose.yml -f docker-compose.build.yml up -d --build             # Full
# or: STRATUM_BUILD_FROM_SOURCE=1 ./setup.sh
```

If the Stratum images cannot be downloaded (no network access to ghcr.io, no images published for that version yet, or the images are not public yet), `setup.sh` says so and builds from source automatically.

### Optional Settings

```bash
# Require a login (Lite) or an API key (Full)
LOGAI_API_KEY=a-long-random-key   # openssl rand -hex 24

# Logs sent to the LLM per answer (default 25)
LOGAI_MAX_CONTEXT_LOGS=25

# Alerts: one variable per channel, see docs/notifications.md
STRATUM_NTFY_URL=https://ntfy.sh/your-hard-to-guess-topic

# Optional: path to anomaly rules file
# Default: Lite reads /data/anomaly-rules.toml when it exists, else the
# bundled config/anomaly-rules.toml
# ANOMALY_CONFIG=config/anomaly-rules.toml
```

In the Full stack, the `anomaly` service mounts `./config` read-only, so edits to `config/anomaly-rules.toml` (check interval, rules, and per-rule cooldowns) apply on restart. In Lite, put your own copy at `/data/anomaly-rules.toml` ([how](docs/notifications.md#rules-file)). To run the Full runner outside Docker:

```bash
RUST_LOG=info cargo run -p logai-anomaly --bin anomaly-runner
```

---

## ❓ FAQ

### "Do I need to pay for anything?"

No.
- **Default:** Ollama runs the AI model on your own machine, free (no API key needed, and it works offline after the first download)
- **Optional:** Groq API has a free tier
- Everything else runs locally in Docker

### "How many logs can it handle?"

- **Lite:** about 1.1 million logs a day was tested with 173 to 289 MB of memory. The SQLite store wrote 200,000 rows a second in benchmarks, so storage is rarely the limit. The per-container rate limit (200 lines a second, bursts of 2,000) protects it from one runaway container.
- **Full, ingestion:** the API accepts 50,000+ logs/second ([stress test](#-running-benchmarks))
- **Full, processing:** the worker embeds every log for search, which is the slow step. On a 16-core laptop CPU it stored about 150 logs/second, so a big import takes a while to appear in full
- **Search:** in Lite benchmarks, a search by meaning over 200,000 stored patterns took about 110 ms, and the newest 100 logs of 1 million about a millisecond

### "Can I use my own LLM?"

Yes, that is the default. Set `OLLAMA_MODEL` to any model you have pulled in Ollama and point `OLLAMA_URL` at your Ollama instance (or use the bundled container). No Groq API key required.

### "Is my data sent anywhere?"

Not with the default setup: Ollama runs on your machine, so nothing leaves it.
If you switch to Groq, your question and the relevant log snippets go to Groq
for analysis. Alerts go to the notification service you configure (ntfy.sh,
Discord and so on) with the rule, service and counts, not your log lines. Your
raw logs always stay local.

### "Can I move my data between Lite and Full?"

Not yet. They store logs differently, and there is no migration tool. You can run both side by side while you try Lite.

### "It's not working!"

**Lite:**

```bash
docker ps                                     # is it running and healthy?
docker logs stratum                           # startup problems, Ollama hints, collector state
curl http://localhost:3000/api/status         # model, collector, queue and storage
```

The [Lite troubleshooting](docs/lite.md#troubleshooting) section covers the common ones: collector off, permissions, Ollama not reachable, the 403 host page and 429.

**Full:**

```bash
# Check if all services are running
docker compose ps

# Check logs for errors (the API says here if Ollama is unreachable or the model is missing)
docker compose logs api

# Chat says the model is not installed? Pull it:
ollama pull llama3.2:3b                               # Ollama on this machine
docker compose exec ollama ollama pull llama3.2:3b    # bundled container

# Common fixes:
docker compose down
docker compose pull
docker compose up -d
```

---

## 🧪 Running Benchmarks

```bash
# Run parsing benchmarks
cargo bench -p logai-core --bench parsing

# Run RAG benchmarks
cargo bench -p logai-rag --bench rag

# Lite storage (1M rows, vectors)
cargo bench -p logai-store-lite --bench lite

# Stress test (API must be running)
cargo run --release --bin logai-stress -- --rate 10000 --total 100000
```

---

## 🤝 Contributing

1. Fork the repo
2. Create a branch (`git checkout -b feature/awesome`)
3. Make your changes
4. Run the checks from [CONTRIBUTING.md](CONTRIBUTING.md) (fmt, clippy, tests)
5. Push and create a PR

[CONTRIBUTING.md](CONTRIBUTING.md) covers running your changes in Docker and adding a log format.

---

## 📜 License

Licensed under the [Apache License 2.0](LICENSE).

---

If Stratum is useful to you, a star on GitHub helps other people find it.

<p align="center">
  <a href="https://github.com/YEDASAVG/Stratum">
    <img src="https://img.shields.io/github/stars/YEDASAVG/Stratum?style=social" alt="GitHub stars">
  </a>
</p>
