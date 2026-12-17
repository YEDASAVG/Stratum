# Stratum on Unraid

The easy way is **Stratum Lite**: one container, installed from a template on the Docker tab, with its data in appdata. It reads the logs of your other containers on its own. This takes about five minutes.

The **Full stack** (ClickHouse, Qdrant, NATS) also runs on Unraid, from the command line. See [Full stack](#full-stack) at the end.

## Stratum Lite

### What you need

- Unraid 6.10 or newer.
- For chat: Ollama with a model, for example the Ollama container from Community Applications. Everything else works without it.
- RAM: about 300 MB for Stratum itself, plus whatever your model needs in Ollama (about 4 GB for the default 3B model on CPU). See [Hardware](../README.md#-hardware).

### Install from the template

Stratum is not in Community Applications yet, so add its template by hand once. Open the Unraid terminal (the `>_` icon) and run:

```bash
curl -fL -o /boot/config/plugins/dockerMan/templates-user/my-stratum-lite.xml \
  https://raw.githubusercontent.com/YEDASAVG/Stratum/main/unraid/stratum-lite.xml
```

Then:

1. Go to the **Docker** tab and click **Add Container**.
2. In **Template**, pick **stratum-lite** (under User templates).
3. Check the fields (below) and click **Apply**.
4. Open the WebUI from the container's icon, or go to `http://<unraid-ip>:3000`.

Your other containers show up as services within a minute.

The template is [unraid/stratum-lite.xml](../unraid/stratum-lite.xml) in this repository.

### The fields

| Field | What to put there |
|---|---|
| Web UI and API port | `3000`, or any free port |
| Data | `/mnt/user/appdata/stratum-lite`. On a cache pool, `/mnt/cache/appdata/stratum-lite` is a little faster |
| Docker socket | `/var/run/docker.sock` to read container logs. Clear it to turn the collector off |
| Ollama URL | The default reaches an Ollama container that publishes port 11434 on this server. For Ollama with its own IP or on another machine, use `http://<its-ip>:11434` |
| Ollama model | The model you pulled, `llama3.2:3b` by default |
| API key | Optional. Set it to require a login. Use a long random key (`openssl rand -hex 24`) |
| Allowed host names | Only for names other than an IP, `tower` or `tower.local`, for example a reverse proxy or Tailscale name |
| ntfy, Discord, Gotify, webhook, Slack | Optional alert channels, see [Notifications](notifications.md) |

**Show more settings** has the rest: days of logs to keep (7), the ntfy token, Gotify, webhook, Slack, and Groq instead of Ollama.

### Use your Ollama container

Pull the model once inside it (use your container's name):

```bash
docker exec -it ollama ollama pull llama3.2:3b
```

- If Ollama publishes port 11434 on the server (the usual bridge setup), keep the default Ollama URL.
- If your Ollama container has its own IP (custom `br0` network), use `http://<that-ip>:11434`.
- If chat still says Ollama is unreachable, see [Chat says Ollama is unreachable](lite.md#chat-says-ollama-is-unreachable).

**GPU:** if your Ollama container already uses your GPU, Stratum gets that speed for free.

### Notes

- **Permissions:** Stratum runs as user 10001 inside the container and makes the data folder its own on start. You will see that owner on the folder; that is expected.
- **Keep data on a local disk or pool**, not on a share mounted from another machine. SQLite does not work reliably over the network.
- **Docker socket:** it gives Stratum full control of Docker, even read-only. Stratum only reads. For stricter access use the socket proxy from the [Lite guide](lite.md#docker-socket-access) (Compose only for now).
- **Leave a container out:** add the label `stratum.ignore=true` to it (in its template, **Add another Path, Port, Variable, Label or Device**, type Label). See [Docker container logs](docker-logs.md#choosing-containers).
- **Remote access:** use a reverse proxy with HTTPS (SWAG, Nginx Proxy Manager) or Tailscale, set an API key, and add the name to Allowed host names. See [Login and API key](lite.md#login-and-api-key).

### The Unraid system log

The collector reads containers, not the Unraid syslog. To send the last 5,000 syslog lines (this runs `jq` from a container, in case it is not installed):

```bash
tail -n 5000 /var/log/syslog \
  | docker run --rm -i ghcr.io/jqlang/jq:latest -R -s -c \
      '{format: "syslog", service: "unraid", lines: (split("\n") | map(select(length > 0)))}' \
  | curl -s -X POST http://localhost:3000/api/logs/raw -H "Content-Type: application/json" --data-binary @-
```

- Add `-H "X-API-Key: your-key"` to the `curl` line if you set a key.
- The API takes up to 2 MB per request, so stick to about 5,000 lines at a time ([larger files](../README.md#large-files)).
- Syslog times have no time zone and are read as UTC. If your server is not set to UTC, they appear shifted by your offset.
- To send it regularly, put the command in a script in the **User Scripts** plugin.

### Update

Docker tab, **Check for Updates**, then **apply update** on stratum-lite. Your data stays in appdata. To stay on one version, change the Repository to `ghcr.io/yedasavg/stratum-lite:0.3.0` (a fixed tag) in the template.

### Back up

Stop the container, then back up `/mnt/user/appdata/stratum-lite` like any other appdata folder (the Appdata Backup plugin works). The `models` folder inside can be skipped; it downloads again.

### Remove

Remove the container on the Docker tab, then delete `/mnt/user/appdata/stratum-lite` if you do not want the data.

## Full stack

The Full stack is a Docker Compose stack, so on Unraid you run it from the command line with the Compose plugin. Pick it if you already run it, or have a lot of logs from many hosts. v0.2.0 installs stay Full when you update.

### What you need

- The **Docker Compose Manager** plugin from Community Applications. It adds the `docker compose` command. Check in the Unraid terminal: `docker compose version`.
- Enough RAM for the stack plus a model. Roughly 8 GB free for the default 3B model. See [Hardware](../README.md#-hardware).

### Install

```bash
cd /mnt/user/appdata
git clone https://github.com/YEDASAVG/Stratum.git stratum

# No git? Download the code instead:
# curl -L https://github.com/YEDASAVG/Stratum/archive/refs/heads/main.tar.gz | tar xz && mv Stratum-main stratum

cd stratum
STRATUM_SETUP=full ./setup.sh
```

Then open `http://<unraid-ip>:3001`.

`setup.sh` asks where the AI model runs. On Unraid, pick the first match:

1. **You already run an Ollama container**: run `LLM_PROVIDER=ollama OLLAMA_URL=http://<unraid-ip>:11434 STRATUM_SETUP=full ./setup.sh` instead, and pull the model in that container.
2. **No Ollama yet:** choice 2 starts a bundled Ollama container and downloads the model.
3. **No spare RAM for a model:** choice 3 uses the Groq cloud API (log snippets leave your server).

The containers show up on the Docker tab like any other container. Run all `docker compose` commands below from `/mnt/user/appdata/stratum`. Already ran `setup.sh`? Change settings in `.env` and run `docker compose up -d`.

### Recommended: a small override file

Create `docker-compose.override.yml` next to `docker-compose.yml`. Docker Compose loads it on its own (as does `setup.sh`). This one does three useful things on Unraid:

```yaml
services:
  nats:
    restart: unless-stopped
    ports: !reset []
    volumes: !override
      - /mnt/cache/appdata/stratum/data/nats:/data
  clickhouse:
    restart: unless-stopped
    ports: !reset []
    volumes: !override
      - /mnt/cache/appdata/stratum/data/clickhouse:/var/lib/clickhouse
  qdrant:
    restart: unless-stopped
    ports: !reset []
    volumes: !override
      - /mnt/cache/appdata/stratum/data/qdrant:/qdrant/storage
  # Only used with the bundled Ollama container (choice 2)
  ollama:
    volumes: !override
      - /mnt/cache/appdata/stratum/data/ollama:/root/.ollama
```

1. **Starts the databases after a reboot.** NATS, ClickHouse and Qdrant have no restart policy in the main Compose file, so without this they stay stopped after a reboot or an array restart, and Stratum cannot work.
2. **Frees ports 4222, 8222, 8123, 9000, 6333 and 6334.** Only the API (3000) and the dashboard (3001) need to be reachable. Port 9000 often clashes with other apps. The databases have no passwords, so keeping them off your network is safer too.
3. **Keeps the data in appdata** instead of Docker's own volume storage, so it is easy to see and back up.

Notes:

- `!reset` and `!override` need Docker Compose 2.24 or newer.
- `/mnt/cache` is an example: use your pool's name. A pool path is better than `/mnt/user/...` for the databases, which do many small writes.
- Leave out the `volumes` lines if you are happy with Docker volumes.
- Changing the data paths on an existing install starts with empty databases. The old data stays in the Docker volumes until you remove them.

Apply it with `docker compose up -d`.

**Another dashboard port.** If 3001 is taken, add this under `services:` and open that port instead:

```yaml
  dashboard:
    ports: !override
      - "3101:3001"
```

Keep the API on 3000: `setup.sh` waits for it there.

### Container logs in Full

Turn on the collector: add `COMPOSE_PROFILES=collector` to `.env` (or `COMPOSE_PROFILES=ollama,collector` with the bundled Ollama) and run `docker compose up -d`. See [Full: the collector profile](docker-logs.md#full-the-collector-profile).

For the Unraid syslog, the CLI is inside the API container:

```bash
tail -n 5000 /var/log/syslog | docker compose exec -T api ./logai ingest /dev/stdin --format syslog --service unraid
```

### Update

```bash
cd /mnt/user/appdata/stratum
git pull
docker compose pull
docker compose up -d
```

Downloaded the code instead of cloning? Download it again into a new folder and copy over `.env` and `docker-compose.override.yml`.

### Remove

```bash
cd /mnt/user/appdata/stratum
docker compose --profile ollama --profile demo --profile collector down -v
```

`-v` also deletes the Docker volumes. Data in appdata paths from the override stays until you delete that folder.
