# Stratum on Proxmox VE

Two parts: where to run Stratum, and how to send your Proxmox logs to it. Stratum has a parser for Proxmox journal lines, so `pveproxy`, `pvedaemon`, cluster and HA messages come in with their process name and a guessed level.

## Where to run it

**A VM is the easy path.** The Proxmox docs recommend running application containers like Docker inside a VM. Any Linux VM with Docker works, for example Debian 12 or 13.

| | Stratum Lite | Full stack |
|---|---|---|
| vCPUs | 1 or more | 2 minimum, 4 comfortable |
| RAM, Stratum itself | 1 GB | 2 GB minimum, 4 GB comfortable |
| RAM, with the 3B model in the same VM | about 6 GB | about 8 GB |
| Disk | 10 GB, on SSD storage | 20 GB minimum, 40 GB or more on SSD |

Rough guidance. Bigger models need more RAM, see [Hardware](../README.md#-hardware). For GPU speed, pass the GPU through to the VM (PCI passthrough) and use the [GPU override](../README.md#using-an-nvidia-gpu), or point Stratum at an Ollama that already has a GPU (Ollama does not have to run in the same VM).

**An LXC container also works,** with caveats:

- Docker inside LXC needs the `nesting` feature, and `keyctl` too for unprivileged containers (container Options, Features).
- Storage drivers, AppArmor and Proxmox upgrades can cause Docker-in-LXC trouble that a VM does not have.
- GPU access from LXC means device passthrough in the container config. That is more manual than VM passthrough.

Then install Docker in the VM or container ([Docker's guide for Debian](https://docs.docker.com/engine/install/debian/)) and start Stratum Lite as in the [quick start](../README.md#-quick-start-lite):

```bash
docker run -d --name stratum \
  -p 3000:3000 \
  -v stratum-data:/data \
  -v /var/run/docker.sock:/var/run/docker.sock:ro \
  --add-host host.docker.internal:host-gateway \
  -e OLLAMA_URL=http://<ollama-ip>:11434 \
  --stop-timeout 30 \
  --restart unless-stopped \
  ghcr.io/yedasavg/stratum-lite:latest
```

Open `http://<vm-ip>:3000`. Use `http://host.docker.internal:11434` as the Ollama URL if Ollama runs in the same VM. Containers in the VM are read on their own; the Proxmox host itself needs the steps below.

For the Full stack instead:

```bash
git clone https://github.com/YEDASAVG/Stratum.git && cd Stratum
STRATUM_SETUP=full ./setup.sh
```

Then open `http://<vm-ip>:3001`. The [override file from the Unraid guide](unraid.md#recommended-a-small-override-file) is useful there too: it restarts the databases after a reboot and stops publishing their ports. Leave out its `volumes` lines, or change the paths to suit your VM.

## Send Proxmox logs

Use the `proxmox` format. It reads journal and syslog lines such as:

```
Dec 16 10:00:00 pve1 pveproxy[1234]: worker 5678 started
2026-12-16T10:00:00+01:00 pve1 pvedaemon[2222]: authentication failure; rhost=::ffff:192.168.1.99 user=root@pam
```

- The process name (`pveproxy`, `pvedaemon`) and host name are kept as fields. The `service` you send sets the name you see in Stratum, for example your node's name.
- The level is guessed from the words: `error`, `failed` or `fatal` mean error, `warn` means warning, everything else is info.
- Times without a time zone are read as UTC. That is why the commands below run `journalctl` with `TZ=UTC`.

In the commands below, `http://192.168.1.50:3000` is your Stratum machine. If you set `LOGAI_API_KEY`, add `-H "X-API-Key: your-key"` to every `curl` line.

### Keep sending new lines (cron on the Proxmox host)

This script sends new journal lines every minute. It only moves its bookmark forward when Stratum accepted the batch, so a short outage loses nothing. It works with Lite and Full. It needs `jq` and `curl` on the Proxmox host: `apt install jq curl`.

Save it as `/usr/local/bin/stratum-ship-journal` and run `chmod +x /usr/local/bin/stratum-ship-journal`:

```bash
#!/bin/bash
# Send new journal lines from this host to Stratum. Run it from cron.
set -o pipefail

STRATUM_API="http://192.168.1.50:3000"   # your Stratum machine, port 3000
SERVICE="$(hostname)"                   # how this host shows up in Stratum
CURSOR=/var/lib/stratum-journal.cursor

# First run: start from now instead of sending the whole journal
[ -f "$CURSOR" ] || journalctl -q -n 0 --cursor-file="$CURSOR" > /dev/null

BATCH=$(mktemp)
cp "$CURSOR" "$CURSOR.next"
# TZ=UTC: Stratum reads these timestamps as UTC
if TZ=UTC journalctl -q --no-pager -o short --cursor-file="$CURSOR.next" > "$BATCH" \
  && jq -R -s -c --arg svc "$SERVICE" \
       '{format: "proxmox", service: $svc, lines: (split("\n") | map(select(length > 0)))}' "$BATCH" \
  | curl -sS --fail -o /dev/null -X POST "$STRATUM_API/api/logs/raw" \
       -H "Content-Type: application/json" --data-binary @-; then
  mv "$CURSOR.next" "$CURSOR"   # only move forward when Stratum accepted the batch
fi
rm -f "$BATCH" "$CURSOR.next"
```

Add it to root's crontab (`crontab -e`):

```
* * * * * /usr/local/bin/stratum-ship-journal
```

Run it on every node you want to watch.

### One-off import over SSH

Run this on the Stratum machine (it needs `jq` there). Nothing needs installing on the Proxmox host:

```bash
ssh root@pve1 'TZ=UTC journalctl -q --no-pager -o short --since "1 hour ago"' \
  | jq -R -s -c '{format: "proxmox", service: "pve1", lines: (split("\n") | map(select(length > 0)))}' \
  | curl -s -X POST http://192.168.1.50:3000/api/logs/raw -H "Content-Type: application/json" --data-binary @-
```

With the Full stack you can use the CLI inside the API container instead (from the Stratum folder):

```bash
ssh root@pve1 'TZ=UTC journalctl -q --no-pager -o short --since "1 hour ago"' \
  | docker compose exec -T api ./logai ingest /dev/stdin --format proxmox --service pve1
```

Only one unit, for example: add `-u pveproxy` after `journalctl`.

The API takes up to 2 MB per request, roughly 5,000 to 10,000 journal lines. For a longer period, see [large files](../README.md#large-files).

### The pveproxy access log

`/var/log/pveproxy/access.log` records every web UI and API request. Use the `nginx` format for it: that picks out the method, path and status code, and marks 4xx answers as warnings and 5xx as errors.

```bash
ssh root@pve1 'tail -n 5000 /var/log/pveproxy/access.log' \
  | jq -R -s -c '{format: "nginx", service: "pveproxy", lines: (split("\n") | map(select(length > 0)))}' \
  | curl -s -X POST http://192.168.1.50:3000/api/logs/raw -H "Content-Type: application/json" --data-binary @-
```

Two limits to know:

- `pveproxy` writes dates with a numeric month, which the nginx parser does not read, so these lines get the import time as their timestamp.
- Lines without a response size (a `-` at the end) are stored as plain text.

The `proxmox` format also accepts this file, but keeps each line as plain text.
