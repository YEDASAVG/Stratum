# Sending Docker container logs to Stratum

Stratum has no built-in Docker log collector yet. That is planned in [#6](https://github.com/YEDASAVG/Stratum/issues/6).

Until then, `docker logs` plus a little `jq` gets your container logs in. Everything on this page works with the current API and keeps each line's real timestamp.

## What you need

- A shell on the Docker host, with the Stratum API reachable (port 3000).
- `jq`. Check with `jq --version`. If it is missing, run it from its container instead: replace `jq` in the commands below with `docker run --rm -i ghcr.io/jqlang/jq:latest`.

> **Never send Stratum's own containers** (api, worker and the rest). Every log the API receives makes it write a log line of its own, so you would create an endless loop.

## Import recent logs once

Run this from the Stratum folder. It sends the last hour of `my-app` through the `logai` CLI that ships inside the Stratum image:

```bash
docker logs -t --since 1h my-app 2>&1 \
  | jq -R -c --arg svc my-app \
      'capture("^(?<ts>\\S+) (?<msg>.*)$") | select(.msg != "") | {timestamp: .ts, message: .msg, service: $svc}' \
  | docker compose exec -T api ./logai ingest /dev/stdin --format json
```

How it works:

- `docker logs -t` puts a timestamp in front of every line.
- `jq` turns each line into the JSON the API expects: the timestamp, the message, and `my-app` as the service name.
- `logai ingest --format json` sends one request per line, so there is no size limit.

Change `--since 1h` to `24h`, or to a date like `2026-12-01`, to go further back.

## Guess the log level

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

## Follow a container live

This script sends new lines as they are written, one HTTP request per line. That is fine for typical homelab volumes. It reconnects when the container restarts or is recreated.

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

On Unraid, the User Scripts plugin can start these at boot. See [Unraid](unraid.md#send-logs).

## Good to know

- Containers that log JSON arrive as one message holding that JSON text. Search and chat still work on it.
- Multi-line messages (stack traces) arrive as one log per line.
- For very chatty containers, run the one-off import on a schedule instead of following live.
