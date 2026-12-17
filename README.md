<h1 align="center">Stratum</h1>

<p align="center">
  <strong>🧠 Ask your logs questions. Get answers in plain English.</strong><br>
  Self-hosted, runs on your own hardware, with a local AI model by default.
</p>

<p align="center">
  <a href="#-quick-start">Quick start</a> •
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

![Asking Stratum a question in the dashboard](docs/images/dashboard-chat.png)

---

## 🚀 Quick start

**You need:** [Docker](https://docs.docker.com/get-docker/) with the Compose plugin (`docker compose version` works), and about 8 GB of RAM for the stack plus the default model ([details](#-hardware)).

```bash
git clone https://github.com/YEDASAVG/Stratum.git && cd Stratum
./setup.sh
# then open http://localhost:3001
```

`./setup.sh` asks one question, where the AI model runs:

| Choice | Pick it when |
|---|---|
| **1) Ollama on this machine** | You already run Ollama. It is suggested when Ollama answers on port 11434. |
| **2) Ollama in Docker** | You have no Ollama. Setup starts a bundled Ollama container and downloads `llama3.2:3b` (about 2 GB) once. |
| **3) Groq cloud** | You want fast answers and accept that your question and matching log lines go to Groq. Needs a free API key. |

Then it writes `.env`, downloads the prebuilt Stratum images from GitHub Container Registry, starts everything and waits for the API to be healthy.

> **Note:** until the first prebuilt images (v0.2.0) are published, the download fails and `setup.sh` builds the images from source instead. That works, it just takes 5 to 10 minutes the first time.

Running it on a server? Open `http://<server-ip>:3001` from any machine, no extra setting needed ([details](#remote-deployment-servervps)).

<details>
<summary>Run setup without questions</summary>

```bash
LLM_PROVIDER=ollama ./setup.sh                        # 1) Ollama on this machine
LLM_PROVIDER=ollama OLLAMA_MODE=bundled ./setup.sh    # 2) Ollama in Docker
GROQ_API_KEY=gsk_... ./setup.sh                       # 3) Groq cloud
STRATUM_BUILD_FROM_SOURCE=1 ./setup.sh                # always build the images locally
STRATUM_SETUP=full ./setup.sh                         # Full instead of Lite (STRATUM_SETUP=lite is the default)
```

`OLLAMA_MODEL=llama3.1:8b` picks another model. `setup.sh` only asks when there is no `.env` yet: delete `.env` to choose again.
</details>

---

## 📨 Send your first logs

**1. Try the demo data.** A simulator sends realistic logs from five fake services, with payment failures, login attacks and a slow database mixed in:

```bash
docker compose --profile demo up -d
# With the bundled Ollama container (choice 2), name both profiles,
# because --profile replaces COMPOSE_PROFILES from .env:
docker compose --profile ollama --profile demo up -d
```

Stop it again with `docker compose stop simulator`.

**2. Send a log over HTTP** from a script or your app (port 3000 is the API):

```bash
curl -X POST http://localhost:3000/api/logs \
  -H "Content-Type: application/json" \
  -d '{"message": "Payment timeout after 30s", "level": "error", "service": "checkout"}'
```

**3. Import a log file with the `logai` CLI.** The CLI is already inside the Stratum image, so there is nothing to build. Run this from the Stratum folder and feed the file on standard input:

```bash
docker compose exec -T api ./logai ingest /dev/stdin --format nginx --service nginx < /var/log/nginx/access.log
```

`--format` is one of `json`, `nginx`, `apache`, `syslog` or `proxmox`. Files over about 2 MB need splitting first ([how](#large-files)).

Now open http://localhost:3001 and ask something like *"What errors happened in the last hour?"*

More ways in: [Connect your logs](#-connect-your-logs), [Docker container logs](docs/docker-logs.md), [Proxmox host logs](docs/proxmox.md#send-proxmox-logs).

| Overview | Logs |
|---|---|
| ![Dashboard overview with log, service and error counts](docs/images/dashboard-overview.png) | ![Log explorer with level and service filters](docs/images/dashboard-logs.png) |

---

## 💻 Hardware

Rough guidance, not hard limits. The stack has no memory limits set in Compose. With the demo data it used about 1 GB of RAM at idle (ClickHouse about 450 MB; Qdrant, the API and the worker about 130 to 170 MB each).

| Stratum itself | Minimum | Comfortable |
|---|---|---|
| ClickHouse, Qdrant, NATS, API, worker, dashboard | 2 CPU cores, 2 GB RAM | 4 CPU cores, 4 GB RAM |
| Disk | about 2.5 GB for the images, plus your logs | an SSD with room to grow |

The AI model comes on top. These numbers match [Picking a model](#picking-a-model):

| Model size | Example | Download | RAM on CPU | GPU instead | On CPU |
|---|---|---|---|---|---|
| 3B | `llama3.2:3b` (default) | ~2 GB | ~4 GB | 4 GB card | quick, even on CPU |
| 7B / 8B | `qwen2.5:7b`, `llama3.1:8b` | ~5 GB | ~8 GB | 8 GB card | about 30 to 60 seconds per answer in our test (`qwen2.5-coder:7b`, 16-core laptop CPU) |
| 14B | `qwen2.5:14b` | ~9 GB | ~16 GB | 12 GB card | slow, use a GPU |

- With a GPU, the model sits in GPU memory instead of RAM. See [Using an NVIDIA GPU](#using-an-nvidia-gpu) for the bundled container.
- The bundled Ollama image itself takes about 8.5 GB of disk. If you already run Ollama, choice 1 saves that.
- Stratum also downloads a small embedding model (about 90 MB) on first start.

---

## 🏠 Unraid, Proxmox and other hosts

- **[Unraid](docs/unraid.md):** run the stack from the command line, keep data in appdata, use your existing Ollama container, send container logs.
- **[Proxmox](docs/proxmox.md):** run it in a VM or LXC, send the Proxmox journal and `pveproxy` logs.
- **[Docker container logs](docs/docker-logs.md):** there is no built-in collector yet ([#6](https://github.com/YEDASAVG/Stratum/issues/6)). This page shows a workaround that works today.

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

Set `SLACK_WEBHOOK_URL` to receive alerts in Slack. More alert channels are planned ([#7](https://github.com/YEDASAVG/Stratum/issues/7)).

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
│                         STRATUM                                      │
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
Stratum/
├── 🚀 setup.sh              # One-command setup
├── 🐳 docker-compose.yml    # All services defined here
├── 🐳 docker-compose.build.yml  # Build images from source instead of pulling
├── 🐳 docker-compose.gpu.yml    # NVIDIA GPU for the bundled Ollama container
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
├── config/                  # Anomaly rules (anomaly-rules.toml)
├── docs/                    # Platform guides (Unraid, Proxmox, Docker logs)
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

The `logai` CLI ships inside the Stratum image. From the Stratum folder:

```bash
docker compose exec -T api ./logai stats
```

Or build it on your machine with `cargo build --release -p logai-cli` and use `./target/release/logai`. Both talk to the API at `http://localhost:3000` (change it with `--api-url`) and send `LOGAI_API_KEY` when it is set (or pass `--api-key`).

```bash
# Check that the API, Qdrant, ClickHouse and NATS answer
# (only meaningful on the host: inside the container it only sees the API)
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

If `LOGAI_API_KEY` is set, add `-H "X-API-Key: your-key"` to every request.

### Option 2: From Existing Log Files

Already have log files? Import them with the CLI. With Docker, run it inside the API container and pass the file on standard input (run these from the Stratum folder):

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

With a CLI you built yourself, pass the path instead: `logai ingest /var/log/syslog --format syslog --service linux`.

#### Large files

For every format except JSON, the CLI sends the whole file in one request, and the API refuses requests over 2 MB (`413 Payload Too Large`). Split bigger files into chunks of 5,000 lines first:

```bash
split -l 5000 /var/log/syslog /tmp/stratum-chunk-
for f in /tmp/stratum-chunk-*; do
  docker compose exec -T api ./logai ingest /dev/stdin --format syslog --service linux < "$f"
done
rm /tmp/stratum-chunk-*
```

Each line is embedded by the worker before it shows up, so a big import takes a few minutes to appear in full.

### Option 3: From Docker Containers

There is no built-in Docker log collector yet ([#6](https://github.com/YEDASAVG/Stratum/issues/6)). Until then, `docker logs` plus `jq` works well:

```bash
# Follow one container and send each new line as it appears
docker logs -f -t --since 1s my-container 2>&1 \
  | jq -R -c --unbuffered --arg svc my-container \
      'capture("^(?<ts>\\S+) (?<msg>.*)$") | select(.msg != "") | {timestamp: .ts, message: .msg, service: $svc}' \
  | while IFS= read -r line; do
      curl -s -o /dev/null -X POST http://localhost:3000/api/logs \
        -H "Content-Type: application/json" --data-binary "$line"
    done
```

[docs/docker-logs.md](docs/docker-logs.md) has a one-off import, log levels, running it in the background and an API key version.

### Option 4: Using Log Forwarders

Not supported out of the box yet. The API takes **one JSON object per request** on `POST /api/logs` (with at least a `message` field), or `{"format", "service", "lines": [...]}` on `POST /api/logs/raw`. Fluent Bit, Vector and similar tools send batches as JSON arrays or with other field names by default, so their plain HTTP outputs do not fit without extra transforms. Built-in collection is tracked in [#6](https://github.com/YEDASAVG/Stratum/issues/6).

### Option 5: Try Demo Mode

Want to see it in action first? Start with simulated logs:

```bash
# Start with demo data (generates realistic logs automatically)
docker compose --profile demo up -d
```

This runs a simulator that generates logs from 5 fake services including payment failures, auth attacks, and database slowdowns, so you can test the AI without connecting your real apps. With the bundled Ollama container, use `docker compose --profile ollama --profile demo up -d`. Stop the simulator with `docker compose stop simulator`.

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

**Ollama on another machine, or in its own container** (common on Unraid and Proxmox): point `OLLAMA_URL` at it, for example `OLLAMA_URL=http://192.168.1.50:11434`, and pull the model there.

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

#### Using an NVIDIA GPU

The bundled container runs on CPU. To use an NVIDIA GPU, install the
[NVIDIA Container Toolkit](https://docs.nvidia.com/datacenter/cloud-native/container-toolkit/latest/install-guide.html)
and add the GPU override:

```bash
docker compose -f docker-compose.yml -f docker-compose.gpu.yml --profile ollama up -d

# Or make it permanent by adding this line to .env:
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

### Images and versions

`setup.sh` and `docker compose up` run prebuilt images from GitHub Container Registry, so nothing is compiled on your machine:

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

- **Ingestion**: the API accepts 50,000+ logs/second ([stress test](#-running-benchmarks))
- **Processing**: the worker then embeds every log for search, which is the slow step. On a 16-core laptop CPU it stored about 150 logs/second, so a big import takes a while to appear in full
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
4. Run the checks from [CONTRIBUTING.md](CONTRIBUTING.md) (fmt, clippy, tests)
5. Push and create a PR

[CONTRIBUTING.md](CONTRIBUTING.md) covers running your changes in Docker and adding a log format.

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
