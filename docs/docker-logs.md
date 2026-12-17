# Docker container logs

Stratum has a built-in Docker log collector. It reads the logs of the containers on a host and stores them with their real timestamps, so you can search them and ask about them without setting anything up per container.

- **Lite:** the collector is built in and on by default when the Docker socket is mounted.
- **Full:** turn on the `collector` profile ([below](#full-the-collector-profile)).
- **Another host:** run a collector there that sends to your Stratum ([below](#containers-on-another-host)).
- **No collector** (for example an older install): the [`docker logs` and `jq` recipe](#without-the-collector) still works.

## How it works

- At startup it lists the running containers and follows each one's log (stdout and stderr). It watches Docker's events, so containers that start later are picked up at once.
- A container seen for the first time is read from 1 hour back (`STRATUM_COLLECT_BACKFILL`, for example `30m` or `1d`).
- It remembers how far it read each container in `collector-state.json`, in the data folder. After a restart it continues from there, with no gaps and no duplicates. Docker keeps the lines in its own log files meanwhile; only lines Docker rotated away while Stratum was down are lost.
- It only ever sends read (`GET`) requests to Docker. Mounting the socket still gives full control of Docker, see [Docker socket access](lite.md#docker-socket-access) and the socket proxy.
- `/api/status` shows `collector.state` (`running`, `unavailable` while Docker cannot be reached, `off`), how many containers it follows, how many lines it sent, and the last error.

### Service names

Each container becomes a service in Stratum, named after the first of these it has:

1. the label `stratum.service`
2. the Compose service name (label `com.docker.compose.service`)
3. the container name

Two Compose projects with a service called `db` both show up as `db`. Give one a `stratum.service` label to tell them apart.

### Log levels

The collector reads the level from the line itself:

- JSON lines with a `level`, `severity`, `lvl` or `log.level` field (also pino and bunyan numbers)
- logfmt lines with `level=...`
- a level word at the start, optionally in brackets: `ERROR ...`, `[warn] ...`, `INFO: ...`

Anything else is stored as `info`. Output on stderr is not treated as an error by itself, because many programs log everything there.

### What a log line becomes

- The message is the whole line. JSON lines are kept whole, so every field stays searchable.
- Two extra fields: `container` (the container name) and `stream` (`stdout`, `stderr` or `tty`).
- Multi-line messages, such as stack traces, arrive as one log per line.
- Lines longer than 16 KB are cut, and blank lines are skipped.

### Rate limit

Each container may send 200 lines a second, with bursts up to 2,000 (`STRATUM_COLLECT_RATE`, `STRATUM_COLLECT_BURST`; `STRATUM_COLLECT_RATE=0` turns the limit off). This keeps one runaway container from filling the disk. Dropped lines are counted, and once a minute Stratum stores a warning such as `stratum: dropped 3500 lines from nextcloud (rate limit)` under that service.

## Choosing containers

By default every container is read, except Stratum's own.

| Label | Effect |
|---|---|
| `stratum.ignore=true` | Never read this container |
| `stratum.collect=true` | Read this container when `STRATUM_COLLECT_MODE=labeled` |
| `stratum.service=<name>` | Show it under this service name |

With `docker run`:

```bash
docker run -d --label stratum.ignore=true --name noisy-app some/image
```

With Compose:

```yaml
services:
  app:
    image: some/image
    labels:
      - "stratum.service=shop"
  noisy:
    image: other/image
    labels:
      - "stratum.ignore=true"
```

Labels are fixed when a container is created, so recreate it (`docker compose up -d`, or remove and run again) after changing them.

To read only the containers you choose, set `STRATUM_COLLECT_MODE=labeled` and label those with `stratum.collect=true`.

Stratum skips its own container on its own (it finds its id from the container's mounts, or from the `HOSTNAME` Docker sets; `STRATUM_SELF_CONTAINER` adds another id to skip), and every Stratum Compose file labels Stratum's services (including ClickHouse, Qdrant, NATS and the bundled Ollama) with `stratum.ignore=true`. Reading them would loop: ClickHouse logs every insert, for example.

## Lite

Nothing to do: with the socket mounted (as in the [quick start](../README.md#-quick-start-lite)), the collector starts with Stratum. The startup log says `Docker collector on`.

If it says `Docker collector off`, the line gives the reason. See [The collector is off](lite.md#the-collector-is-off).

Settings: `STRATUM_COLLECT` (`auto`, `on`, `off`), `STRATUM_COLLECT_MODE`, `STRATUM_COLLECT_BACKFILL`, `STRATUM_COLLECT_RATE`, `STRATUM_COLLECT_BURST` and `STRATUM_SELF_CONTAINER` (an extra container id never to read). All are in [.env.example](../.env.example).

## Full: the collector profile

The Full stack has an optional `collector` service. It runs `stratum collect` from the Lite image and sends to the API over the Compose network. Turn it on in `.env`:

```bash
COMPOSE_PROFILES=collector
# with the bundled Ollama too:
# COMPOSE_PROFILES=ollama,collector
```

Then `docker compose up -d`.

- It uses the same labels and settings as Lite (`STRATUM_COLLECT_MODE`, `STRATUM_COLLECT_BACKFILL`, `STRATUM_COLLECT_RATE`, `STRATUM_COLLECT_BURST`) and sends `LOGAI_API_KEY` when it is set.
- It keeps its read positions in the `collector_data` volume.
- It starts after the worker is ready. If the API cannot take logs (the worker is not listening yet, or the queue is full), the API answers 503 and the collector keeps the batch and its place until the API accepts it.
- `docker compose logs collector` shows what it is doing.

## Containers on another host

Run a collector on each other Docker host and point it at your Stratum (Lite or Full, port 3000):

```bash
docker run -d --name stratum-collector \
  -v stratum-collector:/data \
  -v /var/run/docker.sock:/var/run/docker.sock:ro \
  -e STRATUM_API_URL=http://192.168.1.50:3000 \
  -e LOGAI_API_KEY=your-key \
  --label stratum.ignore=true \
  --no-healthcheck \
  --stop-timeout 30 \
  --restart unless-stopped \
  ghcr.io/yedasavg/stratum-lite:latest collect
```

- `collect` runs only the collector, nothing else. `--no-healthcheck` because the image's health check looks for the web server, which `collect` does not run.
- The `/data` volume holds its read positions.
- Leave out `LOGAI_API_KEY` if your Stratum has no key.
- If your Stratum is reached by a name that is not local (a reverse proxy or Tailscale name), set a key: a request with the right key skips the host name check.
- Service names from different hosts are not prefixed. If two hosts run a container with the same name, use `stratum.service` labels.
- When Stratum is down or answers with an error, the collector waits, retries, and keeps its place. A wrong key or URL shows up in its log (`docker logs stratum-collector`) with a hint, and nothing is dropped.

## Without the collector

If you cannot run the collector, `docker logs` plus a little `jq` gets container logs in. This is how it was done before v0.3.0, and it still works with Lite and Full.

You need a shell on the Docker host with the Stratum API reachable on port 3000, and `jq` (check with `jq --version`; if it is missing, replace `jq` below with `docker run --rm -i ghcr.io/jqlang/jq:latest`).

> **Never send Stratum's own containers** (in Full: api, worker and the rest). Every log the API receives makes it write a log line of its own, so you would create an endless loop.

### Import recent logs once

This sends the last hour of `my-app`, one request per line:

```bash
docker logs -t --since 1h my-app 2>&1 \
  | jq -R -c --arg svc my-app \
      'capture("^(?<ts>\\S+) (?<msg>.*)$") | select(.msg != "") | {timestamp: .ts, message: .msg, service: $svc}' \
  | while IFS= read -r line; do
      curl -s -o /dev/null -X POST http://localhost:3000/api/logs \
        -H "Content-Type: application/json" --data-binary "$line"
    done
```

In Full you can feed the same `jq` output to the CLI inside the API container instead of the `while` loop (run from the Stratum folder): `| docker compose exec -T api ./logai ingest /dev/stdin --format json`.

How it works:

- `docker logs -t` puts a timestamp in front of every line.
- `jq` turns each line into the JSON the API expects: the timestamp, the message, and `my-app` as the service name.

Change `--since 1h` to `24h`, or to a date like `2026-12-01`, to go further back.

### Guess the log level

Without a level, every line is stored as `info`. To mark lines as errors and warnings by their words, use this `jq` filter instead. It is a rough guess, so adjust the words to your apps:

```bash
jq -R -c --arg svc my-app '
  capture("^(?<ts>\\S+) (?<msg>.*)$")
  | select(.msg != "")
  | {timestamp: .ts, message: .msg, service: $svc,
     level: (if (.msg | test("error|fatal|panic"; "i")) then "error"
             elif (.msg | test("warn"; "i")) then "warn"
             else "info" end)}'
```

### Follow a container live

This script sends new lines as they are written, one HTTP request per line. It reconnects when the container restarts or is recreated.

Save it as `stratum-follow.sh` and make it executable (`chmod +x stratum-follow.sh`):

```bash
#!/bin/bash
# Send one container's logs to Stratum as they are written.
# Usage: ./stratum-follow.sh <container> [service-name]
CONTAINER="$1"
SERVICE="${2:-$1}"
STRATUM_API="${STRATUM_API:-http://localhost:3000}"
KEY_HEADER=()
[ -n "$LOGAI_API_KEY" ] && KEY_HEADER=(-H "X-API-Key: $LOGAI_API_KEY")

SINCE=$(date -u +%Y-%m-%dT%H:%M:%SZ)
while true; do
  docker logs -f -t --since "$SINCE" "$CONTAINER" 2>&1 \
    | jq -R -c --unbuffered --arg svc "$SERVICE" '
        capture("^(?<ts>\\S+) (?<msg>.*)$")
        | select(.msg != "")
        | {timestamp: .ts, message: .msg, service: $svc,
           level: (if (.msg | test("error|fatal|panic"; "i")) then "error"
                   elif (.msg | test("warn"; "i")) then "warn"
                   else "info" end)}' \
    | while IFS= read -r line; do
        curl -s -o /dev/null -X POST "$STRATUM_API/api/logs" \
          -H "Content-Type: application/json" "${KEY_HEADER[@]}" \
          --data-binary "$line"
      done
  # The container stopped or was recreated: pick up again from here
  SINCE=$(date -u +%Y-%m-%dT%H:%M:%SZ)
  sleep 5
done
```

Run it in the background, once per container:

```bash
nohup ./stratum-follow.sh nextcloud > /dev/null 2>&1 &
nohup ./stratum-follow.sh nginx-proxy proxy > /dev/null 2>&1 &
```

- Stratum on another machine: `STRATUM_API=http://192.168.1.50:3000 ./stratum-follow.sh nextcloud`
- API key set: `LOGAI_API_KEY=your-key ./stratum-follow.sh nextcloud`
- Stop it: `pkill -f stratum-follow.sh`

Unlike the collector, this script does not remember its place across restarts of the script itself, and it does not retry a failed request.
