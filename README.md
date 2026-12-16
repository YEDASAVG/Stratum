<h1 align="center">Stratum</h1>

<p align="center">
  <strong>🧠 Ask your logs questions. Get answers in plain English.</strong>
</p>

<p align="center">
  <a href="#-one-command-setup">Setup</a> •
  <a href="#-what-can-it-do">Features</a> •
  <a href="#-how-it-works">How It Works</a> •
  <a href="#-faq">FAQ</a>
</p>

<p align="center">
  <a href="https://github.com/YEDASAVG/Stratum/actions/workflows/ci.yml"><img src="https://github.com/YEDASAVG/Stratum/actions/workflows/ci.yml/badge.svg" alt="CI"></a>
  <a href="https://github.com/YEDASAVG/Stratum/releases"><img src="https://img.shields.io/github/v/release/YEDASAVG/Stratum" alt="Release"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-Apache%202.0-blue" alt="License"></a>
</p>

<p align="center">
  <img src="https://img.shields.io/badge/Rust-000000?style=for-the-badge&logo=rust&logoColor=white" alt="Rust">
  <img src="https://img.shields.io/badge/Next.js-black?style=for-the-badge&logo=next.js&logoColor=white" alt="Next.js">
  <img src="https://img.shields.io/badge/Docker-2496ED?style=for-the-badge&logo=docker&logoColor=white" alt="Docker">
  <img src="https://img.shields.io/badge/ClickHouse-FFCC01?style=for-the-badge&logo=clickhouse&logoColor=black" alt="ClickHouse">
</p>

---

## 🤔 What is this?

You know how you have thousands of log files and when something breaks, you spend hours searching through them?

**Stratum fixes that.**

Instead of this:
```bash
grep -r "error" /var/log/ | grep "payment" | grep "timeout" | head -50
# 😫 Still no idea what's wrong...
```

You just ask:
```
"Why did payments fail last night?"
```

And get:
```
The payment failures occurred due to a database connection timeout.
At 2:47 AM, the connection pool was exhausted because of a memory leak
in the order-service. Here's the root cause chain:

1. 02:30 - Memory usage exceeded 90%
2. 02:45 - Connection pool warnings started
3. 02:47 - First payment timeout
4. 02:52 - Service restarted automatically

Recommendation: Increase connection pool size and fix the memory leak
in OrderProcessor.java line 234.
```

---

## 🚀 One-Command Setup

### Prerequisites
- [Docker](https://docs.docker.com/get-docker/) installed, with the Compose plugin (`docker compose`)
- That's all. Stratum runs its AI model locally with [Ollama](https://ollama.com), with no API key. After the first download of the images and the model, it works offline. Use the Ollama you already have, or let setup run Ollama in a Docker container for you.
- Optional: a free [Groq API key](https://console.groq.com) if you prefer a fast cloud model

### Let's Go!

```bash
# 1. Clone the repo
git clone https://github.com/YEDASAVG/Stratum.git
cd Stratum

# 2. Run setup. It asks where the AI model runs:
#    1) Ollama on this machine  2) Ollama in Docker (bundled)  3) Groq cloud
./setup.sh

# Or run non-interactively:
# LLM_PROVIDER=ollama ./setup.sh                        # Ollama on this machine
# LLM_PROVIDER=ollama OLLAMA_MODE=bundled ./setup.sh    # Ollama in Docker
# GROQ_API_KEY=gsk_... ./setup.sh                       # Groq cloud

# 3. Open your browser
# Dashboard: http://localhost:3001
```

**That's it. You're done.** 🎉

### Prebuilt images (no Rust build)

`setup.sh` downloads ready-made images from GitHub Container Registry, so a fresh install starts in about a minute instead of compiling Rust for 5 to 10 minutes:

- `ghcr.io/yedasavg/stratum` (API, worker, anomaly runner and CLI tools)
- `ghcr.io/yedasavg/stratum-dashboard` (the dashboard)

Both are published for **linux/amd64** and **linux/arm64** (Apple Silicon Macs, AWS Graviton and other 64-bit ARM machines). They run as a non-root user.

**Pin a version (recommended).** By default Compose uses `latest`. To stay on one release, set it in `.env`:

```bash
STRATUM_VERSION=0.2.0
```

To upgrade later, change that line and run `docker compose pull && docker compose up -d`.

**Build from source instead.** For contributors, or if the images cannot be downloaded:

```bash
docker compose -f docker-compose.yml -f docker-compose.build.yml up -d --build
# or: STRATUM_BUILD_FROM_SOURCE=1 ./setup.sh
```

If the Stratum images cannot be downloaded (no network access to ghcr.io, no images published for that version yet, or the images are not public yet), `setup.sh` says so and builds from source automatically.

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
keywords, and says how confident it is - so an ambiguous question is answered
carefully instead of confidently wrong. See
[TypeSafe Jev](#option-3-smarter-query-understanding-typesafe-jev---optional).

### 🔍 Smart Search (Not Just Keywords)

Search for `"database connection issues"` and it finds:
- `Connection refused to postgres:5432`
- `MySQL timeout after 30s`
- `Redis reconnection failed`

Even though none of them contain "database connection issues"!

### 🚨 Automatic Anomaly Detection

The `anomaly` service watches ClickHouse logs on a schedule using rules in `config/anomaly-rules.toml` and alerts you when:
- Error counts, error rates, or log volume spike above baseline (statistical rules)
- Metrics cross a configured threshold, such as a service going quiet (volume drop)

Set `SLACK_WEBHOOK_URL` to receive alerts in Slack.

### 📊 Beautiful Dashboard

- Real-time log explorer
- AI chat interface
- Anomaly timeline
- Service health overview

---

## 🏗️ How It Works

```
┌─────────────────────────────────────────────────────────────────────┐
│                         YOUR LOGS                                    │
│  (nginx, apache, apps, anything)                                    │
└─────────────────────────────────────────────────────────────────────┘
                                │
                                ▼
┌─────────────────────────────────────────────────────────────────────┐
│                         LOG AI                                       │
│  ┌─────────────┐  ┌─────────────┐  ┌─────────────┐                 │
│  │   Parser    │  │  Embeddings │  │   Search    │                 │
│  │ nginx,json  │  │   (AI)      │  │   (Qdrant)  │                 │
│  └─────────────┘  └─────────────┘  └─────────────┘                 │
│         │                │                │                         │
│         ▼                ▼                ▼                         │
│  ┌─────────────┐  ┌─────────────┐  ┌─────────────┐                 │
│  │  ClickHouse │  │ Ollama/Groq │  │  Dashboard  │                 │
│  │  (Storage)  │  │   (LLM)     │  │  (Next.js)  │                 │
│  └─────────────┘  └─────────────┘  └─────────────┘                 │
│                                                                     │
│  ┌───────────────────────────────────────────────┐                 │
│  │  Jev (optional): typed query classification   │                 │
│  │  intent / service / severity + confidence     │                 │
│  └───────────────────────────────────────────────┘                 │
└─────────────────────────────────────────────────────────────────────┘
                                │
                                ▼
                    ┌─────────────────────┐
                    │  "The error was     │
                    │   caused by..."     │
                    └─────────────────────┘
```

**In Simple Terms:**
1. Your logs go in
2. AI understands what they mean
3. You ask questions
4. You get answers

---

## 📁 Project Structure

```
log-intelligence/
├── 🚀 setup.sh              # One-command setup
├── 🐳 docker-compose.yml    # All services defined here
├── 🐳 docker-compose.build.yml  # Build images from source instead of pulling
├── 📄 Dockerfile            # Rust backend container
│
├── crates/                  # Rust code (the backend)
│   ├── logai-api/           # HTTP API server
│   ├── logai-core/          # Log parsers
│   ├── logai-rag/           # AI/search engine
│   ├── logai-worker/        # Background processor
│   ├── logai-anomaly/       # Anomaly detection
│   └── logai-cli/           # Terminal commands
│
└── dashboard/               # Next.js frontend
    ├── 🐳 Dockerfile
    └── src/
        └── app/             # React pages
```

---

## 🛠️ Commands

### Docker (Recommended)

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

### CLI Commands

```bash
# Check if everything is running
logai status

# Search logs
logai search "timeout error"

# Ask AI a question  
logai ask "What caused the crash at 3am?"

# Interactive chat mode (keeps context)
logai chat

# Import your log files
logai ingest /var/log/nginx/access.log --format nginx --service my-nginx

# View recent logs
logai logs --limit 50

# System statistics
logai stats
```

> **Tip:** The CLI binary is at `./target/release/logai` after building

---

## 🔌 Supported Log Formats

| Format | Example |
|--------|---------|
| **JSON** | `{"level":"error","message":"Connection failed"}` |
| **Nginx** | `192.168.1.1 - - [10/Feb/2026:14:00:00 +0000] "GET /api" 500` |
| **Apache** | `[Tue Feb 10 14:00:00 2026] [error] Connection refused` |
| **Syslog** | `Feb 10 14:00:00 server sshd[1234]: Failed password` |
| **Proxmox** | `Feb 23 14:00:00 pve1 pveproxy[1234]: starting worker` |

Don't see your format? The AI figures it out automatically for most logs!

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

### Option 2: From Existing Log Files

Already have log files? Import them with the CLI:

```bash
# Nginx access logs
logai ingest /var/log/nginx/access.log --format nginx --service nginx

# Apache logs  
logai ingest /var/log/apache2/error.log --format apache --service apache

# Syslog
logai ingest /var/log/syslog --format syslog --service linux

# Proxmox VE logs
logai ingest /var/log/pveproxy/access.log --format proxmox --service proxmox

# JSON logs (common with Docker)
logai ingest /var/log/myapp/app.log --format json --service my-app
```

> **Note:** The CLI binary is called `logai`. After building, find it at `./target/release/logai`

### Option 3: From Docker Containers

**Using Docker logging driver:**
```yaml
# docker-compose.yml for YOUR app
services:
  my-app:
    image: your-app:latest
    logging:
      driver: "fluentd"
      options:
        fluentd-address: "localhost:24224"
        tag: "my-app"
```

**Or just pipe Docker logs:**
```bash
# One-liner to send all container logs
docker logs -f my-container 2>&1 | while read line; do
  curl -s -X POST http://localhost:3000/api/logs \
    -H "Content-Type: application/json" \
    -d "{\"message\": \"$line\", \"service\": \"my-container\"}"
done
```

### Option 4: Using Log Forwarders

**Fluent Bit** (lightweight, recommended)
```ini
# fluent-bit.conf
[OUTPUT]
    Name        http
    Match       *
    Host        localhost
    Port        3000
    URI         /api/logs
    Format      json
```

**Vector** (by Datadog)
```toml
# vector.toml
[sinks.stratum]
type = "http"
inputs = ["your_source"]
uri = "http://localhost:3000/api/logs"
encoding.codec = "json"
```

**Filebeat**
```yaml
# filebeat.yml
output.http:
  hosts: ["http://localhost:3000/api/logs"]
  codec.json:
    pretty: false
```

### Option 5: Try Demo Mode

Want to see it in action first? Start with simulated logs:

```bash
# Start with demo data (generates realistic logs automatically)
docker compose --profile demo up -d
```

This runs a simulator that generates logs from 5 fake services including payment failures, auth attacks, and database slowdowns - so you can test the AI without connecting your real apps.

---

## ⚙️ Configuration

Create a `.env` file (or run `./setup.sh` which does this for you).

### Remote Deployment (Server/VPS)

No host setting is needed. Open `http://your-server:3001` from any machine and the dashboard works.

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

> **Note:** Use `host.docker.internal` when running in Docker. Use `localhost` only for local development outside Docker. On Linux, Ollama listens on `127.0.0.1` by default, so start it listening on `0.0.0.0` (`OLLAMA_HOST=0.0.0.0 ollama serve`, or set `OLLAMA_HOST=0.0.0.0` in its systemd service) for Docker containers to reach it. `./setup.sh` warns you when it sees Ollama listening on `127.0.0.1` only.

**B. Bundled Ollama container (nothing to install)**

`./setup.sh` option 2 does all of this for you, including the model download.
By hand, put these in `.env`:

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

The container runs on CPU. To use an NVIDIA GPU, install the
[NVIDIA Container Toolkit](https://docs.nvidia.com/datacenter/cloud-native/container-toolkit/latest/install-guide.html)
and add the GPU override:

```bash
docker compose -f docker-compose.yml -f docker-compose.gpu.yml --profile ollama up -d

# Or make it permanent by adding this line to .env:
# COMPOSE_FILE=docker-compose.yml:docker-compose.gpu.yml
```

**Picking a model**

| Model | Download | RAM needed (roughly) | Notes |
|---|---|---|---|
| `llama3.2:3b` | ~2 GB | ~4 GB | default, quick even on CPU |
| `llama3.1:8b` | ~5 GB | ~8 GB | better answers |
| `qwen2.5:14b` | ~9 GB | ~16 GB | better still, slow without a GPU |

Bigger models give better answers but take longer, especially on CPU. With a
GPU, the model needs to fit in GPU memory instead. Stratum asks Ollama for an
8192-token context so a full chat prompt fits; lower `OLLAMA_NUM_CTX` to save
memory.

**Checking it works:** when the API starts it checks Ollama (retrying for
about 30 seconds while the container starts) and logs a clear hint if Ollama is
unreachable or the model is missing (`docker compose logs api`). Chat then
answers with HTTP 503 and the same hint, for example
`Run: ollama pull llama3.2:3b`, instead of failing silently. The same goes for
Ollama running out of memory, crashing, being busy, or `OLLAMA_URL` pointing
at the wrong path.

#### Slow answers on CPU

- Each model call may take up to `OLLAMA_TIMEOUT_SECS` (default 240 seconds).
  After that chat answers with HTTP 503 and suggests a smaller model, a lower
  `OLLAMA_NUM_CTX` or a GPU. Most chats make one call; a causal "why"
  question can make a few.
- The dashboard waits up to `API_PROXY_TIMEOUT_MS` for the whole chat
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

# Optional. Defaults to openai/gpt-oss-20b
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

### Optional Settings

```bash
# Protect your API
LOGAI_API_KEY=your-secret-key

# Logs sent to the LLM per answer (default 25)
LOGAI_MAX_CONTEXT_LOGS=25

# Anomaly alerts in Slack (optional)
# Setting a non-empty webhook enables Slack in the anomaly runner and overrides
# [slack] in config/anomaly-rules.toml. Leave blank to keep the TOML settings.
SLACK_WEBHOOK_URL=https://hooks.slack.com/...

# Optional: path to anomaly rules file (default: config/anomaly-rules.toml)
# ANOMALY_CONFIG=config/anomaly-rules.toml
```

In Docker, the `anomaly` service runs `anomaly-runner` automatically and mounts `./config` read-only, so edits to `config/anomaly-rules.toml` (check interval, rules, and per-rule cooldowns) apply on restart. To run it outside Docker:

```bash
RUST_LOG=info cargo run -p logai-anomaly --bin anomaly-runner
```

---

## ❓ FAQ

### "Do I need to pay for anything?"

**Nope!**
- **Default:** Ollama runs the AI model on your own machine, 100% free (no API key needed, and it works offline after the first download)
- **Optional:** Groq API has a generous free tier (enough for personal use)
- All infrastructure runs locally in Docker

### "How many logs can it handle?"

- **Ingestion**: 50,000+ logs/second
- **Storage**: Millions of logs (ClickHouse is crazy efficient)
- **Search**: <100ms response time

### "Can I use my own LLM?"

Yes, that is the default. Set `OLLAMA_MODEL` to any model you have pulled in Ollama and point `OLLAMA_URL` at your Ollama instance (or use the bundled container). No Groq API key required.

### "Is my data sent anywhere?"

Not with the default setup: Ollama runs on your machine, so nothing leaves it.
If you switch to Groq, your question and the relevant log snippets go to Groq
for analysis. Your raw logs always stay local in Docker volumes.

### "It's not working!"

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

## 🆚 Why Stratum vs Others?

| Feature | Stratum | Datadog | Splunk | ELK |
|---------|-------|---------|--------|-----|
| **Price** | Free | $$$$ | $$$$ | Free |
| **Setup Time** | 1 min | Hours | Hours | Hours |
| **AI Chat** | ✅ | ✅ | ❌ | ❌ |
| **Self-Hosted** | ✅ | ❌ | ❌ | ✅ |
| **Semantic Search** | ✅ | ❌ | ❌ | ❌ |
| **Root Cause Analysis** | ✅ Auto | Manual | Manual | Manual |

---

## 🧪 Running Benchmarks

```bash
# Run parsing benchmarks
cargo bench -p logai-core --bench parsing

# Run RAG benchmarks
cargo bench -p logai-rag --bench rag

# Stress test (API must be running)
cargo run --release --bin logai-stress -- --rate 10000 --total 100000
```

---

## 🤝 Contributing

1. Fork the repo
2. Create a branch (`git checkout -b feature/awesome`)
3. Make your changes
4. Run tests (`cargo test`)
5. Push and create a PR

---

## 📜 License

Licensed under the [Apache License 2.0](LICENSE) - use it freely, with patent protection included!

---

## ⭐ Star This Repo!

If Stratum saved you time debugging, give it a star! It helps others find it.

<p align="center">
  <a href="https://github.com/YEDASAVG/Stratum">
    <img src="https://img.shields.io/github/stars/YEDASAVG/Stratum?style=social" alt="GitHub stars">
  </a>
</p>

---

<p align="center">
  Built with ❤️ and mass amounts of ☕
</p>
