# Stratum on Unraid

Stratum is a Docker Compose stack, so on Unraid you run it from the command line with the Compose plugin. It takes about five minutes.

There is no Community Applications template yet.

## What you need

- The **Docker Compose Manager** plugin from Community Applications. It adds the `docker compose` command. Check in the Unraid terminal: `docker compose version`.
- Enough RAM for the stack plus a model. Roughly 8 GB free for the default 3B model. See [Hardware](../README.md#-hardware).

## Install

Open the Unraid terminal (the `>_` icon) and run:

```bash
cd /mnt/user/appdata
git clone https://github.com/YEDASAVG/Stratum.git stratum

# No git? Download the code instead:
# curl -L https://github.com/YEDASAVG/Stratum/archive/refs/heads/main.tar.gz | tar xz && mv Stratum-main stratum

cd stratum
./setup.sh
```

Then open `http://<unraid-ip>:3001`.

`setup.sh` asks where the AI model runs. On Unraid, pick the first match:

1. **You already run an Ollama container** (from Community Applications): see [Use your Ollama container](#use-your-ollama-container) first, then pick choice 1.
2. **No Ollama yet:** choice 2 starts a bundled Ollama container and downloads the model.
3. **No spare RAM for a model:** choice 3 uses the Groq cloud API (log snippets leave your server).

The containers show up on the Docker tab like any other container. Run all `docker compose` commands below from `/mnt/user/appdata/stratum`.

## Use your Ollama container

Point Stratum at the Ollama you already have. Use your server's IP and the port Ollama publishes (11434 by default):

```bash
LLM_PROVIDER=ollama OLLAMA_URL=http://192.168.1.50:11434 ./setup.sh
```

- If your Ollama container has its own IP (custom `br0` network), use that IP instead.
- Download the model inside that container once: `docker exec -it ollama ollama pull llama3.2:3b` (use your container's name).
- Already ran `setup.sh`? Set `OLLAMA_URL` in `.env` and run `docker compose up -d`.

**GPU:** if your Ollama container already uses your GPU, Stratum gets that speed for free. The bundled container needs the `docker-compose.gpu.yml` override and an NVIDIA container runtime. We have not tested that with the Unraid Nvidia Driver plugin yet, so your own Ollama container is the easier route.

## Recommended: a small override file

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

## Send logs

### Container logs

There is no built-in Docker log collector yet ([#6](https://github.com/YEDASAVG/Stratum/issues/6)). The workaround in [Sending Docker container logs](docker-logs.md) works on Unraid today.

- `jq` may be missing. The page shows how to run it from a container instead.
- To follow containers from boot, put the `nohup ./stratum-follow.sh ...` lines in a script in the **User Scripts** plugin and schedule it **At Startup of Array**.

### The Unraid system log

```bash
cd /mnt/user/appdata/stratum
tail -n 5000 /var/log/syslog | docker compose exec -T api ./logai ingest /dev/stdin --format syslog --service unraid
```

- The API takes up to 2 MB per import, so stick to about 5,000 lines at a time ([larger files](../README.md#large-files)).
- Syslog times have no time zone and are read as UTC. If your server is not set to UTC, they appear shifted by your offset.

## Update

```bash
cd /mnt/user/appdata/stratum
git pull
docker compose pull
docker compose up -d
```

Downloaded the code instead of cloning? Download it again into a new folder and copy over `.env` and `docker-compose.override.yml`.

## Remove

```bash
cd /mnt/user/appdata/stratum
docker compose --profile ollama --profile demo down -v
```

`-v` also deletes the Docker volumes. Data in appdata paths from the override stays until you delete that folder.
