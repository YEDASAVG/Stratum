# Stratum Lite guide

Stratum Lite is one container: the dashboard, the API, log storage (SQLite), search, anomaly alerts and the Docker log collector. This page covers installing it, keeping its data safe, opening it to more than your own machine, and fixing the usual problems.

- [Install](#install)
- [Data and backups](#data-and-backups)
- [How long logs are kept](#how-long-logs-are-kept)
- [Login and API key](#login-and-api-key)
- [Host names](#host-names)
- [Docker socket access](#docker-socket-access)
- [Upgrading from v0.2.0](#upgrading-from-v020)
- [Troubleshooting](#troubleshooting)
- [All settings](#all-settings)

## Install

Pick one. All of them give you the dashboard and the API on port 3000.

### docker run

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

- `-v stratum-data:/data` keeps everything in a Docker volume. Use a host folder instead if you prefer, for example `-v /srv/stratum:/data`.
- The socket mount lets Stratum read container logs. Leave it out if you only send logs over HTTP. See [Docker socket access](#docker-socket-access) for what it allows.
- `OLLAMA_URL` points at Ollama on the same machine. Use `http://<ip>:11434` for Ollama elsewhere. Without Ollama, everything except chat works.
- `--stop-timeout 30` gives Stratum time to store what is still queued when it stops.
- To keep Stratum on this machine only, publish the port as `-p 127.0.0.1:3000:3000`.

Add more settings with `-e NAME=value`. To change a setting later, remove the container (`docker rm -f stratum`) and run the command again with the new value. The data stays in the volume.

### Docker Compose

The repository has [docker-compose.lite.yml](../docker-compose.lite.yml), which passes every setting through from `.env`:

```bash
git clone https://github.com/YEDASAVG/Stratum.git && cd Stratum
echo "COMPOSE_FILE=docker-compose.lite.yml" >> .env
docker compose up -d
```

Put settings in `.env` (see [All settings](#all-settings)) and run `docker compose up -d` again after changing them. The file also has an optional bundled Ollama container: add `COMPOSE_PROFILES=ollama` and `OLLAMA_URL=http://ollama:11434` to `.env`, start it, then pull the model once with `docker compose exec ollama ollama pull llama3.2:3b`.

A shorter Compose file you can copy is in the [README](../README.md#-quick-start-lite).

### setup.sh

```bash
git clone https://github.com/YEDASAVG/Stratum.git && cd Stratum
./setup.sh
```

It asks Lite or Full (Lite is the default) and where the AI model runs, writes `.env` with `COMPOSE_FILE=docker-compose.lite.yml`, pulls the image and waits until Stratum is healthy. For scripted installs, export `STRATUM_SETUP=lite` first. Without a terminal and without `STRATUM_SETUP`, setup keeps an existing install's mode, otherwise picks Lite and says so.

### Build from source

The image:

```bash
docker build -f Dockerfile.lite -t stratum-lite .
# or, with Compose:
docker compose -f docker-compose.lite.yml -f docker-compose.lite.build.yml up -d --build
```

The first build takes 5 to 10 minutes. On a machine with little memory, add `--build-arg CARGO_BUILD_JOBS=2`.

The binary, without Docker (needs Rust 1.89 or newer, and Node with pnpm for the dashboard):

```bash
cargo build --release -p stratum
(cd dashboard && pnpm install && pnpm build:static)
STRATUM_WEB_DIR=dashboard/out STRATUM_BIND=127.0.0.1 ./target/release/stratum serve
```

Outside the image, data goes to `./stratum-data` (set `STRATUM_DATA_DIR` to change it), the collector uses `DOCKER_HOST` or `/var/run/docker.sock`, and the anomaly rules come from `config/anomaly-rules.toml` when you run it from the repository. `stratum version` prints the version, `stratum healthcheck` exits 0 when the server answers.

### Check that it works

- Open `http://<host>:3000`. The overview shows log and service counts.
- Your running containers appear as services within a minute.
- `curl http://localhost:3000/api/status` shows the embedding model, the queue, the collector and storage. On the first start `embedding.state` is `loading` until the model (about 90 MB) has downloaded. Logs are stored meanwhile; search and chat answer 503 until it is ready.

## Data and backups

Everything Stratum writes is in `/data` inside the container:

| File | What |
|---|---|
| `stratum.db`, `stratum.db-wal`, `stratum.db-shm` | logs, the keyword index and the search vectors (SQLite) |
| `collector-state.json` | how far each container's log has been read |
| `models/` | the embedding model, downloaded on the first start |
| `anomaly-rules.toml` | your own rules, if you put one there ([how](notifications.md#rules-file)) |

Put `/data` on a local disk or SSD. SQLite in WAL mode does not work reliably on network shares (NFS, SMB): see [Troubleshooting](#data-folder-on-a-nas-or-network-share).

### Back up

Stop Stratum first, so the database is closed cleanly, then copy the volume. This uses the Stratum image itself, so nothing else is downloaded:

```bash
docker stop stratum
docker run --rm --entrypoint tar \
  -v stratum-data:/data -v "$PWD":/backup \
  ghcr.io/yedasavg/stratum-lite:latest \
  -czf /backup/stratum-backup.tar.gz -C /data --exclude=./models .
docker start stratum
```

- `--exclude=./models` leaves out the model, which downloads again on its own.
- With Compose, the volume is named after the folder, for example `stratum_stratum_data`. Find it with `docker volume ls | grep stratum`, and stop with `docker compose stop`.
- With a host folder instead of a volume, stop the container and copy the folder with your usual backup tool.

A stop and start takes a few seconds. The collector picks up where it left off, so no container logs are missed unless Docker rotated them away meanwhile.

### Restore

Into an empty volume (or a new one), with Stratum stopped:

```bash
docker run --rm --entrypoint tar \
  -v stratum-data:/data -v "$PWD":/backup \
  ghcr.io/yedasavg/stratum-lite:latest \
  -xzf /backup/stratum-backup.tar.gz -C /data
docker start stratum
```

On start, Stratum makes the restored files its own (user 10001), so file owners from the backup do not matter.

## How long logs are kept

- Logs and their search vectors are kept for **7 days**. Change it with `STRATUM_RETENTION_DAYS` (whole days).
- Old logs are deleted at startup and then every hour, and the file shrinks after a large delete.
- Search vectors are also capped at 200,000 (`STRATUM_VECTOR_MAX`). Similar messages share one vector, so a home lab rarely gets close. The oldest go first.
- There is no size limit. As a rough guide: about 0.3 GB at 100,000 logs a day and about 2.6 GB at 1 million a day, with 7 days kept. `/api/status` shows the current size in `storage.db_bytes`.

## Login and API key

Without a key, anyone who can reach port 3000 can read your logs and send new ones. That is fine on a trusted home network; Stratum logs a warning at startup to remind you.

Set `LOGAI_API_KEY` to require a key:

```bash
openssl rand -hex 24     # a good key
```

- **Browsers** show their own login box once. Type any user name and the key as the password. There is no logout button: close the browser to log out.
- **Scripts, the CLI and collectors** send the key in the `X-API-Key` header, or as Basic auth:

  ```bash
  curl -H "X-API-Key: $KEY" http://localhost:3000/api/status
  curl -u "any:$KEY" http://localhost:3000/api/status
  ```

- `/health` always answers without a key, for Docker's health check.

**Use HTTPS from outside your network.** The browser sends the key with every request. Over plain HTTP, anyone on the path can read it. Put a reverse proxy with TLS (Caddy, Traefik, Nginx Proxy Manager, SWAG) in front, or reach Stratum over a VPN such as Tailscale or WireGuard. Then add the name you use to [STRATUM_ALLOWED_HOSTS](#host-names).

**Use a long random key.** After 10 wrong keys from one address within a minute, wrong keys from that address get `429 Too Many Requests` for a minute. The right key always works, even from a blocked address, so a reverse proxy (which makes everyone share one address) can never lock out real users. That also means the limit does not stop someone from guessing, so the key itself must be impossible to guess: Stratum warns at startup if it is shorter than 16 characters. Never use a word or a phrase.

Other details:

- Stratum does not trust `X-Forwarded-For`, so behind a reverse proxy all clients share one failure counter.
- Other websites cannot call Stratum's API from your browser: cross-site API requests get 403. A plain link to the dashboard from another page (a home lab start page, for example) still opens it.

## Host names

Stratum only answers to host names it considers safe. This blocks DNS rebinding, a trick where a web page you visit points its own name at your Stratum and reads your logs through your browser.

Names that always work:

- IP addresses, for example `192.168.1.50` or `[fd00::5]`
- `localhost`
- single-label names such as `tower`, `nas` or `unraid`
- names ending in `.local`, `.lan`, `.home`, `.home.arpa`, `.internal` or `.localdomain`

Any other name needs to be listed in `STRATUM_ALLOWED_HOSTS`, comma separated. Typical cases are a reverse proxy name or a Tailscale name:

```bash
STRATUM_ALLOWED_HOSTS=stratum.example.com,tower.tail1234.ts.net
```

- An entry without a port matches any port; `stratum.example.com:8443` matches only that port.
- IPv6 addresses need brackets.
- If `STRATUM_ALLOWED_HOSTS` is empty, Stratum also reads `DASHBOARD_ALLOWED_HOSTS` (the Full setting).
- A request that carries the right `LOGAI_API_KEY` skips this check, because a rebinding page cannot know the key. So remote collectors and scripts work with any name once a key is set.
- Behind a reverse proxy, Stratum sees the Host header the proxy sends. Most proxies pass the original name; if yours sends an internal name, list that one.

A refused name gets a short page (or JSON for `/api`) saying to add it to `STRATUM_ALLOWED_HOSTS`, and Stratum logs the name once.

## Docker socket access

To read container logs, Stratum talks to the Docker API through `/var/run/docker.sock`.

**The socket gives full control of Docker, and so of the host.** Mounting it with `:ro` does not change that: `:ro` only stops the socket file from being replaced, not API calls. Stratum's collector only ever sends read requests (`GET` to list containers, inspect them, read their logs and follow events), and a test fails if it sends anything else. But if Stratum were ever compromised, the socket is what an attacker would use.

**Safer: a socket proxy.** [docker-compose.lite-proxy.yml](../docker-compose.lite-proxy.yml) adds a small proxy container that only lets those read requests through. Stratum then has no socket at all:

```bash
docker compose -f docker-compose.lite.yml -f docker-compose.lite-proxy.yml up -d
# or put this in .env and use plain docker compose up -d:
# COMPOSE_FILE=docker-compose.lite.yml:docker-compose.lite-proxy.yml
```

- It needs Docker Compose 2.24 or newer.
- It uses `lscr.io/linuxserver/socket-proxy` with only containers, logs, events, version and ping allowed, and `POST=0`.
- It sets `STRATUM_COLLECT=on`, so the collector keeps retrying until the proxy is up after a reboot.

With `docker run`, put both containers on one network, run the proxy with the same settings as in that file, leave out the socket mount for Stratum and pass `-e DOCKER_HOST=tcp://socket-proxy:2375 -e STRATUM_COLLECT=on`.

**Or read fewer containers.** `STRATUM_COLLECT_MODE=labeled` reads only containers labeled `stratum.collect=true`. This limits what is collected, not what the socket allows. `STRATUM_COLLECT=off` turns the collector off; then leave out the socket mount.

More about the collector: [Docker container logs](docker-logs.md).

## Upgrading from v0.2.0

v0.2.0 only had the Full stack (ClickHouse, Qdrant, NATS). Nothing changes mode on its own:

- **Full stays Full.** In a folder that already runs Full, `./setup.sh` keeps Full. If you ask for Lite with `STRATUM_SETUP=lite` there, it stops and explains instead of switching.
- To upgrade Full: `git pull && docker compose pull && docker compose up -d`. Your ClickHouse and Qdrant data stays. New in Full: the optional Docker collector (`COMPOSE_PROFILES=collector`), more alert channels, and an API that answers 503 while no worker is listening, instead of accepting logs that would be lost (a gap of up to 10 seconds remains right after a worker crash).
- **There is no migration between Full and Lite.** They store logs differently. To try Lite, run it next to Full: in another folder, or with `docker run` on another port (for example `-p 3002:3000`). Full keeps working, and you can remove whichever you do not need later.
- To move a folder from Full to Lite for good: `docker compose down` (add `-v` only if you want to delete the Full data), move `.env` away, then run `./setup.sh` and pick Lite.

## Troubleshooting

Start with these two:

```bash
docker logs stratum                        # or: docker compose logs stratum
curl http://localhost:3000/api/status      # add -H "X-API-Key: ..." if a key is set
```

### The collector is off

`/api/status` shows `"collector": {"state": "off"}` and the log has a line starting with `Docker collector off`. The line gives the reason. Common ones:

- **The socket is not mounted.** Add `-v /var/run/docker.sock:/var/run/docker.sock:ro`.
- **Permission denied.** Stratum runs as user 10001 and joins the socket's group on its own. If the log also has `cannot read and write it`, the socket's group has no read and write access on this host. Give it that access, or use the [socket proxy](#docker-socket-access).
- **The proxy was not ready.** With the default `STRATUM_COLLECT=auto`, Stratum checks Docker once at startup. With a socket proxy or a remote Docker, set `STRATUM_COLLECT=on` so it keeps retrying.
- **It was turned off** with `STRATUM_COLLECT=off`.

When the collector runs but a container is missing: it may be labeled `stratum.ignore=true`, `STRATUM_COLLECT_MODE` may be `labeled`, the container may have logged nothing in the last hour, or its logs cannot be read back through Docker (`docker logs <name>` fails too), for example with a logging driver that sends logs elsewhere and has Docker's local copy turned off.

### Data folder on a NAS or network share

- **`cannot change the owner of /data`** at startup: Stratum tries to give its data folder to user 10001 and could not, usually because the folder is on NFS with root squashing. Either give the folder to 10001 on the host (`sudo chown -R 10001:10001 /path/to/folder`), or run the container as the folder's owner (`--user 1000:1000`, or `user: "1000:1000"` in Compose). When you set the user yourself, Stratum does not join the socket's group, so also add the socket's group: `--group-add $(stat -c %g /var/run/docker.sock)`.
- **Database errors or a locked database** on NFS or SMB: SQLite needs a local file system for its WAL mode. Move `/data` to a local disk, an SSD pool or a Docker volume.

### Chat says Ollama is unreachable

The startup log and chat say what failed. From inside a container, `localhost` is the container itself, so:

- Ollama on the same machine: use `OLLAMA_URL=http://host.docker.internal:11434`, and with `docker run` also `--add-host host.docker.internal:host-gateway` (Compose files in the repository have it already).
- On Linux, Ollama listens on `127.0.0.1` only by default, which containers cannot reach. Start it with `OLLAMA_HOST=0.0.0.0` (in its systemd service: `systemctl edit ollama`, add `Environment="OLLAMA_HOST=0.0.0.0"`, then restart it).
- A host firewall can block containers from reaching the host. Allow port 11434 from Docker's networks, or use Ollama's LAN address.
- Ollama in another container or on another machine: use its IP, for example `OLLAMA_URL=http://192.168.1.50:11434`.
- `model not found`: pull it where Ollama runs, for example `ollama pull llama3.2:3b`.

### Search or chat answers 503 "embedding model is still loading"

The first start downloads the embedding model (about 90 MB) from Hugging Face. It needs internet once; a failed download is retried every 5 minutes. Logs are stored meanwhile. For a machine without internet, copy a `models/` folder from another Stratum install into `/data/models`.

### A 403 page that says the host name is not allowed

You opened Stratum with a name it does not treat as local. Add the name to `STRATUM_ALLOWED_HOSTS` and restart. See [Host names](#host-names).

### 401 or a login box that keeps coming back

A key is set and the browser or script sends none or a wrong one. Browsers: any user name, the key as password. Scripts: `X-API-Key: <key>`.

### 429 Too Many Requests

Ten wrong keys came from your address within a minute. Wrong keys from that address are refused for a minute; the right key still works at once. Check the key in your script or browser.

### 503 when sending logs

The in-memory queue is full because logs arrive faster than they are stored, or Stratum is shutting down. Retry after the `Retry-After` seconds. The collector does this on its own and loses nothing. If it keeps happening, check `/api/status` for `ingest.store_held` above 0, which means the database refuses writes (disk full, or a file Stratum cannot write).

## All settings

Every setting with its default is in [.env.example](../.env.example). The ones you are most likely to change:

| Variable | Default | What |
|---|---|---|
| `OLLAMA_URL` | `http://localhost:11434` (the Compose file uses `http://host.docker.internal:11434`) | Where Ollama runs |
| `OLLAMA_MODEL` | `llama3.2:3b` | Model for chat |
| `LLM_PROVIDER` | `ollama` | `groq` for the Groq cloud API (with `GROQ_API_KEY`) |
| `LOGAI_API_KEY` | empty | Require a key ([Login](#login-and-api-key)) |
| `STRATUM_ALLOWED_HOSTS` | empty | Extra host names ([Host names](#host-names)) |
| `STRATUM_RETENTION_DAYS` | `7` | Days of logs kept |
| `STRATUM_VECTOR_MAX` | `200000` | Most search vectors kept |
| `STRATUM_COLLECT` | `auto` | `auto`, `on` or `off` |
| `STRATUM_COLLECT_MODE` | `all` | `all` or `labeled` |
| `STRATUM_COLLECT_BACKFILL` | `1h` | How far back to read a container seen for the first time |
| `STRATUM_COLLECT_RATE`, `STRATUM_COLLECT_BURST` | `200`, `2000` | Lines per second per container, and burst (0 rate turns the limit off) |
| `STRATUM_NTFY_URL` and the other alert variables | empty | [Notifications](notifications.md) |
| `PORT` | `3000` | Port inside the container |
| `STRATUM_BIND` | `0.0.0.0` | Listen address; `127.0.0.1` only when you run the binary yourself |
| `STRATUM_STORE_RAW` | `false` | Also keep the raw line (about doubles the size) |
| `STRATUM_EMBED_DEDUP` | `true` | One vector per message pattern instead of one per log |
| `STRATUM_QUEUE_CAPACITY` | `10000` | Logs held in memory before storing |
| `STRATUM_SELF_CONTAINER` | empty | A container id never to read, in addition to Stratum's own |
| `ANOMALY_CONFIG` | `/data/anomaly-rules.toml` if it exists, else the bundled rules | Rules file path |
| `RUST_LOG` | `info` | Log detail: `debug`, `info`, `warn`, `error` |

A value that does not make sense (for example `STRATUM_RETENTION_DAYS=7d`) stops Stratum at startup with a message naming the variable. Empty values mean the default.

The image sets `STRATUM_DATA_DIR=/data`, `STRATUM_WEB_DIR=/app/web` and `FASTEMBED_CACHE_DIR=/data/models`; change them only when running the binary yourself.
